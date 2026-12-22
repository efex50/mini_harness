use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, broadcast, watch};
use tokio::task::JoinSet;

use crate::fleet::AdminCore;
use crate::fleet::audit::AuditActor;
use crate::fleet::proto::{EXEC_DEFAULT_MAX_BYTES, Selector, b64_encode};
use crate::fleet::server::{ExecEvent, ExecRequest, ExecResult};
use crate::fleet::task_history::{
    HeadTailBuffer, TaskActor, TaskKind, TaskRecord, WorkerTaskResult, summarize_output,
};
use crate::tools::ContentHasher;

pub const BULK_RING_MAX_EVENTS: usize = 4000;
pub const BULK_RING_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const BULK_BROADCAST_CAPACITY: usize = 1024;
pub const BULK_HISTORY_CAP: usize = 32;
pub const BULK_RETAINED_BYTES_CAP: usize = 256 * 1024;
pub const BULK_SAMPLE_BYTES_CAP: usize = 4096;
pub const BULK_MAX_WORKERS: usize = 512;

const EXEC_COALESCE_MAX_BYTES: usize = 32 * 1024;
const STREAM_TEXT_TRUNCATE_CHARS: usize = 4000;
const EXEC_CMD_MAX_BYTES: usize = 16 * 1024;

#[derive(Debug, Deserialize)]
pub struct BulkExecBody {
    pub selector: String,
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_parallel: Option<usize>,
    #[serde(skip)]
    pub runbook_id: Option<String>,
    #[serde(skip)]
    pub runbook_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BulkStreamEvent {
    pub seq: u64,
    pub ts_ms: u64,
    pub payload: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BulkCounts {
    pub ok: usize,
    pub failed: usize,
    pub timeout: usize,
    pub cancelled: usize,
    pub denied: usize,
    pub busy: usize,
    pub offline: usize,
}

impl BulkCounts {
    fn inc(&mut self, status: &str) {
        match status {
            "ok" => self.ok += 1,
            "timeout" => self.timeout += 1,
            "cancelled" => self.cancelled += 1,
            "denied" => self.denied += 1,
            "busy" => self.busy += 1,
            "offline" => self.offline += 1,
            _ => self.failed += 1,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BulkRow {
    pub worker: String,
    pub exec_id: Option<String>,
    pub status: String,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub bytes: u64,
    pub dropped_bytes: u64,
    pub output_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BulkGroup {
    pub key: String,
    pub exit_code: Option<i32>,
    pub status: String,
    pub workers: Vec<String>,
    pub sample: String,
    pub bytes: u64,
}

#[derive(Clone, Copy)]
struct BulkLimits {
    ring_max_events: usize,
    ring_max_bytes: usize,
    history_cap: usize,
}

impl Default for BulkLimits {
    fn default() -> Self {
        Self {
            ring_max_events: BULK_RING_MAX_EVENTS,
            ring_max_bytes: BULK_RING_MAX_BYTES,
            history_cap: BULK_HISTORY_CAP,
        }
    }
}

struct RingEntry {
    event: BulkStreamEvent,
    payload_bytes: usize,
}

struct BulkRowState {
    row: BulkRow,
    retained: Vec<u8>,
}

struct BulkMeta {
    bulk_id: String,
    command: String,
    cwd: Option<String>,
    selector: String,
    max_parallel: usize,
    timeout_ms: u64,
    actor: String,
    rerun_of: Option<String>,
    started_ms: u64,
}

struct BulkInner {
    rows: Vec<BulkRowState>,
    row_index: HashMap<String, usize>,
    done: bool,
    cancelled: bool,
    finished_ms: Option<u64>,
    duration_ms: Option<u64>,
    groups: Option<Vec<BulkGroup>>,
    next_seq: u64,
    ring: VecDeque<RingEntry>,
    total_bytes: usize,
    tx: broadcast::Sender<BulkStreamEvent>,
}

impl BulkInner {
    fn new(workers: &[String]) -> Self {
        let (tx, _) = broadcast::channel(BULK_BROADCAST_CAPACITY);
        let mut rows = Vec::with_capacity(workers.len());
        let mut row_index = HashMap::with_capacity(workers.len());
        for (i, worker) in workers.iter().enumerate() {
            row_index.insert(worker.clone(), i);
            rows.push(BulkRowState {
                row: BulkRow {
                    worker: worker.clone(),
                    exec_id: None,
                    status: "queued".to_string(),
                    exit_code: None,
                    duration_ms: None,
                    bytes: 0,
                    dropped_bytes: 0,
                    output_hash: None,
                },
                retained: Vec::new(),
            });
        }
        Self {
            rows,
            row_index,
            done: false,
            cancelled: false,
            finished_ms: None,
            duration_ms: None,
            groups: None,
            next_seq: 1,
            ring: VecDeque::new(),
            total_bytes: 0,
            tx,
        }
    }

    fn push_event(&mut self, payload: Value, limits: BulkLimits) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let event = BulkStreamEvent {
            seq,
            ts_ms: now_ms(),
            payload,
        };
        let payload_bytes = serde_json::to_vec(&event.payload)
            .map(|v| v.len())
            .unwrap_or(0);

        if payload_bytes <= limits.ring_max_bytes {
            while self.ring.len() >= limits.ring_max_events
                || (!self.ring.is_empty()
                    && self.total_bytes.saturating_add(payload_bytes) > limits.ring_max_bytes)
            {
                if let Some(evicted) = self.ring.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(evicted.payload_bytes);
                }
            }
            self.total_bytes = self.total_bytes.saturating_add(payload_bytes);
            self.ring.push_back(RingEntry {
                event: event.clone(),
                payload_bytes,
            });
        }

        let _ = self.tx.send(event);
    }

    fn counts(&self) -> BulkCounts {
        let mut counts = BulkCounts::default();
        for r in &self.rows {
            if matches!(r.row.status.as_str(), "queued" | "running") {
                continue;
            }
            counts.inc(&r.row.status);
        }
        counts
    }
}

struct BulkEntry {
    meta: BulkMeta,
    cancel_tx: watch::Sender<bool>,
    inner: Mutex<BulkInner>,
}

struct BulkStore {
    limits: BulkLimits,
    order: VecDeque<String>,
    bulks: HashMap<String, Arc<BulkEntry>>,
}

impl BulkStore {
    fn new(limits: BulkLimits) -> Self {
        Self {
            limits,
            order: VecDeque::new(),
            bulks: HashMap::new(),
        }
    }

    fn evict_finished(&mut self, max_keep: usize) {
        while self.order.len() > max_keep {
            let pos = self.order.iter().position(|id| {
                self.bulks
                    .get(id)
                    .map(|e| e.inner.lock().expect("bulk lock poisoned").done)
                    .unwrap_or(true)
            });
            let Some(idx) = pos else { break };
            if let Some(old_id) = self.order.remove(idx) {
                self.bulks.remove(&old_id);
            }
        }
    }

    fn insert(&mut self, bulk_id: String, entry: Arc<BulkEntry>) {
        self.evict_finished(self.limits.history_cap.saturating_sub(1));
        self.order.push_back(bulk_id.clone());
        self.bulks.insert(bulk_id, entry);
    }
}

/// Manages multi-worker bulk command executions with bounded parallelism, live SSE streaming,
/// output grouping, cancellation, and persistent task history.
pub struct BulkExecManager {
    core: AdminCore,
    store: Arc<Mutex<BulkStore>>,
}

impl BulkExecManager {
    pub fn new(core: AdminCore) -> Arc<Self> {
        Self::with_limits(core, BulkLimits::default())
    }

    fn with_limits(core: AdminCore, limits: BulkLimits) -> Arc<Self> {
        Arc::new(Self {
            core,
            store: Arc::new(Mutex::new(BulkStore::new(limits))),
        })
    }

    /// Validates and starts a bulk exec across all workers matching `body.selector`.
    pub fn start(
        &self,
        body: BulkExecBody,
        actor: AuditActor,
        task_actor: TaskActor,
        rerun_of: Option<String>,
    ) -> Result<(String, Vec<String>), (u16, String)> {
        self.start_scoped(body, actor, task_actor, rerun_of, None)
    }

    /// [`Self::start`] limited to the workers in `allowed` (R10 group scope).
    pub fn start_scoped(
        &self,
        body: BulkExecBody,
        actor: AuditActor,
        task_actor: TaskActor,
        rerun_of: Option<String>,
        allowed: Option<&std::collections::HashSet<String>>,
    ) -> Result<(String, Vec<String>), (u16, String)> {
        if body.command.trim().is_empty() {
            return Err((400, "command must not be empty".to_string()));
        }
        if body.command.len() > EXEC_CMD_MAX_BYTES {
            return Err((
                400,
                format!("command exceeds {} KiB limit", EXEC_CMD_MAX_BYTES / 1024),
            ));
        }

        let selector_str = body.selector.trim().to_string();
        let selector = Selector::parse(&selector_str).map_err(|e| (400, e.to_string()))?;
        let mut matched = self.core.fleet.matching_workers(&selector);
        if let Some(allowed) = allowed {
            let before = matched.len();
            matched.retain(|w| allowed.contains(&w.info.id));
            if matched.is_empty() && before > 0 {
                return Err((
                    403,
                    format!("all {before} matched workers are outside your group scope"),
                ));
            }
        }
        if matched.is_empty() {
            return Err((404, format!("no workers match selector `{selector_str}`")));
        }
        if matched.len() > BULK_MAX_WORKERS {
            return Err((
                400,
                format!(
                    "selector matches {} workers (max {BULK_MAX_WORKERS})",
                    matched.len()
                ),
            ));
        }

        let cwd = trim_non_empty(body.cwd);
        let timeout_ms = body.timeout_ms.unwrap_or(60_000).clamp(100, 3_600_000);
        let max_parallel = body.max_parallel.unwrap_or(16).clamp(1, 128);
        let bulk_id = self.core.fleet.next_task_id("b");
        let workers: Vec<String> = matched.iter().map(|w| w.info.id.clone()).collect();
        let actor_label = actor
            .token_name
            .as_deref()
            .map(normalize_actor_name)
            .unwrap_or("admin")
            .to_string();

        let mut params = json!({
            "cwd": cwd,
            "timeout_ms": timeout_ms,
            "max_parallel": max_parallel,
        });
        if let Some(ref rb_id) = body.runbook_id {
            params["runbook_id"] = json!(rb_id);
        }
        if let Some(ref rb_name) = body.runbook_name {
            params["runbook_name"] = json!(rb_name);
        }

        let mut rec = TaskRecord::start(
            &bulk_id,
            TaskKind::Exec,
            task_actor,
            &selector_str,
            &body.command,
            params,
        );
        rec.workers = workers.clone();
        rec.rerun_of = rerun_of.clone();
        self.core.history.insert(rec);

        let (cancel_tx, _) = watch::channel(false);
        let entry = Arc::new(BulkEntry {
            meta: BulkMeta {
                bulk_id: bulk_id.clone(),
                command: truncate_text(&body.command, STREAM_TEXT_TRUNCATE_CHARS),
                cwd: cwd.clone(),
                selector: selector_str.clone(),
                max_parallel,
                timeout_ms,
                actor: actor_label.clone(),
                rerun_of,
                started_ms: now_ms(),
            },
            cancel_tx,
            inner: Mutex::new(BulkInner::new(&workers)),
        });

        let limits = {
            let mut store = self.store.lock().expect("bulk store lock poisoned");
            let limits = store.limits;
            store.insert(bulk_id.clone(), Arc::clone(&entry));
            limits
        };

        {
            let mut inner = entry.inner.lock().expect("bulk lock poisoned");
            inner.push_event(
                json!({
                    "kind": "bulk_start",
                    "bulk_id": bulk_id,
                    "command": entry.meta.command,
                    "cwd": cwd,
                    "selector": selector_str,
                    "workers": workers,
                    "max_parallel": max_parallel,
                    "actor": actor_label,
                }),
                limits,
            );
        }

        let core = self.core.clone();
        let store = Arc::clone(&self.store);
        let entry_clone = Arc::clone(&entry);
        let bid = bulk_id.clone();
        let command = body.command;
        let sel_for_audit = selector_str;

        tokio::spawn(async move {
            let started = Instant::now();
            let sem = Arc::new(Semaphore::new(max_parallel));
            let mut join_set: JoinSet<WorkerTaskResult> = JoinSet::new();
            let total = matched.len();

            for worker in matched {
                let worker_id = worker.info.id.clone();
                let entry = Arc::clone(&entry_clone);
                let core = core.clone();
                let sem = Arc::clone(&sem);
                let mut cancel_rx = entry.cancel_tx.subscribe();
                let command = command.clone();
                let cwd = cwd.clone();
                let bid = bid.clone();

                join_set.spawn(async move {
                    let permit = tokio::select! {
                        biased;
                        _ = cancel_rx.wait_for(|&c| c) => None,
                        res = sem.acquire_owned() => res.ok(),
                    };

                    let Some(_permit) = permit else {
                        return finalize_queued_cancelled(&entry, &worker_id, &core, &bid, limits);
                    };

                    let handle = {
                        let mut inner = entry.inner.lock().expect("bulk lock poisoned");
                        if inner.cancelled {
                            drop(inner);
                            return finalize_queued_cancelled(
                                &entry, &worker_id, &core, &bid, limits,
                            );
                        }
                        let handle = core.fleet.start_exec(
                            &worker,
                            ExecRequest {
                                command,
                                cwd,
                                timeout_ms,
                                max_bytes: EXEC_DEFAULT_MAX_BYTES,
                            },
                        );
                        let eid = handle.exec_id.clone();
                        if let Some(&idx) = inner.row_index.get(&worker_id) {
                            inner.rows[idx].row.exec_id = Some(eid.clone());
                            inner.rows[idx].row.status = "running".to_string();
                        }
                        inner.push_event(
                            json!({
                                "kind": "row",
                                "worker": worker_id,
                                "exec_id": eid,
                                "status": "running",
                            }),
                            limits,
                        );
                        handle
                    };

                    let eid = handle.exec_id;
                    let mut events = handle.events;
                    let mut pending: Option<ExecEvent> = None;
                    let mut hasher = ContentHasher::new();
                    let mut out_buf = HeadTailBuffer::new(64 * 1024);
                    let mut retained = Vec::new();
                    let mut total_bytes: u64 = 0;

                    loop {
                        let first = match pending.take() {
                            Some(ev) => ev,
                            None => match events.recv().await {
                                Some(ev) => ev,
                                None => break,
                            },
                        };
                        match first {
                            ExecEvent::Gap { bytes } => {
                                let mut inner = entry.inner.lock().expect("bulk lock poisoned");
                                inner.push_event(
                                    json!({
                                        "kind": "gap",
                                        "worker": worker_id,
                                        "exec_id": eid,
                                        "dropped": bytes,
                                    }),
                                    limits,
                                );
                            }
                            ExecEvent::Out { stream, mut data } => {
                                while data.len() < EXEC_COALESCE_MAX_BYTES {
                                    match events.try_recv() {
                                        Ok(ExecEvent::Out {
                                            stream: next_stream,
                                            data: next_data,
                                        }) if next_stream == stream
                                            && data.len().saturating_add(next_data.len())
                                                <= EXEC_COALESCE_MAX_BYTES =>
                                        {
                                            data.extend_from_slice(&next_data);
                                        }
                                        Ok(other) => {
                                            pending = Some(other);
                                            break;
                                        }
                                        Err(_) => break,
                                    }
                                }
                                hasher.update(&data);
                                total_bytes = total_bytes.saturating_add(data.len() as u64);
                                out_buf.push(&data);
                                if retained.len() < BULK_RETAINED_BYTES_CAP {
                                    let take =
                                        data.len().min(BULK_RETAINED_BYTES_CAP - retained.len());
                                    retained.extend_from_slice(&data[..take]);
                                }
                                let mut inner = entry.inner.lock().expect("bulk lock poisoned");
                                if let Some(&idx) = inner.row_index.get(&worker_id) {
                                    inner.rows[idx].row.bytes = total_bytes;
                                }
                                inner.push_event(
                                    json!({
                                        "kind": "out",
                                        "worker": worker_id,
                                        "exec_id": eid,
                                        "stream": stream,
                                        "b64": b64_encode(&data),
                                    }),
                                    limits,
                                );
                            }
                        }
                    }

                    let res = match handle.done.await {
                        Ok(r) => r,
                        Err(_) => ExecResult {
                            exec_id: eid.clone(),
                            worker: worker_id.clone(),
                            status: "failed".to_string(),
                            exit_code: None,
                            duration_ms: 0,
                            error: Some("exec task aborted".to_string()),
                            dropped_bytes: 0,
                            streamed: false,
                        },
                    };

                    let row_status = normalize_row_status(&res.status);
                    let output_hash = hasher.finish();
                    let summary = out_buf.to_summary();

                    let code_str = res
                        .exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "-".to_string());
                    let retained_text = String::from_utf8_lossy(&retained);
                    let formatted = format!(
                        "=== {worker_id} ({row_status}, exit {code_str}) ===\n{retained_text}\n"
                    );
                    core.history.append_output(&bid, formatted.as_bytes());

                    {
                        let mut inner = entry.inner.lock().expect("bulk lock poisoned");
                        if let Some(&idx) = inner.row_index.get(&worker_id) {
                            let row_state = &mut inner.rows[idx];
                            row_state.row.status = row_status.to_string();
                            row_state.row.exit_code = res.exit_code;
                            row_state.row.duration_ms = Some(res.duration_ms);
                            row_state.row.bytes = total_bytes;
                            row_state.row.dropped_bytes = res.dropped_bytes;
                            row_state.row.output_hash = Some(output_hash);
                            row_state.retained = retained;
                        }
                        inner.push_event(
                            json!({
                                "kind": "row",
                                "worker": worker_id,
                                "exec_id": eid,
                                "status": row_status,
                            }),
                            limits,
                        );
                        inner.push_event(
                            json!({
                                "kind": "exit",
                                "worker": worker_id,
                                "exec_id": eid,
                                "status": row_status,
                                "exit_code": res.exit_code,
                                "duration_ms": res.duration_ms,
                                "dropped_bytes": res.dropped_bytes,
                            }),
                            limits,
                        );
                    }

                    WorkerTaskResult {
                        worker: worker_id,
                        status: row_status.to_string(),
                        exit_code: res.exit_code,
                        duration_ms: res.duration_ms,
                        summary,
                    }
                });
            }

            let mut worker_results = Vec::with_capacity(total);
            while let Some(joined) = join_set.join_next().await {
                if let Ok(wr) = joined {
                    worker_results.push(wr);
                }
            }
            worker_results.sort_by(|a, b| a.worker.cmp(&b.worker));

            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let finished_ms = now_ms();

            let (counts, groups) = {
                let mut inner = entry_clone.inner.lock().expect("bulk lock poisoned");
                let counts = inner.counts();
                let groups = build_groups(&inner.rows);
                inner.done = true;
                inner.finished_ms = Some(finished_ms);
                inner.duration_ms = Some(duration_ms);
                inner.groups = Some(groups.clone());
                inner.push_event(
                    json!({
                        "kind": "bulk_done",
                        "bulk_id": bid,
                        "counts": counts,
                        "groups": groups,
                        "duration_ms": duration_ms,
                    }),
                    limits,
                );
                (counts, groups)
            };
            let _ = groups;

            {
                let mut s = store.lock().expect("bulk store lock poisoned");
                let cap = s.limits.history_cap;
                s.evict_finished(cap);
            }

            let final_status = if counts.ok == total {
                "ok"
            } else if counts.ok == 0 {
                "failed"
            } else {
                "partial"
            };
            let shared_exit_code = worker_results.first().and_then(|first| {
                first.exit_code.filter(|code| {
                    worker_results.len() == total
                        && worker_results.iter().all(|r| r.exit_code == Some(*code))
                })
            });
            let overall_summary = if worker_results.len() == 1 {
                worker_results[0].summary.clone()
            } else {
                let joined = worker_results
                    .iter()
                    .map(|r| format!("[{}: {}] {}", r.worker, r.status, r.summary))
                    .collect::<Vec<_>>()
                    .join("\n");
                summarize_output(&joined)
            };
            core.history.finish(&bid, final_status, |rec| {
                rec.exit_code = shared_exit_code;
                rec.summary = overall_summary;
                rec.results = worker_results;
            });

            let audit_detail = json!({
                "bulk_id": bid,
                "selector": sel_for_audit,
                "counts": counts,
                "duration_ms": duration_ms,
            });
            if counts.ok == total {
                core.audit
                    .ok("bulk.exec.done", actor, Some(bid), audit_detail);
            } else {
                core.audit.error(
                    "bulk.exec.done",
                    actor,
                    Some(bid),
                    audit_detail,
                    format!("bulk exec finished: {}/{} ok", counts.ok, total),
                );
            }
        });

        Ok((bulk_id, workers))
    }

    /// Returns a JSON snapshot of `bulk_id` (meta, rows, counts, and groups if done).
    /// Worker ids targeted by a bulk.
    pub fn workers_of(&self, bulk_id: &str) -> Option<Vec<String>> {
        let store = self.store.lock().expect("bulk store lock poisoned");
        let entry = store.bulks.get(bulk_id)?;
        let inner = entry.inner.lock().expect("bulk lock poisoned");
        Some(inner.rows.iter().map(|r| r.row.worker.clone()).collect())
    }

    pub fn snapshot(&self, bulk_id: &str) -> Option<Value> {
        let entry = {
            let store = self.store.lock().expect("bulk store lock poisoned");
            store.bulks.get(bulk_id).cloned()
        }?;
        let inner = entry.inner.lock().expect("bulk lock poisoned");
        let rows: Vec<&BulkRow> = inner.rows.iter().map(|r| &r.row).collect();
        let counts = inner.counts();
        let mut obj = json!({
            "bulk_id": entry.meta.bulk_id,
            "command": entry.meta.command,
            "cwd": entry.meta.cwd,
            "selector": entry.meta.selector,
            "max_parallel": entry.meta.max_parallel,
            "timeout_ms": entry.meta.timeout_ms,
            "actor": entry.meta.actor,
            "rerun_of": entry.meta.rerun_of,
            "started_ms": entry.meta.started_ms,
            "finished_ms": inner.finished_ms,
            "duration_ms": inner.duration_ms,
            "done": inner.done,
            "cancelled": inner.cancelled,
            "counts": counts,
            "rows": rows,
        });
        if let Some(ref groups) = inner.groups {
            obj["groups"] = json!(groups);
        }
        Some(obj)
    }

    /// Lists recent bulks, newest first.
    pub fn list(&self) -> Vec<Value> {
        let entries: Vec<Arc<BulkEntry>> = {
            let store = self.store.lock().expect("bulk store lock poisoned");
            store
                .order
                .iter()
                .rev()
                .filter_map(|id| store.bulks.get(id).cloned())
                .collect()
        };
        entries
            .into_iter()
            .map(|entry| {
                let inner = entry.inner.lock().expect("bulk lock poisoned");
                json!({
                    "id": entry.meta.bulk_id,
                    "command": entry.meta.command,
                    "selector": entry.meta.selector,
                    "counts": inner.counts(),
                    "done": inner.done,
                    "started_ms": entry.meta.started_ms,
                    "duration_ms": inner.duration_ms,
                })
            })
            .collect()
    }

    /// Subscribes to `bulk_id`'s SSE stream, returning backlog events after `last_seq` and a receiver.
    pub fn subscribe(
        &self,
        bulk_id: &str,
        last_seq: Option<u64>,
    ) -> Option<(Vec<BulkStreamEvent>, broadcast::Receiver<BulkStreamEvent>)> {
        let entry = {
            let store = self.store.lock().expect("bulk store lock poisoned");
            store.bulks.get(bulk_id).cloned()
        }?;
        let inner = entry.inner.lock().expect("bulk lock poisoned");
        let rx = inner.tx.subscribe();
        let backlog = match last_seq {
            Some(last) => {
                let oldest_present = inner
                    .ring
                    .front()
                    .map(|r| r.event.seq)
                    .unwrap_or(inner.next_seq);
                let mut out = Vec::new();
                if last.saturating_add(1) < oldest_present {
                    let dropped = oldest_present - last - 1;
                    out.push(BulkStreamEvent {
                        seq: 0,
                        ts_ms: now_ms(),
                        payload: json!({
                            "kind": "gap",
                            "dropped": dropped,
                        }),
                    });
                }
                out.extend(
                    inner
                        .ring
                        .iter()
                        .filter(|r| r.event.seq > last)
                        .map(|r| r.event.clone()),
                );
                out
            }
            None => inner.ring.iter().map(|r| r.event.clone()).collect(),
        };
        Some((backlog, rx))
    }

    /// Cancels a running bulk exec: queued rows become `cancelled` without running, and running
    /// rows receive `fleet.cancel_exec`.
    pub fn cancel(&self, bulk_id: &str) -> bool {
        let Some(entry) = ({
            let store = self.store.lock().expect("bulk store lock poisoned");
            store.bulks.get(bulk_id).cloned()
        }) else {
            return false;
        };
        let limits = self.store.lock().expect("bulk store lock poisoned").limits;

        let running: Vec<(String, String)> = {
            let mut inner = entry.inner.lock().expect("bulk lock poisoned");
            if inner.done {
                return false;
            }
            inner.cancelled = true;
            let mut to_emit = Vec::new();
            let mut running = Vec::new();
            for row_state in &mut inner.rows {
                match row_state.row.status.as_str() {
                    "queued" => {
                        row_state.row.status = "cancelled".to_string();
                        row_state.row.duration_ms = Some(0);
                        to_emit.push(row_state.row.worker.clone());
                    }
                    "running" => {
                        if let Some(ref eid) = row_state.row.exec_id {
                            running.push((row_state.row.worker.clone(), eid.clone()));
                        }
                    }
                    _ => {}
                }
            }
            for worker in to_emit {
                inner.push_event(
                    json!({
                        "kind": "row",
                        "worker": worker,
                        "exec_id": Value::Null,
                        "status": "cancelled",
                    }),
                    limits,
                );
            }
            running
        };

        let _ = entry.cancel_tx.send(true);
        for (worker, eid) in running {
            let _ = self.core.fleet.cancel_exec(&eid, &worker);
        }
        true
    }
}

fn finalize_queued_cancelled(
    entry: &BulkEntry,
    worker_id: &str,
    core: &AdminCore,
    bulk_id: &str,
    limits: BulkLimits,
) -> WorkerTaskResult {
    {
        let mut inner = entry.inner.lock().expect("bulk lock poisoned");
        if let Some(&idx) = inner.row_index.get(worker_id) {
            let was_queued = inner.rows[idx].row.status == "queued";
            if was_queued {
                inner.rows[idx].row.status = "cancelled".to_string();
                inner.rows[idx].row.duration_ms = Some(0);
                inner.push_event(
                    json!({
                        "kind": "row",
                        "worker": worker_id,
                        "exec_id": Value::Null,
                        "status": "cancelled",
                    }),
                    limits,
                );
            }
        }
    }
    let formatted = format!("=== {worker_id} (cancelled, exit -) ===\n\n");
    core.history.append_output(bulk_id, formatted.as_bytes());
    WorkerTaskResult {
        worker: worker_id.to_string(),
        status: "cancelled".to_string(),
        exit_code: None,
        duration_ms: 0,
        summary: String::new(),
    }
}

fn build_groups(rows: &[BulkRowState]) -> Vec<BulkGroup> {
    let mut map: HashMap<(String, Option<i32>, Option<String>), usize> = HashMap::new();
    let mut groups: Vec<BulkGroup> = Vec::new();

    for r in rows {
        let key_tuple = (
            r.row.status.clone(),
            r.row.exit_code,
            r.row.output_hash.clone(),
        );
        if let Some(&idx) = map.get(&key_tuple) {
            groups[idx].workers.push(r.row.worker.clone());
        } else {
            let exit_str = r
                .row
                .exit_code
                .map_or_else(|| "none".to_string(), |c| c.to_string());
            let hash_str = r.row.output_hash.as_deref().unwrap_or("none");
            let key = format!("{}:{exit_str}:{hash_str}", r.row.status);
            let sample_len = r.retained.len().min(BULK_SAMPLE_BYTES_CAP);
            let sample = String::from_utf8_lossy(&r.retained[..sample_len]).into_owned();
            let idx = groups.len();
            map.insert(key_tuple, idx);
            groups.push(BulkGroup {
                key,
                exit_code: r.row.exit_code,
                status: r.row.status.clone(),
                workers: vec![r.row.worker.clone()],
                sample,
                bytes: r.row.bytes,
            });
        }
    }

    for g in &mut groups {
        g.workers.sort();
    }
    groups.sort_by(|a, b| {
        b.workers
            .len()
            .cmp(&a.workers.len())
            .then_with(|| a.key.cmp(&b.key))
    });
    groups
}

fn normalize_row_status(status: &str) -> &'static str {
    match status {
        "ok" => "ok",
        "timeout" => "timeout",
        "cancelled" => "cancelled",
        "denied" => "denied",
        "busy" => "busy",
        "offline" => "offline",
        _ => "failed",
    }
}

fn trim_non_empty(opt: Option<String>) -> Option<String> {
    opt.and_then(|s| {
        let t = s.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    })
}

fn normalize_actor_name(name: &str) -> &str {
    let t = name.trim();
    if t.is_empty() { "admin" } else { t }
}

fn truncate_text(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let kept: String = s.chars().take(max_chars).collect();
    format!("{kept}… (+{} chars)", count - max_chars)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BackendPreset;
    use crate::fleet::proto::{
        FLEET_PROTO_VERSION, FleetServerConfig, Welcome, WorkerCaps, WorkerHello,
    };
    use crate::fleet::server::FleetState;
    use crate::remote::{ServerConfig, serve_with_listener};
    use crate::tools::content_hash;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    fn test_manager(limits: BulkLimits) -> Arc<BulkExecManager> {
        let fleet = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        BulkExecManager::with_limits(fleet.admin_core(), limits)
    }

    fn make_row_state(
        worker: &str,
        status: &str,
        exit_code: Option<i32>,
        output: &[u8],
    ) -> BulkRowState {
        let mut retained = output.to_vec();
        retained.truncate(BULK_RETAINED_BYTES_CAP);
        BulkRowState {
            row: BulkRow {
                worker: worker.to_string(),
                exec_id: Some(format!("x-{worker}")),
                status: status.to_string(),
                exit_code,
                duration_ms: Some(10),
                bytes: output.len() as u64,
                dropped_bytes: 0,
                output_hash: Some(content_hash(output)),
            },
            retained,
        }
    }

    #[test]
    fn grouping_merges_identical_outputs_and_splits_different_exit_codes() {
        let rows = vec![
            make_row_state("w1", "ok", Some(0), b"same\n"),
            make_row_state("w2", "failed", Some(1), b"same\n"),
            make_row_state("w3", "ok", Some(0), b"same\n"),
            make_row_state("w4", "ok", Some(0), b"different\n"),
            make_row_state("w5", "failed", Some(2), b"same\n"),
            make_row_state("w6", "ok", Some(0), b"same\n"),
        ];
        let groups = build_groups(&rows);
        // Group sizes: [w1, w3, w6] (3), then three groups of size 1.
        assert_eq!(groups.len(), 4);
        assert_eq!(groups[0].workers, vec!["w1", "w3", "w6"]);
        assert_eq!(groups[0].status, "ok");
        assert_eq!(groups[0].exit_code, Some(0));
        assert_eq!(groups[0].sample, "same\n");
        assert_eq!(groups[0].bytes, 5);

        // Exit code 1 vs exit code 2 vs different output are all split.
        let single_workers: Vec<&str> = groups[1..]
            .iter()
            .flat_map(|g| g.workers.iter().map(String::as_str))
            .collect();
        assert_eq!(single_workers.len(), 3);
        assert!(
            groups[1..]
                .iter()
                .any(|g| g.workers == vec!["w2"] && g.exit_code == Some(1))
        );
        assert!(
            groups[1..]
                .iter()
                .any(|g| g.workers == vec!["w5"] && g.exit_code == Some(2))
        );
        assert!(
            groups[1..]
                .iter()
                .any(|g| g.workers == vec!["w4"] && g.sample == "different\n")
        );
    }

    #[test]
    fn grouping_truncates_sample_to_4096_bytes_with_lossy_utf8() {
        let mut big = vec![b'a'; 5000];
        // Place a multi-byte UTF-8 sequence straddling byte 4096.
        big[4095] = 0xE2;
        big[4096] = 0x82;
        big[4097] = 0xAC;
        let rows = vec![make_row_state("w1", "ok", Some(0), &big)];
        let groups = build_groups(&rows);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].bytes, 5000);
        assert!(groups[0].sample.starts_with(&"a".repeat(4095)));
        assert!(groups[0].sample.ends_with('\u{FFFD}'));
    }

    #[test]
    fn ring_eviction_by_count_and_bytes_and_resume_gap() {
        let mgr = test_manager(BulkLimits {
            ring_max_events: 4,
            ring_max_bytes: 1024 * 1024,
            history_cap: 32,
        });
        let entry = Arc::new(BulkEntry {
            meta: BulkMeta {
                bulk_id: "b-1".to_string(),
                command: "echo".to_string(),
                cwd: None,
                selector: "all".to_string(),
                max_parallel: 1,
                timeout_ms: 1000,
                actor: "admin".to_string(),
                rerun_of: None,
                started_ms: 1,
            },
            cancel_tx: watch::channel(false).0,
            inner: Mutex::new(BulkInner::new(&["w1".to_string()])),
        });
        let limits = {
            let mut store = mgr.store.lock().unwrap();
            let l = store.limits;
            store.insert("b-1".to_string(), Arc::clone(&entry));
            l
        };
        for i in 1..=6 {
            entry
                .inner
                .lock()
                .unwrap()
                .push_event(json!({ "kind": "row", "i": i }), limits);
        }

        let (all, _rx) = mgr.subscribe("b-1", None).unwrap();
        assert_eq!(
            all.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![3, 4, 5, 6]
        );

        let (tail, _) = mgr.subscribe("b-1", Some(4)).unwrap();
        assert_eq!(tail.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![5, 6]);

        let (with_gap, _) = mgr.subscribe("b-1", Some(1)).unwrap();
        assert_eq!(with_gap[0].seq, 0);
        assert_eq!(with_gap[0].payload, json!({ "kind": "gap", "dropped": 1 }));
        assert_eq!(
            with_gap[1..].iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![3, 4, 5, 6]
        );

        // Byte-cap eviction.
        let mgr2 = test_manager(BulkLimits {
            ring_max_events: 4000,
            ring_max_bytes: 256,
            history_cap: 32,
        });
        let entry2 = Arc::new(BulkEntry {
            meta: BulkMeta {
                bulk_id: "b-2".to_string(),
                command: "echo".to_string(),
                cwd: None,
                selector: "all".to_string(),
                max_parallel: 1,
                timeout_ms: 1000,
                actor: "admin".to_string(),
                rerun_of: None,
                started_ms: 1,
            },
            cancel_tx: watch::channel(false).0,
            inner: Mutex::new(BulkInner::new(&["w1".to_string()])),
        });
        let limits2 = {
            let mut store = mgr2.store.lock().unwrap();
            let l = store.limits;
            store.insert("b-2".to_string(), Arc::clone(&entry2));
            l
        };
        let big = "x".repeat(100);
        for i in 1..=4 {
            entry2
                .inner
                .lock()
                .unwrap()
                .push_event(json!({ "kind": "out", "i": i, "d": big }), limits2);
        }
        let (kept, _) = mgr2.subscribe("b-2", None).unwrap();
        assert!(kept.len() < 4);
        assert_eq!(kept.last().unwrap().payload["i"], 4);
    }

    #[test]
    fn bulk_store_evicts_oldest_finished_beyond_cap() {
        let mgr = test_manager(BulkLimits {
            ring_max_events: 100,
            ring_max_bytes: 1024 * 1024,
            history_cap: 2,
        });
        let mk = |id: &str, done: bool| {
            let mut inner = BulkInner::new(&["w1".to_string()]);
            inner.done = done;
            Arc::new(BulkEntry {
                meta: BulkMeta {
                    bulk_id: id.to_string(),
                    command: "echo".to_string(),
                    cwd: None,
                    selector: "all".to_string(),
                    max_parallel: 1,
                    timeout_ms: 1000,
                    actor: "admin".to_string(),
                    rerun_of: None,
                    started_ms: 1,
                },
                cancel_tx: watch::channel(false).0,
                inner: Mutex::new(inner),
            })
        };
        {
            let mut store = mgr.store.lock().unwrap();
            store.insert("b-1".to_string(), mk("b-1", true));
            store.insert("b-2".to_string(), mk("b-2", false));
            store.insert("b-3".to_string(), mk("b-3", true));
            assert!(!store.bulks.contains_key("b-1"));
            assert!(store.bulks.contains_key("b-2"));
            assert!(store.bulks.contains_key("b-3"));
        }
    }

    #[tokio::test]
    async fn cancel_marks_queued_rows_cancelled_without_running() {
        let fleet_cfg = FleetServerConfig::default();
        let fleet = Arc::new(FleetState::new(fleet_cfg.clone(), None));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv_cfg = ServerConfig {
            listen: addr.to_string(),
            token: None,
            default_backend: BackendPreset::Custom,
            custom_cmd: Some("cat".to_string()),
            allow_agent_tools: false,
            fleet: fleet_cfg,
            tls: None,
            idle_release: std::time::Duration::ZERO,
            remote_use_accounts: true,
            remote_allow_account_pin: true,
            ..Default::default()
        };
        let accept_fleet = Arc::clone(&fleet);
        let accept_task = tokio::spawn(async move {
            let _ = serve_with_listener(listener, srv_cfg, accept_fleet).await;
        });

        let release = Arc::new(tokio::sync::Notify::new());
        let mut worker_tasks = Vec::new();

        for id in ["w1", "w2", "w3"] {
            let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let (r, mut w) = stream.into_split();
            let hello = WorkerHello {
                msg_type: "worker_hello".to_string(),
                proto: FLEET_PROTO_VERSION,
                token: None,
                id: id.to_string(),
                nonce: format!("n-{id}"),
                version: "0.1.0".to_string(),
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                hostname: "h".to_string(),
                cwd: "/tmp".to_string(),
                tags: Vec::new(),
                permission: "auto-read".to_string(),
                allow_outside_workspace: false,
                caps: WorkerCaps {
                    subdir: false,
                    scope: false,
                    backends: Vec::new(),
                    tools: vec!["shell".to_string()],
                    prompt: false,
                    max_tasks: 1,
                    max_inflight: 2,
                    control: false,
                    exec_stream: false,
                    shell_pty: false,
                    shell_reattach: false,
                    introspect: false,
                    configure: false,
                    remote_approval: false,
                    sessions: false,
                    files: false,
                    upload: false,
                    ed25519_auth: false,
                    skills: false,
                    tg_relay: false,
                    knowledge_relay: false,
                    probe_subdir: false,
                    confined: false,
                    scoped_tool_call: false,
                    pre_approved_exec: false,
                    task_steer: false,
                },
                auth_mode: None,
                pubkey: None,
                new_pubkey: None,
                worker_name: None,
            };
            let mut s = serde_json::to_string(&hello).unwrap();
            s.push('\n');
            w.write_all(s.as_bytes()).await.unwrap();
            let mut reader = BufReader::new(r);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let welcome: Welcome = serde_json::from_str(line.trim()).unwrap();
            assert!(welcome.ok);

            let rel = Arc::clone(&release);
            let wid = id.to_string();
            worker_tasks.push(tokio::spawn(async move {
                let mut lines = reader.lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let msg: Value = serde_json::from_str(&l).unwrap();
                    let result = match msg.get("method").and_then(Value::as_str) {
                        Some("ping") => json!({ "ok": true }),
                        Some("harness/tool_call") => {
                            if wid == "w1" {
                                rel.notified().await;
                            }
                            json!({ "output": "done\n", "isError": false, "exitCode": 0 })
                        }
                        _ => continue,
                    };
                    let mut resp = serde_json::to_string(&json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": result,
                    }))
                    .unwrap();
                    resp.push('\n');
                    if w.write_all(resp.as_bytes()).await.is_err() {
                        break;
                    }
                    let _ = w.flush().await;
                }
            }));
        }

        // Wait until all 3 workers are registered.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while fleet.matching_workers(&Selector::All).len() != 3 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("all 3 workers must register");

        let mgr = BulkExecManager::new(fleet.admin_core());
        let (bulk_id, workers) = mgr
            .start(
                BulkExecBody {
                    selector: "all".to_string(),
                    command: "echo test".to_string(),
                    cwd: None,
                    timeout_ms: Some(10_000),
                    max_parallel: Some(1),
                    runbook_id: None,
                    runbook_name: None,
                },
                AuditActor::new("admin_bearer"),
                TaskActor {
                    channel: "admin".to_string(),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(workers, vec!["w1", "w2", "w3"]);

        // Precondition: w1 must be running before the bulk is cancelled.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while mgr.snapshot(&bulk_id).unwrap()["rows"][0]["status"] != "running" {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("w1 must reach running status");

        // Cancel: w2 and w3 are still queued and must transition to cancelled with no exec_id.
        assert!(mgr.cancel(&bulk_id));
        let snap = mgr.snapshot(&bulk_id).unwrap();
        assert_eq!(snap["cancelled"], true);
        assert_eq!(snap["rows"][1]["status"], "cancelled");
        assert!(snap["rows"][1]["exec_id"].is_null());
        assert_eq!(snap["rows"][2]["status"], "cancelled");
        assert!(snap["rows"][2]["exec_id"].is_null());

        // Release w1 so the bulk finishes. `notify_one` keeps a permit if the mock
        // worker has not started waiting yet.
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while mgr.snapshot(&bulk_id).unwrap()["done"] != true {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("bulk must finish after w1 is released");
        let final_snap = mgr.snapshot(&bulk_id).unwrap();
        assert_eq!(
            final_snap["counts"],
            json!({
                "ok": 1,
                "failed": 0,
                "timeout": 0,
                "cancelled": 2,
                "denied": 0,
                "busy": 0,
                "offline": 0,
            })
        );
        assert_eq!(final_snap["rows"][0]["status"], "ok");
        assert!(final_snap["rows"][1]["exec_id"].is_null());
        assert!(final_snap["rows"][2]["exec_id"].is_null());

        accept_task.abort();
        for t in worker_tasks {
            t.abort();
        }
    }
}
