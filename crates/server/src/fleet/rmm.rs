//! RMM state bundle (inventory, jobs, webhooks, usage, groups, SSO) and its background loop.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::admin::groups::GroupStore;
use crate::admin::oidc::{DeviceOwnerStore, FlowStore, OidcConfig};
use crate::admin::totp::TotpStore;
use crate::fleet::AdminCore;
use crate::fleet::audit::AuditActor;
use crate::fleet::events::FleetEvent;
use crate::fleet::inventory::DetailedInventoryStore;
use crate::fleet::proto::Selector;
use crate::fleet::registry::{HealthHistory, HealthSample};
use crate::fleet::scheduler::{Delivery, JobStore, KnownWorker, RunRecord};
use crate::fleet::server::{ExecEvent, ExecRequest, WorkerHandle};
use crate::fleet::store_util::{now_unix, sibling};
use crate::fleet::task_history::{TaskQuery, TaskRecord};
use crate::fleet::tokens::TokenStore;
use crate::fleet::usage::{Counters, GroupBy, UsageStore};
use crate::fleet::webhooks::{SsrfPolicy, WebhookStore};

const TICK: Duration = Duration::from_secs(3);
const INVENTORY_INTERVAL_SECS: u64 = 24 * 3600;
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(90);
const JOB_TIMEOUT_MS: u64 = 600_000;
const JOB_OUTPUT_CAP: u64 = 64 * 1024;
const DISK_HIGH_PCT: f64 = 90.0;

pub struct Rmm {
    pub details: DetailedInventoryStore,
    pub jobs: JobStore,
    pub webhooks: Arc<WebhookStore>,
    pub usage: UsageStore,
    pub groups: GroupStore,
    pub device_owners: DeviceOwnerStore,
    pub health: HealthHistory,
    pub oidc: Option<OidcConfig>,
    pub oidc_flows: FlowStore,
    pub oidc_discovery: tokio::sync::OnceCell<crate::admin::oidc::Discovery>,
    pub totp: Arc<TotpStore>,
}

impl Rmm {
    /// Stores live next to the token store; without one everything is memory-only.
    pub fn open(token_store: Option<&Path>) -> anyhow::Result<Self> {
        let at = |name: &str| sibling(token_store, name);
        Ok(Self {
            details: DetailedInventoryStore::open(at("inventory_detail.json"))?,
            jobs: JobStore::open(at("jobs.json"))?,
            webhooks: Arc::new(WebhookStore::open(
                at("webhooks.json"),
                SsrfPolicy::from_env(),
            )?),
            usage: UsageStore::open(at("usage.json"))?,
            groups: GroupStore::open(at("groups.json"))?,
            device_owners: DeviceOwnerStore::open(at("device_owners.json"))?,
            health: HealthHistory::default(),
            oidc: OidcConfig::load(at("oidc.json").as_deref())?,
            oidc_flows: FlowStore::default(),
            oidc_discovery: Default::default(),
            totp: Arc::new(TotpStore::open(at("totp.json"))?),
        })
    }

    /// Records a heartbeat health report in the sparkline ring (F9).
    pub fn record_health(&self, worker_id: &str, pong: &Value) {
        if let Some(h) = pong.get("health")
            && let Ok(h) = serde_json::from_value(h.clone())
        {
            self.health
                .push(worker_id, HealthSample::from_health(&h, now_unix()));
        }
    }

    /// F22: prompt token usage reported with `fleet/task_done`.
    pub fn record_prompt_usage(&self, worker_id: &str, token_id: &str, usage: &Value) {
        let get = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
        let delta = Counters {
            prompt_tokens_in: get("input"),
            prompt_tokens_out: get("output"),
            cache_read_tokens: get("cache_read"),
            ..Default::default()
        };
        if delta == Counters::default() {
            return;
        }
        let now = now_unix();
        self.usage.record(GroupBy::Worker, worker_id, now, &delta);
        self.usage.record(GroupBy::Token, token_id, now, &delta);
    }

    /// F22: call/exec/byte counters of one finished task.
    pub fn record_task_usage(&self, rec: &TaskRecord) {
        let at = rec.finished_ms.unwrap_or(rec.started_ms) / 1000;
        let n = rec.workers.len().max(1) as u64;
        let mut total = Counters::default();
        for worker in &rec.workers {
            let duration_ms = rec
                .results
                .iter()
                .find(|r| &r.worker == worker)
                .map(|r| r.duration_ms)
                .unwrap_or_else(|| rec.duration_ms.unwrap_or(0));
            let delta = Counters {
                rpc_count: 1,
                exec_secs: duration_ms.div_ceil(1000),
                bytes_in: rec.text.len() as u64,
                bytes_out: rec.output_bytes / n,
                ..Default::default()
            };
            total.add(&delta);
            self.usage.record(GroupBy::Worker, worker, at, &delta);
        }
        if let Some(token) = &rec.actor.token_id {
            self.usage.record(GroupBy::Token, token, at, &total);
        }
    }

    fn job_usage(&self, d: &Delivery, secs: u64, bytes_out: u64) {
        let delta = Counters {
            rpc_count: 1,
            exec_secs: secs,
            bytes_in: d.command.len() as u64,
            bytes_out,
            ..Default::default()
        };
        let now = now_unix();
        self.usage
            .record(GroupBy::Worker, &d.worker_id, now, &delta);
        self.usage
            .record(GroupBy::Token, &d.created_by, now, &delta);
    }
}

/// A job must not outlive the managed token that created it (G12).
fn creator_still_valid(tokens: &TokenStore, token_id: &str) -> bool {
    !token_id.starts_with("tk_") || tokens.is_token_active(token_id)
}

#[derive(Default)]
struct LoopState {
    /// worker id -> (connection id, last inventory collection).
    online: HashMap<String, (u64, u64)>,
    disk_high: HashSet<String>,
    expiring: HashSet<String>,
    counted_tasks: HashSet<String>,
    last_slow: u64,
}

impl AdminCore {
    /// Asks a live worker for its detailed inventory and stores the result.
    pub async fn collect_inventory(&self, id: &str) -> Result<bool, (u16, String)> {
        let handle = self
            .fleet
            .worker(id)
            .ok_or_else(|| (404, format!("worker `{id}` is not online")))?;
        let rmm = &self.fleet.rmm;
        let known = rmm.details.get(id).map(|d| d.sha256);
        let reply = tokio::time::timeout(
            INVENTORY_TIMEOUT,
            handle
                .rpc
                .request("worker/inventory_collect", json!({ "known_sha256": known })),
        )
        .await
        .map_err(|_| (504, "worker did not answer in time".to_string()))?
        .map_err(|e| (502, format!("{e:#}")))?;
        let changed = rmm
            .details
            .apply_reply(id, &reply)
            .map_err(|e| (502, format!("bad inventory reply: {e:#}")))?;
        if let Some(doc) = rmm.details.get(id) {
            rmm.device_owners
                .observe(id, &doc.users.logged_in, now_unix());
        }
        Ok(changed)
    }

    fn known_workers(&self) -> Vec<KnownWorker> {
        self.fleet
            .inventory
            .list()
            .into_iter()
            .filter(|r| r.approved)
            .map(|r| KnownWorker {
                tags: r.effective_tags(),
                id: r.id,
            })
            .collect()
    }

    fn run_delivery(&self, worker: Arc<WorkerHandle>, d: Delivery) {
        let core = self.clone();
        let mut exec = self.fleet.start_exec(
            &worker,
            ExecRequest {
                command: d.command.clone(),
                cwd: None,
                timeout_ms: JOB_TIMEOUT_MS,
                max_bytes: JOB_OUTPUT_CAP,
            },
        );
        tokio::spawn(async move {
            let mut bytes = 0u64;
            while let Some(ev) = exec.events.recv().await {
                if let ExecEvent::Out { data, .. } = ev {
                    bytes += data.len() as u64;
                }
            }
            let Ok(result) = exec.done.await else {
                return;
            };
            let rmm = &core.fleet.rmm;
            if result.status == "busy" {
                rmm.jobs.requeue(&d);
                return;
            }
            rmm.job_usage(&d, result.duration_ms.div_ceil(1000), bytes);
            rmm.jobs.record_run(
                &d.job_id,
                RunRecord {
                    worker_id: d.worker_id.clone(),
                    slot: d.slot,
                    status: result.status.clone(),
                    at: now_unix(),
                    exit_code: result.exit_code,
                },
            );
            let detail = json!({
                "job_id": d.job_id,
                "slot": d.slot,
                "status": result.status,
                "exit_code": result.exit_code,
            });
            if result.status == "ok" {
                core.audit.ok(
                    "job.run",
                    AuditActor::system(),
                    Some(d.worker_id.clone()),
                    detail,
                );
            } else {
                core.audit.error(
                    "job.run",
                    AuditActor::system(),
                    Some(d.worker_id.clone()),
                    detail.clone(),
                    result.error.unwrap_or_else(|| result.status.clone()),
                );
                let mut data = detail;
                data["worker"] = json!(d.worker_id);
                rmm.webhooks.emit("task.failed", data.clone());
                core.emit_fleet_event(FleetEvent::RmmAlert {
                    event: "task.failed".to_string(),
                    data,
                    ts_ms: now_unix().saturating_mul(1000),
                });
            }
        });
    }

    /// Delivers due and queued jobs to online workers.
    pub fn run_due_jobs(&self, now: u64) {
        let online: HashMap<String, Arc<WorkerHandle>> = self
            .fleet
            .matching_workers(&Selector::All)
            .into_iter()
            .filter(|w| !w.is_draining())
            .map(|w| (w.info.id.clone(), w))
            .collect();
        let ids: BTreeSet<String> = online.keys().cloned().collect();
        for d in self.fleet.rmm.jobs.tick(now, &self.known_workers(), &ids) {
            if !creator_still_valid(&self.tokens, &d.created_by) {
                self.audit.denied(
                    "job.run",
                    AuditActor::system(),
                    Some(d.worker_id.clone()),
                    json!({ "job_id": d.job_id }),
                    "creator token is no longer active".to_string(),
                );
                continue;
            }
            if let Some(w) = online.get(&d.worker_id) {
                self.run_delivery(Arc::clone(w), d);
            }
        }
    }

    fn finished_tasks(&self) -> Vec<TaskRecord> {
        let mut records = self.history.query(&TaskQuery {
            limit: 500,
            ..Default::default()
        });
        records.retain(|r| r.status != "running");
        records
    }

    fn rmm_tick(&self, st: &mut LoopState) {
        let now = now_unix();
        let rmm = Arc::clone(&self.fleet.rmm);
        let live = self.fleet.matching_workers(&Selector::All);

        let gone: Vec<String> = st
            .online
            .keys()
            .filter(|id| !live.iter().any(|w| &w.info.id == *id))
            .cloned()
            .collect();
        for id in gone {
            st.online.remove(&id);
            let data = json!({ "worker": id });
            rmm.webhooks.emit("worker.offline", data.clone());
            self.emit_fleet_event(FleetEvent::RmmAlert {
                event: "worker.offline".to_string(),
                data,
                ts_ms: now.saturating_mul(1000),
            });
        }
        for w in &live {
            let id = w.info.id.clone();
            let due = st
                .online
                .get(&id)
                .is_none_or(|(conn, at)| *conn != w.conn_id || now >= at + INVENTORY_INTERVAL_SECS);
            if due {
                st.online.insert(id.clone(), (w.conn_id, now));
                let core = self.clone();
                let worker_id = id.clone();
                // Older workers answer "method not found"; that is not an error here.
                tokio::spawn(async move {
                    let _ = core.collect_inventory(&worker_id).await;
                });
            }
            if let Some(sample) = rmm.health.get(&id).last() {
                if sample.disk_pct < DISK_HIGH_PCT {
                    st.disk_high.remove(&id);
                } else if st.disk_high.insert(id.clone()) {
                    let data = json!({ "worker": id, "disk_pct": sample.disk_pct.round() });
                    rmm.webhooks.emit("disk.high", data.clone());
                    self.emit_fleet_event(FleetEvent::RmmAlert {
                        event: "disk.high".to_string(),
                        data,
                        ts_ms: now.saturating_mul(1000),
                    });
                }
            }
        }

        self.run_due_jobs(now);

        let finished = self.finished_tasks();
        for rec in &finished {
            if st.counted_tasks.contains(&rec.id) {
                continue;
            }
            rmm.record_task_usage(rec);
            // `task.interrupted` is emitted where the interruption is reported.
            if matches!(
                rec.status.as_str(),
                "failed" | "error" | "timeout" | "partial"
            ) {
                let data = json!({
                    "task_id": rec.id,
                    "workers": rec.workers,
                    "status": rec.status,
                });
                rmm.webhooks.emit("task.failed", data.clone());
                self.emit_fleet_event(FleetEvent::RmmAlert {
                    event: "task.failed".to_string(),
                    data,
                    ts_ms: now.saturating_mul(1000),
                });
            }
        }
        // Keep only ids that can still show up again.
        st.counted_tasks = finished.into_iter().map(|r| r.id).collect();

        if now >= st.last_slow + 60 {
            st.last_slow = now;
            for t in self.tokens.list() {
                if t.expiring_soon
                    && !t.exhausted
                    && t.bound_worker.is_none()
                    && st.expiring.insert(t.id.clone())
                {
                    let data =
                        json!({ "token_id": t.id, "name": t.name, "expires_at": t.expires_at });
                    rmm.webhooks.emit("token.expiring", data.clone());
                    self.emit_fleet_event(FleetEvent::RmmAlert {
                        event: "token.expiring".to_string(),
                        data,
                        ts_ms: now.saturating_mul(1000),
                    });
                }
            }
            rmm.usage.flush(now);
        }
    }

    /// Background scheduler, inventory collection, usage accounting and notifications.
    pub fn spawn_rmm_loop(&self) -> tokio::task::JoinHandle<()> {
        let core = self.clone();
        tokio::spawn(async move {
            let mut st = LoopState {
                // History persisted by an earlier run was already accounted for.
                counted_tasks: core.finished_tasks().into_iter().map(|r| r.id).collect(),
                ..Default::default()
            };
            let mut tick = tokio::time::interval(TICK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                core.rmm_tick(&mut st);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::task_history::{TaskActor, TaskKind, WorkerTaskResult};

    #[test]
    fn task_and_prompt_usage_attribution() {
        let rmm = Rmm::open(None).unwrap();
        let mut rec = TaskRecord::start(
            "b-1",
            TaskKind::Exec,
            TaskActor {
                channel: "admin".into(),
                token_id: Some("tk_1".into()),
                token_name: None,
                peer: None,
            },
            "all",
            "uptime",
            Value::Null,
        );
        rec.workers = vec!["a".into(), "b".into()];
        rec.output_bytes = 100;
        rec.finished_ms = Some(3_600_000);
        rec.results = vec![WorkerTaskResult {
            worker: "a".into(),
            duration_ms: 1500,
            ..Default::default()
        }];
        rmm.record_task_usage(&rec);
        rmm.record_prompt_usage("a", "tk_1", &json!({ "input": 7, "output": 3 }));
        let workers = rmm.usage.query(GroupBy::Worker, 0, u64::MAX);
        assert_eq!(workers.len(), 2);
        assert_eq!(workers[0].total.exec_secs, 2);
        assert_eq!(workers[0].total.prompt_tokens_in, 7);
        let tokens = rmm.usage.query(GroupBy::Token, 0, u64::MAX);
        assert_eq!(tokens[0].total.rpc_count, 2);
        assert_eq!(tokens[0].total.bytes_out, 100);
        assert_eq!(tokens[0].total.prompt_tokens_out, 3);
    }
}
