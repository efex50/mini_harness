use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::fleet::AdminCore;
use crate::fleet::audit::{AuditActor, truncate_detail};
use crate::fleet::proto::{
    ERR_ACP_CAPACITY, ERR_DENIED, ERR_INVALID_PARAMS, ERR_NO_WORKERS, ERR_TIMEOUT, ERR_WORKER_BUSY,
    EXEC_DEFAULT_MAX_BYTES, b64_encode, validate_worker_id,
};
use crate::fleet::server::{
    CancelAuthority, ExecEvent, ExecRequest, ExecResult, PromptRequest, PromptStartAudit, TaskOwner,
};
use crate::fleet::task_history::{
    HeadTailBuffer, TASK_SUMMARY_MAX_CHARS, TaskActor, TaskKind, TaskRecord, WorkerTaskResult,
    extract_agent_text, prompt_params_json, prompt_task_status, push_tail_chars,
};
use crate::fleet::tokens::AdminLevel;

pub const WORKER_RING_MAX_EVENTS: usize = 2000;
pub const WORKER_RING_MAX_BYTES: usize = 4 * 1024 * 1024;
pub const WORKER_BROADCAST_CAPACITY: usize = 1024;
pub const WORKER_HUB_CAP: usize = 256;

const EXEC_COALESCE_MAX_BYTES: usize = 32 * 1024;
const STREAM_TEXT_TRUNCATE_CHARS: usize = 4000;
const PROMPT_MAX_BYTES: usize = 64 * 1024;
const EXEC_CMD_MAX_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct WorkerStreamEvent {
    pub epoch: u64,
    pub seq: u64,
    pub ts_ms: u64,
    pub payload: Value,
}

#[derive(Debug, Deserialize)]
pub struct WorkerPromptBody {
    pub text: String,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub show_thoughts: bool,
}

#[derive(Debug, Deserialize)]
pub struct WorkerExecBody {
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct WorkerCancelBody {
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub exec_id: Option<String>,
}

/// Normalizes an admin worker prompt timeout: `Some(0)` disables timeout (unlimited),
/// `None` defaults to 1800s, and positive values are clamped to `10..=7200`.
pub(crate) fn normalize_prompt_timeout_secs(raw: Option<u64>) -> u64 {
    match raw {
        Some(0) => 0,
        Some(secs) => secs.clamp(10, 7200),
        None => 1800,
    }
}

#[derive(Clone, Copy)]
struct HubLimits {
    ring_max_events: usize,
    ring_max_bytes: usize,
    hub_cap: usize,
}

impl Default for HubLimits {
    fn default() -> Self {
        Self {
            ring_max_events: WORKER_RING_MAX_EVENTS,
            ring_max_bytes: WORKER_RING_MAX_BYTES,
            hub_cap: WORKER_HUB_CAP,
        }
    }
}

struct RingEntry {
    event: WorkerStreamEvent,
    payload_bytes: usize,
}

struct WorkerStreamState {
    epoch: u64,
    next_seq: u64,
    ring: VecDeque<RingEntry>,
    total_bytes: usize,
    tx: broadcast::Sender<WorkerStreamEvent>,
    last_used: u64,
}

impl WorkerStreamState {
    fn new(epoch: u64, last_used: u64) -> Self {
        let (tx, _) = broadcast::channel(WORKER_BROADCAST_CAPACITY);
        Self {
            epoch,
            next_seq: 1,
            ring: VecDeque::new(),
            total_bytes: 0,
            tx,
            last_used,
        }
    }

    fn push(&mut self, payload: Value, limits: HubLimits) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let event = WorkerStreamEvent {
            epoch: self.epoch,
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
                if let Some(old) = self.ring.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(old.payload_bytes);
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
}

struct HubStore {
    hubs: HashMap<String, WorkerStreamState>,
    lru_tick: u64,
    limits: HubLimits,
}

impl HubStore {
    fn new(limits: HubLimits) -> Self {
        Self {
            hubs: HashMap::new(),
            lru_tick: 0,
            limits,
        }
    }

    fn get_or_create_mut(&mut self, worker_id: &str) -> &mut WorkerStreamState {
        self.lru_tick = self.lru_tick.saturating_add(1);
        let tick = self.lru_tick;

        if !self.hubs.contains_key(worker_id) {
            while self.hubs.len() >= self.limits.hub_cap {
                let victim = self
                    .hubs
                    .iter()
                    .filter(|(_, h)| h.tx.receiver_count() == 0)
                    .min_by_key(|(_, h)| h.last_used)
                    .map(|(k, _)| k.clone());
                let Some(victim_id) = victim else {
                    break;
                };
                self.hubs.remove(&victim_id);
            }
            let epoch = now_ms();
            self.hubs
                .insert(worker_id.to_string(), WorkerStreamState::new(epoch, tick));
        }

        let hub = self
            .hubs
            .get_mut(worker_id)
            .expect("hub inserted above if missing");
        hub.last_used = tick;
        hub
    }
}

/// Manages per-worker console streams, prompts, streamed execs, and cancellation.
pub struct AdminWorkerHub {
    core: AdminCore,
    store: Arc<Mutex<HubStore>>,
}

impl AdminWorkerHub {
    /// Creates a new worker console hub backed by `core`.
    pub fn new(core: AdminCore) -> Arc<Self> {
        Self::with_limits(core, HubLimits::default())
    }

    fn with_limits(core: AdminCore, limits: HubLimits) -> Arc<Self> {
        Arc::new(Self {
            core,
            store: Arc::new(Mutex::new(HubStore::new(limits))),
        })
    }

    /// Subscribes to `worker_id`'s stream, returning backlog events after `last` and a live receiver.
    pub fn subscribe(
        &self,
        worker_id: &str,
        last: Option<(u64, u64)>,
    ) -> (
        Vec<WorkerStreamEvent>,
        broadcast::Receiver<WorkerStreamEvent>,
    ) {
        let mut store = self.store.lock().expect("worker hub store lock poisoned");
        let hub = store.get_or_create_mut(worker_id);
        let rx = hub.tx.subscribe();

        let backlog = match last {
            Some((epoch, last_seq)) if epoch == hub.epoch => {
                let oldest_present = hub
                    .ring
                    .front()
                    .map(|r| r.event.seq)
                    .unwrap_or(hub.next_seq);
                let mut out = Vec::new();
                if last_seq.saturating_add(1) < oldest_present {
                    let dropped = oldest_present - last_seq - 1;
                    out.push(WorkerStreamEvent {
                        epoch: hub.epoch,
                        seq: 0,
                        ts_ms: now_ms(),
                        payload: json!({
                            "kind": "gap",
                            "dropped": dropped,
                        }),
                    });
                }
                out.extend(
                    hub.ring
                        .iter()
                        .filter(|r| r.event.seq > last_seq)
                        .map(|r| r.event.clone()),
                );
                out
            }
            _ => hub.ring.iter().map(|r| r.event.clone()).collect(),
        };

        (backlog, rx)
    }

    /// Starts an asynchronous prompt task on `worker_id` and streams its events to subscribers.
    pub async fn start_prompt(
        &self,
        worker_id: &str,
        body: WorkerPromptBody,
        actor: AuditActor,
        actor_name: String,
        rerun_of: Option<String>,
        resume_session: Option<String>,
    ) -> Result<String, (u16, String)> {
        if let Err(err) = validate_worker_id(worker_id) {
            return Err((400, format!("invalid worker id: {err}")));
        }
        let resume_session = match resume_session
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            Some(sid) => {
                if let Err(err) = crate::fleet::proto::validate_session_id(&sid) {
                    return Err((400, format!("invalid session id: {err}")));
                }
                Some(sid)
            }
            None => None,
        };
        if body.text.trim().is_empty() {
            return Err((400, "prompt text must not be empty".to_string()));
        }
        if body.text.len() > PROMPT_MAX_BYTES {
            return Err((
                400,
                format!("prompt text exceeds {} KiB limit", PROMPT_MAX_BYTES / 1024),
            ));
        }

        let backend = trim_non_empty(body.backend);
        let model = trim_non_empty(body.model);
        let reasoning = trim_non_empty(body.reasoning);
        let req = PromptRequest {
            selector: worker_id.to_string(),
            prompt: body.text.clone(),
            backend: backend.clone(),
            model: model.clone(),
            reasoning: reasoning.clone(),
            timeout_secs: normalize_prompt_timeout_secs(body.timeout_secs),
            queue_secs: 10,
            show_thoughts: body.show_thoughts,
            advisor: None,
            resume_session: resume_session.clone(),
        };
        let owner = TaskOwner::Admin(self.core.fleet.next_conn_id());
        let mut start_detail = json!({
            "prompt": truncate_detail(&body.text),
            "backend": req.backend,
            "model": req.model,
            "reasoning": req.reasoning,
        });
        if let Some(ref sid) = resume_session
            && let Some(obj) = start_detail.as_object_mut()
        {
            obj.insert("resume_session".to_string(), json!(sid));
        }
        let start_audit = PromptStartAudit {
            actor: actor.clone(),
            target: Some(worker_id.to_string()),
            detail: start_detail,
        };

        let mut handle = self
            .core
            .fleet
            .start_prompt(&req, owner, None, Some(start_audit))
            .await
            .map_err(|(code, msg)| (map_fleet_error(code), msg))?;

        let task_id = handle.task_id.clone();
        let mut rec = TaskRecord::start(
            &task_id,
            TaskKind::Prompt,
            TaskActor::from_audit("admin", &actor),
            worker_id,
            &body.text,
            prompt_params_json(
                req.backend.as_deref(),
                req.model.as_deref(),
                req.reasoning.as_deref(),
                req.timeout_secs,
                req.show_thoughts,
                resume_session.as_deref(),
            ),
        );
        rec.workers = vec![worker_id.to_string()];
        rec.rerun_of = rerun_of;
        self.core.history.insert(rec);

        emit_to(
            &self.store,
            worker_id,
            json!({
                "kind": "task_start",
                "task_id": task_id,
                "text": truncate_text(&body.text, STREAM_TEXT_TRUNCATE_CHARS),
                "actor": normalize_actor_name(&actor_name),
                "backend": backend,
                "model": model,
                "reasoning": reasoning,
            }),
        );

        let store = Arc::clone(&self.store);
        let core = self.core.clone();
        let worker = worker_id.to_string();
        let tid = task_id.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let mut events_rx = handle.take_events();
            let mut agent_tail = String::new();
            let history = Arc::clone(&core.history);
            let pump = async {
                while let Some(ev) = events_rx.recv().await {
                    if let Some(text) = extract_agent_text(&ev) {
                        history.append_output(&tid, text.as_bytes());
                        push_tail_chars(&mut agent_tail, text, TASK_SUMMARY_MAX_CHARS);
                    }
                    emit_to(
                        &store,
                        &worker,
                        json!({
                            "kind": "prompt",
                            "task_id": tid,
                            "event": normalize_fleet_event(ev),
                        }),
                    );
                }
            };
            let (_, wait_res) = tokio::join!(pump, handle.wait());

            let (hist_status, sr_opt, err_opt, stop_reason, error, duration_ms, dropped_events) =
                match wait_res {
                    Ok(val) => {
                        let sr_val = val.get("stop_reason").cloned().unwrap_or(Value::Null);
                        let err_val = val.get("error").cloned().unwrap_or(Value::Null);
                        let sr_opt = sr_val.as_str().map(ToString::to_string);
                        let err_opt = err_val
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                        let st = prompt_task_status(sr_opt.as_deref(), err_opt.as_deref());
                        (
                            st,
                            sr_opt,
                            err_opt,
                            sr_val,
                            err_val,
                            val.get("duration_ms")
                                .cloned()
                                .unwrap_or_else(|| json!(started.elapsed().as_millis() as u64)),
                            val.get("dropped_events")
                                .cloned()
                                .unwrap_or_else(|| json!(0)),
                        )
                    }
                    Err((code, msg)) => {
                        let (st, sr_opt) = if code == ERR_TIMEOUT {
                            ("timeout", Some("timeout".to_string()))
                        } else {
                            ("error", Some("error".to_string()))
                        };
                        (
                            st,
                            sr_opt,
                            Some(msg.clone()),
                            json!("error"),
                            json!(msg),
                            json!(started.elapsed().as_millis() as u64),
                            json!(0),
                        )
                    }
                };

            core.history.finish(&tid, hist_status, |rec| {
                rec.stop_reason = sr_opt;
                rec.error = err_opt;
                rec.summary = agent_tail;
            });

            emit_to(
                &store,
                &worker,
                json!({
                    "kind": "task_done",
                    "task_id": tid,
                    "stop_reason": stop_reason,
                    "error": error,
                    "duration_ms": duration_ms,
                    "dropped_events": dropped_events,
                }),
            );

            let audit_detail = json!({
                "task_id": tid,
                "worker": worker,
                "stop_reason": stop_reason,
                "duration_ms": duration_ms,
            });
            if let Some(err_msg) = error.as_str().filter(|s| !s.is_empty()) {
                core.audit.error(
                    "worker.prompt.done",
                    actor,
                    Some(worker),
                    audit_detail,
                    err_msg.to_string(),
                );
            } else {
                core.audit
                    .ok("worker.prompt.done", actor, Some(worker), audit_detail);
            }
        });

        Ok(task_id)
    }

    /// Starts a streamed shell command on `worker_id` and pumps its output into the worker stream.
    pub fn start_exec(
        &self,
        worker_id: &str,
        body: WorkerExecBody,
        actor: AuditActor,
        actor_name: String,
        rerun_of: Option<String>,
    ) -> Result<String, (u16, String)> {
        if let Err(err) = validate_worker_id(worker_id) {
            return Err((400, format!("invalid worker id: {err}")));
        }
        let worker = self
            .core
            .fleet
            .worker(worker_id)
            .ok_or_else(|| (404, format!("worker `{worker_id}` not connected")))?;

        if body.command.trim().is_empty() {
            return Err((400, "command must not be empty".to_string()));
        }
        if body.command.len() > EXEC_CMD_MAX_BYTES {
            return Err((
                400,
                format!("command exceeds {} KiB limit", EXEC_CMD_MAX_BYTES / 1024),
            ));
        }

        let cwd = trim_non_empty(body.cwd);
        let timeout_ms = body.timeout_ms.unwrap_or(60_000).clamp(100, 3_600_000);
        let req = ExecRequest {
            command: body.command.clone(),
            cwd: cwd.clone(),
            timeout_ms,
            max_bytes: EXEC_DEFAULT_MAX_BYTES,
        };
        let handle = self.core.fleet.start_exec(&worker, req);
        let exec_id = handle.exec_id.clone();

        let mut rec = TaskRecord::start(
            &exec_id,
            TaskKind::Exec,
            TaskActor::from_audit("admin", &actor),
            worker_id,
            &body.command,
            json!({
                "cwd": cwd,
                "timeout_ms": timeout_ms,
            }),
        );
        rec.workers = vec![worker_id.to_string()];
        rec.rerun_of = rerun_of;
        self.core.history.insert(rec);

        emit_to(
            &self.store,
            worker_id,
            json!({
                "kind": "exec_start",
                "exec_id": exec_id,
                "command": truncate_text(&body.command, STREAM_TEXT_TRUNCATE_CHARS),
                "cwd": cwd,
                "actor": normalize_actor_name(&actor_name),
            }),
        );

        let store = Arc::clone(&self.store);
        let core = self.core.clone();
        let worker_name = worker_id.to_string();
        let eid = exec_id.clone();
        let mut events = handle.events;
        let done = handle.done;

        tokio::spawn(async move {
            let mut pending: Option<ExecEvent> = None;
            let mut out_buf = HeadTailBuffer::new(64 * 1024);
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
                        emit_to(
                            &store,
                            &worker_name,
                            json!({
                                "kind": "gap",
                                "exec_id": eid,
                                "dropped": bytes,
                            }),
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
                        core.history.append_output(&eid, &data);
                        out_buf.push(&data);
                        emit_to(
                            &store,
                            &worker_name,
                            json!({
                                "kind": "exec_out",
                                "exec_id": eid,
                                "stream": stream,
                                "b64": b64_encode(&data),
                            }),
                        );
                    }
                }
            }

            let res = match done.await {
                Ok(r) => r,
                Err(_) => ExecResult {
                    exec_id: eid.clone(),
                    worker: worker_name.clone(),
                    status: "failed".to_string(),
                    exit_code: None,
                    duration_ms: 0,
                    error: Some("exec task aborted".to_string()),
                    dropped_bytes: 0,
                    streamed: false,
                },
            };

            let final_status = match res.status.as_str() {
                "ok" => "ok",
                "cancelled" => "cancelled",
                "timeout" => "timeout",
                _ => "failed",
            };
            let summary = out_buf.to_summary();
            core.history.finish(&eid, final_status, |rec| {
                rec.exit_code = res.exit_code;
                rec.error = res.error.clone();
                rec.summary = summary.clone();
                rec.results = vec![WorkerTaskResult {
                    worker: worker_name.clone(),
                    status: res.status.clone(),
                    exit_code: res.exit_code,
                    duration_ms: res.duration_ms,
                    summary,
                }];
            });

            emit_to(
                &store,
                &worker_name,
                json!({
                    "kind": "exec_exit",
                    "exec_id": eid,
                    "status": res.status,
                    "exit_code": res.exit_code,
                    "duration_ms": res.duration_ms,
                    "dropped_bytes": res.dropped_bytes,
                    "streamed": res.streamed,
                    "error": res.error,
                }),
            );

            let audit_detail = json!({
                "exec_id": eid,
                "worker": worker_name,
                "status": res.status,
                "exit_code": res.exit_code,
                "duration_ms": res.duration_ms,
                "dropped_bytes": res.dropped_bytes,
            });
            if res.status == "ok" {
                core.audit
                    .ok("worker.exec.done", actor, Some(worker_name), audit_detail);
            } else {
                let err_msg = res
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("exec {}", res.status));
                core.audit.error(
                    "worker.exec.done",
                    actor,
                    Some(worker_name),
                    audit_detail,
                    err_msg,
                );
            }
        });

        Ok(exec_id)
    }

    /// Cancels a running prompt task or streamed exec on `worker_id`.
    pub fn cancel(
        &self,
        worker_id: &str,
        body: WorkerCancelBody,
        level: AdminLevel,
    ) -> Result<bool, (u16, String)> {
        if let Err(err) = validate_worker_id(worker_id) {
            return Err((400, format!("invalid worker id: {err}")));
        }
        let task_id = trim_non_empty(body.task_id);
        let exec_id = trim_non_empty(body.exec_id);
        match (task_id, exec_id) {
            (Some(tid), None) => {
                let auth = if level >= AdminLevel::Admin {
                    CancelAuthority::AdminFull
                } else {
                    CancelAuthority::AdminOperator
                };
                self.core
                    .fleet
                    .cancel_task(&tid, auth, None, Some(worker_id), None)
                    .map_err(|(code, msg)| {
                        let status = if code == ERR_DENIED { 403 } else { 502 };
                        (status, msg)
                    })
            }
            (None, Some(eid)) => Ok(self.core.fleet.cancel_exec(&eid, worker_id)),
            _ => Err((
                400,
                "provide exactly one of `task_id` or `exec_id`".to_string(),
            )),
        }
    }
}

fn emit_to(store: &Arc<Mutex<HubStore>>, worker_id: &str, payload: Value) {
    let mut guard = store.lock().expect("worker hub store lock poisoned");
    let limits = guard.limits;
    let hub = guard.get_or_create_mut(worker_id);
    hub.push(payload, limits);
}

/// Renames a fleet `HarnessEvent` JSON object's `"type"` key to `"kind"`, keeping all other fields.
pub fn normalize_fleet_event(mut ev: Value) -> Value {
    if let Some(obj) = ev.as_object_mut()
        && let Some(ty) = obj.remove("type")
    {
        obj.insert("kind".to_string(), ty);
    }
    ev
}

pub(crate) fn map_fleet_error(code: i64) -> u16 {
    match code {
        ERR_NO_WORKERS => 404,
        ERR_DENIED => 403,
        ERR_WORKER_BUSY | ERR_ACP_CAPACITY => 409,
        ERR_INVALID_PARAMS => 400,
        ERR_TIMEOUT => 504,
        _ => 502,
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
    use crate::fleet::proto::FleetServerConfig;
    use crate::fleet::server::FleetState;

    fn test_hub(limits: HubLimits) -> Arc<AdminWorkerHub> {
        let fleet = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        AdminWorkerHub::with_limits(fleet.admin_core(), limits)
    }

    #[test]
    fn ring_seq_monotonic_and_eviction_by_count() {
        let hub = test_hub(HubLimits::default());
        for i in 1..=2050 {
            emit_to(&hub.store, "w1", json!({ "kind": "status", "i": i }));
        }
        let (backlog, _rx) = hub.subscribe("w1", None);
        assert_eq!(backlog.len(), WORKER_RING_MAX_EVENTS);
        assert_eq!(backlog.first().unwrap().seq, 51);
        assert_eq!(backlog.last().unwrap().seq, 2050);
        for pair in backlog.windows(2) {
            assert_eq!(pair[1].seq, pair[0].seq + 1);
        }
    }

    #[test]
    fn ring_eviction_by_bytes() {
        let hub = test_hub(HubLimits {
            ring_max_events: 2000,
            ring_max_bytes: 512,
            hub_cap: 16,
        });
        let big = "a".repeat(160);
        for i in 1..=5 {
            emit_to(
                &hub.store,
                "w1",
                json!({ "kind": "status", "i": i, "d": big }),
            );
        }
        let (backlog, _rx) = hub.subscribe("w1", None);
        assert!(backlog.len() < 5);
        assert_eq!(backlog.last().unwrap().payload["i"], 5);
        let total: usize = backlog
            .iter()
            .map(|e| serde_json::to_vec(&e.payload).unwrap().len())
            .sum();
        assert!(total <= 512, "total bytes {total} exceeded 512");
    }

    #[test]
    fn subscribe_backlog_gap_and_epoch_mismatch() {
        let hub = test_hub(HubLimits {
            ring_max_events: 3,
            ring_max_bytes: 1024 * 1024,
            hub_cap: 16,
        });
        for i in 1..=5 {
            emit_to(&hub.store, "w1", json!({ "kind": "status", "i": i }));
        }
        let (all, _rx) = hub.subscribe("w1", None);
        let epoch = all[0].epoch;
        assert_eq!(all.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![3, 4, 5]);

        // Exact continuation at seq 2 (oldest in ring is 3) -> no gap.
        let (exact, _rx) = hub.subscribe("w1", Some((epoch, 2)));
        assert_eq!(
            exact.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![3, 4, 5]
        );

        // Partial tail from seq 4 -> only seq 5.
        let (tail, _rx) = hub.subscribe("w1", Some((epoch, 4)));
        assert_eq!(tail.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![5]);

        // Up to date at seq 5 -> empty backlog.
        let (empty, _rx) = hub.subscribe("w1", Some((epoch, 5)));
        assert!(empty.is_empty());

        // Older than oldest (last.seq = 1, oldest = 3 -> missing seq 2 => dropped = 1).
        let (with_gap, _rx) = hub.subscribe("w1", Some((epoch, 1)));
        assert_eq!(with_gap.len(), 4);
        assert_eq!(with_gap[0].seq, 0);
        assert_eq!(with_gap[0].payload, json!({ "kind": "gap", "dropped": 1 }));
        assert_eq!(
            with_gap[1..].iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![3, 4, 5]
        );

        // Epoch mismatch returns whole ring without synthetic gap.
        let (mismatch, _rx) = hub.subscribe("w1", Some((epoch.wrapping_sub(1), 1)));
        assert_eq!(
            mismatch.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![3, 4, 5]
        );
    }

    #[test]
    fn hub_cap_evicts_lru_without_receivers() {
        let hub = test_hub(HubLimits {
            ring_max_events: 10,
            ring_max_bytes: 1024,
            hub_cap: 2,
        });
        let (_b1, rx1) = hub.subscribe("w1", None);
        // Keep rx1 alive so w1 has a receiver; w2 has no receiver.
        emit_to(&hub.store, "w2", json!({ "kind": "status" }));
        // Adding w3 should evict w2 (no receivers), keeping w1 (has receiver).
        emit_to(&hub.store, "w3", json!({ "kind": "status" }));
        let store = hub.store.lock().unwrap();
        assert!(store.hubs.contains_key("w1"));
        assert!(!store.hubs.contains_key("w2"));
        assert!(store.hubs.contains_key("w3"));
        drop(rx1);
    }

    #[test]
    fn normalize_fleet_event_renames_type_to_kind() {
        let samples = [
            json!({"type": "agent", "text": "hello"}),
            json!({"type": "thought", "text": "hmm"}),
            json!({"type": "tool_call", "id": "1", "title": "read", "status": "in_progress"}),
            json!({"type": "tool_update", "id": "1", "title": "read", "status": "completed", "output": "ok"}),
            json!({"type": "tool", "name": "read", "summary": "s", "is_error": false}),
            json!({"type": "status", "text": "ready"}),
            json!({"type": "error", "text": "boom"}),
            json!({"type": "blocked", "title": "Bash"}),
        ];
        for sample in samples {
            let expected_kind = sample["type"].clone();
            let norm = normalize_fleet_event(sample);
            assert!(norm.get("type").is_none());
            assert_eq!(norm["kind"], expected_kind);
        }
        assert_eq!(
            normalize_fleet_event(json!({"type": "tool", "name": "ls", "is_error": false})),
            json!({"kind": "tool", "name": "ls", "is_error": false})
        );
    }

    #[test]
    fn normalize_prompt_timeout_secs_preserves_zero_and_clamps_positive() {
        assert_eq!(normalize_prompt_timeout_secs(Some(0)), 0);
        assert_eq!(normalize_prompt_timeout_secs(None), 1800);
        assert_eq!(normalize_prompt_timeout_secs(Some(1)), 10);
        assert_eq!(normalize_prompt_timeout_secs(Some(600)), 600);
        assert_eq!(normalize_prompt_timeout_secs(Some(99_999)), 7200);
    }
}
