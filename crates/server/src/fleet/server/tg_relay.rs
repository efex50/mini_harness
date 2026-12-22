//! Server-side handlers for worker `fleet/tg_send`, `fleet/knowledge_call`, `fleet/bug_report` and
//! `worker/probe_subdir` RPCs.
//!
//! Security contract:
//! - Worker identity ALWAYS comes from the authenticated connection (`worker.info.id`), never
//!   from the JSON-RPC payload.
//! - Audit records for `tg.mm_send` record only metadata (`project_id`, `chat_id`, `turn_id`,
//!   `bytes`, `sha256_prefix`) — NEVER raw text or `OriginRef`.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::bail;
use harness_core::fleet::proto::{
    BugReportCallOutcome, BugReportCallParams, BugReportCallResult, KnowledgeCallOutcome,
    KnowledgeCallParams, KnowledgeCallResult, PROBE_SUBDIR, ProbeOutcome, ProbeSubdirParams,
    ProbeSubdirResult, TG_RELAY_MAX_CHARS, TgSendError, TgSendOutcome, TgSendParams, TgSendResult,
    constant_time_eq, digest_hex,
};
use harness_core::fleet::redact::redact_secrets;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::fleet::audit::AuditActor;
use crate::fleet::server::{FleetState, WorkerHandle};
use crate::fleet::store_util::now_unix;
use crate::telegram::relay::RelayRequest;

const RELAY_REPLY_TIMEOUT: Duration = Duration::from_secs(9);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

fn encode_tg_send_result(req_id: u64, outcome: TgSendOutcome) -> Value {
    serde_json::to_value(TgSendResult { req_id, outcome }).unwrap_or(Value::Null)
}

fn encode_knowledge_result(req_id: u64, outcome: KnowledgeCallOutcome) -> Value {
    serde_json::to_value(KnowledgeCallResult { req_id, outcome }).unwrap_or(Value::Null)
}

fn encode_bug_result(req_id: u64, outcome: Result<String, String>) -> Value {
    let outcome = match outcome {
        Ok(id) => BugReportCallOutcome::Ok { id },
        Err(message) => BugReportCallOutcome::Err { message },
    };
    serde_json::to_value(BugReportCallResult { req_id, outcome }).unwrap_or(Value::Null)
}

/// `role` is the worker's word: only a short plain token is kept.
fn plain_role(role: Option<&str>) -> Option<&str> {
    role.filter(|r| {
        !r.is_empty()
            && r.len() <= 32
            && r.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    })
}

impl FleetState {
    /// Handles an inbound worker `fleet/bug_report` JSON-RPC request.
    ///
    /// Authenticated like `fleet/knowledge_call`; project-less and confined tasks may report
    /// too, since the reply carries only the bug id.
    pub(super) fn handle_bug_report(&self, worker: &WorkerHandle, params: Value) -> Value {
        let fallback_req_id = params.get("req_id").and_then(Value::as_u64).unwrap_or(0);
        let Ok(parsed) = serde_json::from_value::<BugReportCallParams>(params) else {
            return encode_bug_result(
                fallback_req_id,
                Err("invalid fleet/bug_report parameters".to_string()),
            );
        };
        let outcome = self.record_worker_bug(worker, &parsed);
        encode_bug_result(parsed.req_id, outcome)
    }

    fn record_worker_bug(
        &self,
        worker: &WorkerHandle,
        parsed: &BugReportCallParams,
    ) -> Result<String, String> {
        let project_id = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = tasks.get(&parsed.task_id) else {
                return Err("bug report forbidden: unknown or finished task".to_string());
            };
            if entry.worker_id != worker.info.id
                || entry.worker_conn_id != worker.conn_id
                || !constant_time_eq(entry.ticket.as_bytes(), parsed.ticket.as_bytes())
            {
                return Err("bug report forbidden: invalid task credentials".to_string());
            }
            entry.project_id.clone()
        };
        let unavailable = || "bug tracker is unavailable".to_string();
        let hub = self.main_hub().ok_or_else(unavailable)?;
        let store = hub.bugs().ok_or_else(unavailable)?;

        // The rate-limit bucket excludes the role so it cannot mint new buckets.
        let source = match project_id.as_deref() {
            Some(pid) => format!("project:{pid}"),
            None => format!("worker:{}", worker.info.id),
        };
        let now = now_unix();
        hub.bug_limiter
            .check_and_take_at(&source, now)
            .map_err(|e| e.to_string())?;
        let reporter = match plain_role(parsed.role.as_deref()) {
            Some(role) => format!("{source}/{role}"),
            None => source,
        };
        let res = store
            .report_agent(
                &parsed.title,
                parsed.detail.as_deref().unwrap_or_default(),
                &reporter,
                now,
            )
            .map_err(|e| redact_secrets(&format!("{e:#}")))?;
        hub.bug_wake.notify_one();

        let actor = AuditActor::new("worker")
            .token(worker.token_id.clone(), worker.token_name.clone())
            .peer_str(worker.info.peer.clone());
        self.audit.ok(
            "bug.report",
            actor,
            Some(res.bug.id.clone()),
            json!({
                "bug_id": res.bug.id,
                "project_id": project_id,
                "occurrences": res.bug.occurrences,
                "is_new": res.is_new,
            }),
        );
        Ok(res.bug.id)
    }

    /// Handles an inbound worker `fleet/tg_send` JSON-RPC request using the authenticated
    /// connection's `worker.info.id`.
    pub(super) async fn handle_tg_send(&self, worker: &WorkerHandle, params: Value) -> Value {
        let fallback_req_id = params.get("req_id").and_then(Value::as_u64).unwrap_or(0);
        let Ok(parsed) = serde_json::from_value::<TgSendParams>(params) else {
            return encode_tg_send_result(
                fallback_req_id,
                TgSendOutcome::Denied {
                    reason: TgSendError::Forbidden,
                },
            );
        };

        let target = match self
            .origins
            .authorize(&parsed.origin, &worker.info.id, Instant::now())
        {
            Ok(target) => target,
            Err(reason) => {
                return encode_tg_send_result(parsed.req_id, TgSendOutcome::Denied { reason });
            }
        };

        let redacted = redact_secrets(&parsed.text);
        if redacted.chars().count() > TG_RELAY_MAX_CHARS {
            return encode_tg_send_result(
                parsed.req_id,
                TgSendOutcome::Denied {
                    reason: TgSendError::TooLarge,
                },
            );
        }

        let Some(tx) = self.tg_relay_tx() else {
            return encode_tg_send_result(
                parsed.req_id,
                TgSendOutcome::Denied {
                    reason: TgSendError::Unavailable,
                },
            );
        };

        let bytes = redacted.len();
        let sha256_prefix: String = digest_hex(&ring::digest::digest(
            &ring::digest::SHA256,
            redacted.as_bytes(),
        ))
        .chars()
        .take(16)
        .collect();
        let (reply_tx, reply_rx) = oneshot::channel();
        let req = RelayRequest {
            target: target.clone(),
            text: redacted,
            reply_tx,
        };
        if tx.try_send(req).is_err() {
            return encode_tg_send_result(
                parsed.req_id,
                TgSendOutcome::Denied {
                    reason: TgSendError::Unavailable,
                },
            );
        }

        let outcome = match tokio::time::timeout(RELAY_REPLY_TIMEOUT, reply_rx).await {
            Ok(Ok(outcome)) => outcome,
            _ => TgSendOutcome::Denied {
                reason: TgSendError::Unavailable,
            },
        };

        let actor = AuditActor::new("worker")
            .token(worker.token_id.clone(), worker.token_name.clone())
            .peer_str(worker.info.peer.clone());
        let detail = json!({
            "project_id": target.project_id,
            "chat_id": target.chat_id,
            "turn_id": target.turn_id,
            "bytes": bytes,
            "sha256_prefix": sha256_prefix,
        });
        match &outcome {
            TgSendOutcome::Sent => {
                self.audit
                    .ok("tg.mm_send", actor, Some(target.project_id), detail);
            }
            TgSendOutcome::Denied { reason } => {
                self.audit.denied(
                    "tg.mm_send",
                    actor,
                    Some(target.project_id),
                    detail,
                    &format!("{reason:?}"),
                );
            }
        }

        encode_tg_send_result(parsed.req_id, outcome)
    }

    /// Handles an inbound worker `fleet/knowledge_call` JSON-RPC request.
    ///
    /// Security contract:
    /// - Worker identity and connection come strictly from the authenticated `worker` handle.
    /// - `project_id` is derived exclusively from the active `TaskEntry` bound to
    ///   `(worker.info.id, worker.conn_id, parsed.task_id, parsed.ticket)` — NEVER from the
    ///   model or worker arguments.
    pub(super) async fn handle_knowledge_call(
        &self,
        worker: &WorkerHandle,
        params: Value,
    ) -> Value {
        let fallback_req_id = params.get("req_id").and_then(Value::as_u64).unwrap_or(0);
        let Ok(parsed) = serde_json::from_value::<KnowledgeCallParams>(params) else {
            return encode_knowledge_result(
                fallback_req_id,
                KnowledgeCallOutcome::Err {
                    message: "invalid fleet/knowledge_call parameters".to_string(),
                },
            );
        };

        let project_id = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = tasks.get(&parsed.task_id) else {
                return encode_knowledge_result(
                    parsed.req_id,
                    KnowledgeCallOutcome::Err {
                        message: "knowledge call forbidden: unknown or finished task".to_string(),
                    },
                );
            };
            if entry.worker_id != worker.info.id
                || entry.worker_conn_id != worker.conn_id
                || !constant_time_eq(entry.ticket.as_bytes(), parsed.ticket.as_bytes())
            {
                return encode_knowledge_result(
                    parsed.req_id,
                    KnowledgeCallOutcome::Err {
                        message: "knowledge call forbidden: invalid task credentials".to_string(),
                    },
                );
            }
            match &entry.project_id {
                Some(pid) => pid.clone(),
                None => {
                    return encode_knowledge_result(
                        parsed.req_id,
                        KnowledgeCallOutcome::Err {
                            message: "knowledge call forbidden: task is not bound to a project"
                                .to_string(),
                        },
                    );
                }
            }
        };

        if self.projects.get(&project_id).is_none_or(|p| p.confined) {
            return encode_knowledge_result(
                parsed.req_id,
                KnowledgeCallOutcome::Err {
                    message: "knowledge call forbidden: project is confined or unknown".to_string(),
                },
            );
        }

        let Some(hub) = self.main_hub() else {
            return encode_knowledge_result(
                parsed.req_id,
                KnowledgeCallOutcome::Err {
                    message: "knowledge base is unavailable".to_string(),
                },
            );
        };

        match hub
            .manager_knowledge_call(&project_id, None, &parsed.args)
            .await
        {
            Ok(text) => encode_knowledge_result(parsed.req_id, KnowledgeCallOutcome::Ok { text }),
            Err(err) => encode_knowledge_result(
                parsed.req_id,
                KnowledgeCallOutcome::Err {
                    message: redact_secrets(&format!("{err:#}")),
                },
            ),
        }
    }

    /// Probes `subdir` relative to `worker_id`'s root via `worker/probe_subdir`.
    pub async fn probe_subdir(
        &self,
        worker_id: &str,
        subdir: &str,
    ) -> anyhow::Result<ProbeOutcome> {
        self.probe_subdir_opts(worker_id, subdir, false).await
    }

    /// Ensures `subdir` exists under `worker_id`'s root via `worker/probe_subdir` (`create = true`).
    pub async fn ensure_subdir(
        &self,
        worker_id: &str,
        subdir: &str,
    ) -> anyhow::Result<ProbeOutcome> {
        self.probe_subdir_opts(worker_id, subdir, true).await
    }

    /// Probes `subdir` relative to `worker_id`'s root via `worker/probe_subdir`, creating it
    /// automatically if missing when `create` is `true`.
    pub async fn probe_subdir_opts(
        &self,
        worker_id: &str,
        subdir: &str,
        create: bool,
    ) -> anyhow::Result<ProbeOutcome> {
        let Some(worker) = self.worker(worker_id) else {
            bail!("worker `{worker_id}` is not online");
        };
        if !worker.caps().probe_subdir {
            bail!("worker `{worker_id}` does not support directory probing");
        }
        let req_id = self.probe_seq.fetch_add(1, Ordering::Relaxed);
        let payload = serde_json::to_value(ProbeSubdirParams {
            req_id,
            subdir: subdir.to_string(),
            create,
        })?;
        let val =
            match tokio::time::timeout(PROBE_TIMEOUT, worker.rpc.request(PROBE_SUBDIR, payload))
                .await
            {
                Ok(Ok(val)) => val,
                Ok(Err(err)) => bail!("probe_subdir failed on `{worker_id}`: {err}"),
                Err(_) => bail!("probe_subdir timed out on `{worker_id}`"),
            };
        let res: ProbeSubdirResult = serde_json::from_value(val)?;
        if res.req_id != req_id {
            bail!(
                "probe_subdir req_id mismatch (expected {req_id}, got {})",
                res.req_id
            );
        }
        Ok(res.outcome)
    }
}
