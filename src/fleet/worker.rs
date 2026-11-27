use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, Notify, RwLock, Semaphore, mpsc, watch};

use crate::acp::AcpSession;
use crate::acp::callbacks::{CallbackHandler, HarnessEvent};
use crate::acp::types::SessionModels;
use crate::config::{BackendPreset, HarnessConfig, PermissionMode, parse_backend_name};
use crate::fleet::health::{self, WorkerHealth};
use crate::fleet::proto::{
    CancelTaskParams, ControlAction, ControlParams, ERR_DENIED, ERR_INVALID_PARAMS,
    ERR_METHOD_NOT_FOUND, ERR_WORKER_BUSY, EXEC_CHUNK_BYTES, EXEC_DEFAULT_MAX_BYTES,
    EXEC_HARD_MAX_BYTES, ExecCancelParams, ExecStreamParams, FLEET_PROTO_VERSION, FleetTicket,
    RunTaskParams, ToolCallParams, WORKER_RESTART_EXIT_CODE, Welcome, WorkerCaps, WorkerHello,
    b64_encode, backoff_delay, event_to_json, random_hex, read_line_capped, validate_worker_id,
};
use crate::rpc::{IncomingRequest, RpcClient};
use crate::tools::shell::{ShellArgs, ShellChunk, run_shell_streaming};
use crate::tools::{HARNESS_TOOL_NAMES, RemoteSubagentTarget, WorkspaceGuard};

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub server: String,
    pub token: Option<String>,
    pub tls: Option<crate::tls::TlsClientOptions>,
    pub id: String,
    pub tags: Vec<String>,
    pub cwd: PathBuf,
    pub permission: PermissionMode,
    pub allow_outside_workspace: bool,
    pub allow_tools: Option<Vec<String>>,
    pub allow_prompt: bool,
    pub max_tasks: usize,
    pub max_inflight: usize,
    pub max_task_secs: u64,
    pub persist_history: bool,
    /// Accept `worker/control` (drain/undrain/shutdown/restart) from the fleet server.
    pub allow_remote_control: bool,
}

fn read_hostname_raw() -> String {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(raw) = std::fs::read_to_string(path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    if let Ok(raw) = std::env::var("HOSTNAME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    format!("worker-{}", std::process::id())
}

/// Returns a sanitized default fleet worker ID derived from the host's hostname.
pub fn default_worker_id() -> String {
    let raw = read_hostname_raw();
    let sanitized: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let trimmed = sanitized.trim_matches('-').to_string();
    if trimmed.is_empty() || validate_worker_id(&trimmed).is_err() {
        format!("worker-{}", std::process::id())
    } else {
        trimmed
    }
}

fn advertised_tools(cfg: &WorkerConfig) -> Vec<String> {
    match cfg.allow_tools {
        Some(ref allowed) => HARNESS_TOOL_NAMES
            .iter()
            .filter(|name| allowed.iter().any(|a| a == *name))
            .map(|name| (*name).to_string())
            .collect(),
        None => HARNESS_TOOL_NAMES
            .iter()
            .map(|name| (*name).to_string())
            .collect(),
    }
}

struct WorkerRuntime {
    cfg: WorkerConfig,
    guard: WorkspaceGuard,
    direct_handler: Arc<CallbackHandler>,
    rpc: RpcClient,
    started_at: Instant,
    last_ping: Arc<Mutex<Instant>>,
    health_cache: Mutex<Option<(Instant, WorkerHealth)>>,
    draining: Arc<AtomicBool>,
    inflight_sem: Arc<Semaphore>,
    active_tasks: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    /// Running `fleet/exec_stream` commands by exec id (cancel senders).
    active_execs: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    tasks_finished: Arc<Notify>,
    /// `Some(code)` once a remote `shutdown`/`restart` asks the daemon to exit with `code`.
    exit_tx: watch::Sender<Option<i32>>,
}

impl WorkerRuntime {
    fn new(cfg: WorkerConfig, guard: WorkspaceGuard, rpc: RpcClient) -> Arc<Self> {
        let (noop_tx, mut noop_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move { while noop_rx.recv().await.is_some() {} });

        let direct_handler = Arc::new(
            CallbackHandler::new(
                guard.clone(),
                Arc::new(RwLock::new(cfg.permission)),
                Arc::new(RwLock::new(SessionModels::default())),
                false,
                noop_tx,
                false,
                Arc::new(Mutex::new(String::new())),
                None,
                0,
            )
            .with_remote_target(Some(RemoteSubagentTarget {
                server_addr: cfg.server.clone(),
                token: cfg.token.clone(),
                fleet: None,
                tls: cfg.tls.clone(),
                advisor: None,
            })),
        );

        let max_inflight = cfg.max_inflight;
        Arc::new(Self {
            cfg,
            guard,
            direct_handler,
            rpc,
            started_at: Instant::now(),
            last_ping: Arc::new(Mutex::new(Instant::now())),
            health_cache: Mutex::new(None),
            draining: Arc::new(AtomicBool::new(false)),
            inflight_sem: Arc::new(Semaphore::new(max_inflight)),
            active_tasks: Arc::new(Mutex::new(HashMap::new())),
            active_execs: Arc::new(Mutex::new(HashMap::new())),
            tasks_finished: Arc::new(Notify::new()),
            exit_tx: watch::channel(None).0,
        })
    }

    async fn collect_health(&self) -> WorkerHealth {
        const HEALTH_CACHE_TTL: Duration = Duration::from_secs(10);
        let mut h = {
            let mut cache = self.health_cache.lock().await;
            if let Some((at, cached)) = cache.as_ref()
                && at.elapsed() < HEALTH_CACHE_TTL
            {
                cached.clone()
            } else {
                let collected = health::collect(self.guard.root());
                *cache = Some((Instant::now(), collected.clone()));
                collected
            }
        };
        h.worker_uptime_secs = Some(self.started_at.elapsed().as_secs());
        h.acp_tasks = u32::try_from(self.active_tasks.lock().await.len()).ok();
        h.execs = u32::try_from(self.active_execs.lock().await.len()).ok();
        h
    }

    async fn handle_request(self: Arc<Self>, req: IncomingRequest) {
        match req.method.as_str() {
            "ping" => {
                *self.last_ping.lock().await = Instant::now();
                let ts = req.params.get("ts").cloned().unwrap_or(Value::Null);
                let draining = self.draining.load(Ordering::SeqCst);
                let health = self.collect_health().await;
                let _ = req
                    .responder
                    .ok(json!({ "pong": ts, "draining": draining, "health": health }))
                    .await;
            }
            "worker/control" => {
                self.handle_control(req).await;
            }
            "harness/tool_call" => {
                self.handle_tool_call(req).await;
            }
            "fleet/run_task" => {
                self.handle_run_task(req).await;
            }
            "fleet/cancel" => {
                self.handle_cancel_task(req).await;
            }
            "fleet/exec_stream" => {
                self.handle_exec_stream(req).await;
            }
            "fleet/exec_cancel" => {
                self.handle_exec_cancel(req).await;
            }
            other => {
                let _ = req
                    .responder
                    .err(ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))
                    .await;
            }
        }
    }

    /// Remote lifecycle control (`worker/control`). Opt-in via `--allow-remote-control`.
    ///
    /// `restart` exits with [`WORKER_RESTART_EXIT_CODE`]; a supervisor (systemd
    /// `Restart=on-failure` / `Restart=always`) is expected to start the worker again.
    async fn handle_control(&self, req: IncomingRequest) {
        if !self.cfg.allow_remote_control {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "remote control is disabled on this worker (start it with --allow-remote-control)",
                )
                .await;
            return;
        }
        let params: ControlParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let exit_code = match params.action {
            ControlAction::Drain => {
                self.draining.store(true, Ordering::SeqCst);
                None
            }
            ControlAction::Undrain => {
                self.draining.store(false, Ordering::SeqCst);
                None
            }
            ControlAction::Shutdown => Some(0),
            ControlAction::Restart => Some(WORKER_RESTART_EXIT_CODE),
        };
        if exit_code.is_some() {
            // Stop accepting new work immediately; the connection loop does the graceful drain.
            self.draining.store(true, Ordering::SeqCst);
        }
        let _ = req
            .responder
            .ok(json!({
                "ok": true,
                "action": params.action.as_str(),
                "draining": self.draining.load(Ordering::SeqCst),
            }))
            .await;
        if let Some(code) = exit_code {
            let _ = self.exit_tx.send(Some(code));
        }
    }

    async fn handle_tool_call(&self, req: IncomingRequest) {
        if self.draining.load(Ordering::SeqCst) {
            let _ = req
                .responder
                .err(ERR_WORKER_BUSY, "worker is draining")
                .await;
            return;
        }
        let Ok(_permit) = self.inflight_sem.clone().try_acquire_owned() else {
            let _ = req
                .responder
                .err(ERR_WORKER_BUSY, "worker inflight capacity reached")
                .await;
            return;
        };

        let params: ToolCallParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };

        if let Some(ref allowed) = self.cfg.allow_tools
            && !allowed.iter().any(|a| a == &params.name)
        {
            let _ = req
                .responder
                .ok(json!({
                    "output": format!("tool '{}' is disabled on this worker", params.name),
                    "isError": true
                }))
                .await;
            return;
        }

        let forwarded = json!({
            "name": params.name,
            "arguments": params.arguments,
        });
        match self
            .direct_handler
            .handle_harness_tool_call(&forwarded)
            .await
        {
            Ok(val) => {
                let _ = req.responder.ok(val).await;
            }
            Err((code, msg)) => {
                let _ = req.responder.err(code, msg).await;
            }
        }
    }

    /// `fleet/exec_stream`: same gates as `harness/tool_call {name: "shell"}` (draining, inflight
    /// capacity, tool allowlist, non-interactive permission policy, workspace guard + sandbox),
    /// but output is streamed as `fleet/exec_out` notifications while the command runs.
    async fn handle_exec_stream(&self, req: IncomingRequest) {
        if self.draining.load(Ordering::SeqCst) {
            let _ = req
                .responder
                .err(ERR_WORKER_BUSY, "worker is draining")
                .await;
            return;
        }
        let Ok(_permit) = self.inflight_sem.clone().try_acquire_owned() else {
            let _ = req
                .responder
                .err(ERR_WORKER_BUSY, "worker inflight capacity reached")
                .await;
            return;
        };
        let params: ExecStreamParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        if params.exec_id.trim().is_empty() || params.exec_id.len() > 128 {
            let _ = req
                .responder
                .err(ERR_INVALID_PARAMS, "exec_id must be 1..=128 bytes")
                .await;
            return;
        }
        if let Some(ref allowed) = self.cfg.allow_tools
            && !allowed.iter().any(|a| a == "shell")
        {
            let _ = req
                .responder
                .err(ERR_DENIED, "tool 'shell' is disabled on this worker")
                .await;
            return;
        }
        // The worker's direct handler is non-interactive: only `auto-all` may run shell.
        if self.cfg.permission != PermissionMode::AutoAll {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "permission denied for shell in non-interactive mode",
                )
                .await;
            return;
        }

        let (cancel_tx, cancel_rx) = watch::channel(false);
        {
            let mut execs = self.active_execs.lock().await;
            if execs.contains_key(&params.exec_id) {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("duplicate exec_id `{}`", params.exec_id),
                    )
                    .await;
                return;
            }
            execs.insert(params.exec_id.clone(), cancel_tx);
        }

        let (chunk_tx, mut chunk_rx) = mpsc::channel::<ShellChunk>(64);
        let fwd_rpc = self.rpc.clone();
        let fwd_id = params.exec_id.clone();
        let forwarder = tokio::spawn(async move {
            while let Some(chunk) = chunk_rx.recv().await {
                let payload = match chunk {
                    ShellChunk::Data(stream, data) => json!({
                        "exec_id": fwd_id,
                        "stream": stream.as_str(),
                        "b64": b64_encode(&data),
                    }),
                    ShellChunk::Gap(n) => json!({ "exec_id": fwd_id, "gap": n }),
                };
                if fwd_rpc.notify("fleet/exec_out", payload).await.is_err() {
                    break;
                }
            }
        });

        let max_bytes = params
            .max_bytes
            .unwrap_or(EXEC_DEFAULT_MAX_BYTES)
            .min(EXEC_HARD_MAX_BYTES);
        let timeout_ms = params.timeout_ms.unwrap_or(30_000);
        let res = run_shell_streaming(
            &self.guard,
            ShellArgs {
                command: params.command,
                cwd: params.cwd,
                timeout_ms: Some(timeout_ms),
                max_output: None,
                sandbox: None,
            },
            chunk_tx,
            cancel_rx,
            EXEC_CHUNK_BYTES,
            max_bytes,
        )
        .await;
        // All output notifications are written before the reply.
        let _ = tokio::time::timeout(Duration::from_secs(10), forwarder).await;
        self.active_execs.lock().await.remove(&params.exec_id);

        match res {
            Ok(exit) => {
                let status = if exit.cancelled {
                    "cancelled"
                } else if exit.timed_out {
                    "timeout"
                } else if exit.exit_code == Some(0) {
                    "ok"
                } else {
                    "failed"
                };
                let _ = req
                    .responder
                    .ok(json!({
                        "exec_id": params.exec_id,
                        "status": status,
                        "exitCode": exit.exit_code,
                        "summary": exit.summary,
                        "duration_ms": exit.duration_ms,
                        "sandbox": exit.sandbox,
                        "total_bytes": exit.total_bytes,
                        "dropped_bytes": exit.dropped_bytes,
                    }))
                    .await;
            }
            Err(err) => {
                let _ = req.responder.err(-32000, format!("{err:#}")).await;
            }
        }
    }

    async fn handle_exec_cancel(&self, req: IncomingRequest) {
        let params: ExecCancelParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let found = match self.active_execs.lock().await.get(&params.exec_id) {
            Some(tx) => {
                let _ = tx.send(true);
                true
            }
            None => false,
        };
        let _ = req.responder.ok(json!({ "cancelled": found })).await;
    }

    async fn handle_run_task(self: &Arc<Self>, req: IncomingRequest) {
        if self.draining.load(Ordering::SeqCst) || !self.cfg.allow_prompt {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "prompt execution is disabled or worker is draining",
                )
                .await;
            return;
        }

        let params: RunTaskParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        if params.task_id.trim().is_empty() || params.ticket.trim().is_empty() {
            let _ = req
                .responder
                .err(ERR_INVALID_PARAMS, "task_id and ticket must be non-empty")
                .await;
            return;
        }

        let (cancel_tx, cancel_rx) = watch::channel(false);
        {
            let mut tasks = self.active_tasks.lock().await;
            if tasks.len() >= self.cfg.max_tasks {
                let _ = req
                    .responder
                    .err(ERR_WORKER_BUSY, "worker max_tasks capacity reached")
                    .await;
                return;
            }
            if tasks.contains_key(&params.task_id) {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("duplicate task_id `{}`", params.task_id),
                    )
                    .await;
                return;
            }
            tasks.insert(params.task_id.clone(), cancel_tx);
        }

        if req.responder.ok(json!({ "accepted": true })).await.is_err() {
            self.active_tasks.lock().await.remove(&params.task_id);
            self.tasks_finished.notify_waiters();
            return;
        }

        let rt = Arc::clone(self);
        tokio::spawn(async move {
            run_fleet_task(rt, params, cancel_rx).await;
        });
    }

    async fn handle_cancel_task(&self, req: IncomingRequest) {
        let params: CancelTaskParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        if let Some(cancel_tx) = self.active_tasks.lock().await.get(&params.task_id).cloned() {
            let _ = cancel_tx.send(true);
        }
        let _ = req.responder.ok(json!({})).await;
    }

    async fn cancel_all_and_drain(&self, grace: Duration) {
        self.draining.store(true, Ordering::SeqCst);
        let mut senders: Vec<watch::Sender<bool>> = {
            let guard = self.active_tasks.lock().await;
            guard.values().cloned().collect()
        };
        senders.extend(self.active_execs.lock().await.values().cloned());
        for tx in senders {
            let _ = tx.send(true);
        }

        let deadline = tokio::time::Instant::now() + grace;
        loop {
            if self.active_tasks.lock().await.is_empty() {
                break;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let _ = tokio::time::timeout(deadline - now, self.tasks_finished.notified()).await;
        }
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn run_fleet_task(
    rt: Arc<WorkerRuntime>,
    params: RunTaskParams,
    cancel_rx: watch::Receiver<bool>,
) {
    let started = Instant::now();
    let task_id = params.task_id.clone();
    let (stop_reason, error) = execute_fleet_task(&rt, params, cancel_rx).await;
    let duration_ms = started.elapsed().as_millis() as u64;

    let _ = rt
        .rpc
        .notify(
            "fleet/task_done",
            json!({
                "task_id": task_id,
                "stop_reason": stop_reason,
                "error": error,
                "duration_ms": duration_ms,
            }),
        )
        .await;

    rt.active_tasks.lock().await.remove(&task_id);
    rt.tasks_finished.notify_waiters();
}

async fn execute_fleet_task(
    rt: &WorkerRuntime,
    params: RunTaskParams,
    mut cancel_rx: watch::Receiver<bool>,
) -> (Option<String>, Option<String>) {
    if *cancel_rx.borrow() {
        return (
            Some("cancelled".to_string()),
            Some("task cancelled".to_string()),
        );
    }

    let backend = match params
        .backend
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => match parse_backend_name(name) {
            Ok(b) => b,
            Err(err) => return (None, Some(format!("{err:#}"))),
        },
        None => BackendPreset::Agy,
    };

    let hcfg = HarnessConfig {
        backend,
        custom_cmd: None,
        cwd: rt.guard.root().to_path_buf(),
        permission: rt.cfg.permission,
        allow_agent_tools: false,
        allow_outside_workspace: rt.cfg.allow_outside_workspace,
        show_thoughts: params.show_thoughts,
        disable_mcp: false,
        model: params.model.clone(),
        reasoning: params.reasoning.clone(),
        resume_session: None,
        persist_history: rt.cfg.persist_history,
    };

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let pump_rpc = rt.rpc.clone();
    let pump_task_id = params.task_id.clone();
    let show_thoughts = params.show_thoughts;
    let pump_task = tokio::spawn(async move {
        let mut seq: u64 = 0;
        while let Some(ev) = ev_rx.recv().await {
            if matches!(ev, HarnessEvent::ThoughtChunk(_)) && !show_thoughts {
                continue;
            }
            if let Some(ev_json) = event_to_json(&ev) {
                seq += 1;
                let _ = pump_rpc
                    .notify(
                        "fleet/event",
                        json!({
                            "task_id": pump_task_id,
                            "seq": seq,
                            "event": ev_json,
                        }),
                    )
                    .await;
            }
        }
    });

    let advisor = params.advisor.clone().filter(|a| a.enabled);
    let target = RemoteSubagentTarget {
        server_addr: rt.cfg.server.clone(),
        token: None,
        fleet: Some(FleetTicket {
            task_id: params.task_id.clone(),
            ticket: params.ticket.clone(),
        }),
        tls: rt.cfg.tls.clone(),
        advisor: advisor.clone(),
    };

    let connect_fut = AcpSession::connect_remote_target(
        &target,
        Some(backend),
        &hcfg,
        rt.guard.clone(),
        ev_tx,
        false,
        0,
    );
    tokio::pin!(connect_fut);
    let mut session = tokio::select! {
        res = &mut connect_fut => match res {
            Ok(s) => s,
            Err(err) => {
                let _ = tokio::time::timeout(Duration::from_millis(200), pump_task).await;
                return (None, Some(format!("{err:#}")));
            }
        },
        _ = wait_cancelled(&mut cancel_rx) => {
            let _ = tokio::time::timeout(Duration::from_millis(200), pump_task).await;
            return (Some("cancelled".to_string()), Some("task cancelled".to_string()));
        }
    };

    let effective_prompt = if let Some(ref pol) = advisor {
        format!(
            "[Advisor enabled] You may consult a senior advisor model (up to {} calls, read-only) via `subagent(action=\"advise\", prompt=\"...\")` ONLY when genuinely stuck on a hard decision or blocker. Otherwise solve directly.\n\n{}",
            pol.effective_max_calls(),
            params.prompt
        )
    } else {
        params.prompt.clone()
    };

    let timeout_secs = params
        .timeout_secs
        .unwrap_or(rt.cfg.max_task_secs)
        .min(rt.cfg.max_task_secs);
    let timeout_dur = Duration::from_secs(timeout_secs);
    let result = {
        let prompt_fut = session.prompt(&effective_prompt);
        tokio::pin!(prompt_fut);
        let sleep_fut = tokio::time::sleep(timeout_dur);
        tokio::pin!(sleep_fut);

        tokio::select! {
            res = &mut prompt_fut => match res {
                Ok(sr) => (Some(sr), None),
                Err(err) => (None, Some(format!("{err:#}"))),
            },
            _ = &mut sleep_fut => {
                let _ = session.cancel().await;
                let _ = tokio::time::timeout(Duration::from_secs(5), &mut prompt_fut).await;
                (
                    Some("timeout".to_string()),
                    Some(format!("task timed out after {timeout_secs}s")),
                )
            }
            _ = wait_cancelled(&mut cancel_rx) => {
                let _ = session.cancel().await;
                let _ = tokio::time::timeout(Duration::from_secs(5), &mut prompt_fut).await;
                (Some("cancelled".to_string()), Some("task cancelled".to_string()))
            }
        }
    };

    tokio::time::sleep(Duration::from_millis(25)).await;
    session.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_millis(250), pump_task).await;
    result
}

enum ConnectionExit {
    Fatal(i32),
    Shutdown,
    Disconnected {
        reason: String,
        healthy_uptime: bool,
    },
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn wait_shutdown_flag(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Runs the persistent fleet worker daemon with automatic reconnect, heartbeat watchdog,
/// strict workspace/permission enforcement, and graceful signal shutdown.
pub async fn run_worker(cfg: WorkerConfig) -> anyhow::Result<i32> {
    validate_worker_id(&cfg.id)?;
    let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace)?;
    let nonce = random_hex(16);

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let signal_task = tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = shutdown_tx.send(true);
        wait_for_shutdown_signal().await;
        std::process::exit(130);
    });

    let mut attempt: u32 = 0;
    let exit_code = loop {
        if *shutdown_rx.borrow() {
            break 0;
        }

        match run_worker_connection(&cfg, &guard, &nonce, &mut shutdown_rx).await {
            Ok(ConnectionExit::Fatal(code)) => break code,
            Ok(ConnectionExit::Shutdown) => break 0,
            Ok(ConnectionExit::Disconnected {
                reason,
                healthy_uptime,
            }) => {
                eprintln!("[worker] disconnected: {reason}");
                if healthy_uptime {
                    attempt = 0;
                }
            }
            Err(err) => {
                eprintln!("[worker] connection error: {err:#}");
            }
        }

        let delay = backoff_delay(attempt).min(Duration::from_secs(60));
        attempt = attempt.saturating_add(1);
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = wait_shutdown_flag(&mut shutdown_rx) => break 0,
        }
    };

    signal_task.abort();
    Ok(exit_code)
}

async fn run_worker_connection(
    cfg: &WorkerConfig,
    guard: &WorkspaceGuard,
    nonce: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> anyhow::Result<ConnectionExit> {
    let transport = tokio::select! {
        res = crate::tls::connect_stream(&cfg.server, cfg.tls.as_ref()) => {
            res.with_context(|| format!("failed to connect to fleet server `{}`", cfg.server))?
        }
        _ = wait_shutdown_flag(shutdown_rx) => return Ok(ConnectionExit::Shutdown),
    };
    let (reader, mut writer) = tokio::io::split(transport);

    let hello = WorkerHello {
        msg_type: "worker_hello".to_string(),
        proto: FLEET_PROTO_VERSION,
        token: cfg.token.clone(),
        id: cfg.id.clone(),
        nonce: nonce.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        hostname: read_hostname_raw(),
        cwd: guard.root().to_string_lossy().into_owned(),
        tags: cfg.tags.clone(),
        permission: cfg.permission.to_string(),
        allow_outside_workspace: cfg.allow_outside_workspace,
        caps: WorkerCaps {
            tools: advertised_tools(cfg),
            prompt: cfg.allow_prompt,
            max_tasks: cfg.max_tasks,
            max_inflight: cfg.max_inflight,
            control: cfg.allow_remote_control,
            exec_stream: true,
        },
    };
    let mut hello_line = serde_json::to_string(&hello)?;
    hello_line.push('\n');
    writer.write_all(hello_line.as_bytes()).await?;
    writer.flush().await?;

    let mut buf_reader = BufReader::new(reader);
    let welcome_line = tokio::time::timeout(
        Duration::from_secs(10),
        read_line_capped(&mut buf_reader, 64 * 1024),
    )
    .await
    .map_err(|_| anyhow!("timed out waiting for fleet welcome handshake"))??
    .ok_or_else(|| anyhow!("fleet server closed connection during handshake"))?;

    let welcome: Welcome = serde_json::from_str(welcome_line.trim())
        .context("invalid welcome handshake JSON from fleet server")?;
    if welcome.msg_type != "welcome" {
        return Ok(ConnectionExit::Disconnected {
            reason: format!("unexpected handshake message type `{}`", welcome.msg_type),
            healthy_uptime: false,
        });
    }
    if !welcome.ok {
        return match welcome.error.as_deref() {
            Some("unauthorized") => {
                eprintln!("[worker] authentication failed (unauthorized)");
                Ok(ConnectionExit::Fatal(2))
            }
            Some("invalid hello") | Some("proto_unsupported") => {
                eprintln!(
                    "[worker] fatal handshake error: {}",
                    welcome.message.as_deref().unwrap_or("invalid hello")
                );
                Ok(ConnectionExit::Fatal(4))
            }
            Some("id_conflict") => Ok(ConnectionExit::Disconnected {
                reason: "worker id conflict; retrying".to_string(),
                healthy_uptime: false,
            }),
            Some("pending_approval") => {
                eprintln!(
                    "[worker] waiting for admin approval (worker id `{}` is pending); retrying",
                    cfg.id
                );
                Ok(ConnectionExit::Disconnected {
                    reason: welcome
                        .message
                        .unwrap_or_else(|| "worker is waiting for admin approval".to_string()),
                    healthy_uptime: false,
                })
            }
            other => Ok(ConnectionExit::Disconnected {
                reason: format!("handshake rejected: {}", other.unwrap_or("unknown error")),
                healthy_uptime: false,
            }),
        };
    }

    let up_since = Instant::now();
    let heartbeat_secs = welcome.heartbeat_secs.unwrap_or(15);
    let watchdog_timeout = Duration::from_secs(heartbeat_secs.saturating_mul(3).max(15));

    let (rpc, mut req_rx, mut notif_rx) =
        RpcClient::spawn_with_limit(buf_reader, writer, 4 * 1024 * 1024);
    let runtime = WorkerRuntime::new(cfg.clone(), guard.clone(), rpc.clone());
    let mut exit_rx = runtime.exit_tx.subscribe();

    let disconnect_reason = loop {
        let elapsed = runtime.last_ping.lock().await.elapsed();
        let remaining = watchdog_timeout.saturating_sub(elapsed);
        if remaining.is_zero() {
            break "heartbeat watchdog expired".to_string();
        }

        tokio::select! {
            maybe_req = req_rx.recv() => {
                let Some(req) = maybe_req else {
                    break "RPC stream closed".to_string();
                };
                let rt = Arc::clone(&runtime);
                tokio::spawn(async move {
                    rt.handle_request(req).await;
                });
            }
            maybe_notif = notif_rx.recv() => {
                if maybe_notif.is_none() {
                    break "RPC notification channel closed".to_string();
                }
            }
            _ = tokio::time::sleep(remaining) => {
                if runtime.last_ping.lock().await.elapsed() >= watchdog_timeout {
                    break "heartbeat watchdog expired".to_string();
                }
            }
            res = exit_rx.changed() => {
                if res.is_ok() && let Some(code) = *exit_rx.borrow() {
                    runtime.cancel_all_and_drain(Duration::from_secs(5)).await;
                    let _ = rpc
                        .notify("worker/goodbye", json!({ "reason": "remote_control" }))
                        .await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    return Ok(if code == 0 {
                        ConnectionExit::Shutdown
                    } else {
                        ConnectionExit::Fatal(code)
                    });
                }
            }
            _ = wait_shutdown_flag(shutdown_rx) => {
                runtime.cancel_all_and_drain(Duration::from_secs(5)).await;
                let _ = rpc
                    .notify("worker/goodbye", json!({ "reason": "signal" }))
                    .await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                return Ok(ConnectionExit::Shutdown);
            }
        }
    };

    runtime.cancel_all_and_drain(Duration::from_secs(1)).await;
    Ok(ConnectionExit::Disconnected {
        reason: disconnect_reason,
        healthy_uptime: up_since.elapsed() >= Duration::from_secs(60),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_worker_config(cwd: PathBuf, permission: PermissionMode) -> WorkerConfig {
        WorkerConfig {
            server: "127.0.0.1:0".to_string(),
            token: None,
            tls: None,
            id: "test-worker".to_string(),
            tags: vec![],
            cwd,
            permission,
            allow_outside_workspace: false,
            allow_tools: None,
            allow_prompt: true,
            max_tasks: 2,
            max_inflight: 4,
            max_task_secs: 60,
            persist_history: false,
            allow_remote_control: false,
        }
    }

    async fn spawn_test_runtime(cfg: WorkerConfig) -> (RpcClient, tokio::task::JoinHandle<()>) {
        let (peer, task, _rt) = spawn_test_runtime_rt(cfg).await;
        (peer, task)
    }

    async fn spawn_test_runtime_rt(
        cfg: WorkerConfig,
    ) -> (RpcClient, tokio::task::JoinHandle<()>, Arc<WorkerRuntime>) {
        let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
        let (worker_stream, peer_stream) = tokio::io::duplex(64 * 1024);
        let (w_read, w_write) = tokio::io::split(worker_stream);
        let (p_read, p_write) = tokio::io::split(peer_stream);

        let (worker_rpc, mut worker_req_rx, _worker_notif_rx) =
            RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
        let (peer_rpc, _peer_req_rx, _peer_notif_rx) =
            RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);

        let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
        let rt_out = Arc::clone(&rt);
        let loop_task = tokio::spawn(async move {
            while let Some(req) = worker_req_rx.recv().await {
                let r = Arc::clone(&rt);
                tokio::spawn(async move {
                    r.handle_request(req).await;
                });
            }
        });
        (peer_rpc, loop_task, rt_out)
    }

    #[tokio::test]
    async fn exec_stream_streams_output_and_enforces_permission_and_allowlist() {
        use crate::fleet::proto::b64_decode;
        let dir = tempfile::tempdir().unwrap();

        let spawn = |cfg: WorkerConfig| {
            let guard = WorkspaceGuard::new(cfg.cwd.clone(), false).unwrap();
            let (worker_stream, peer_stream) = tokio::io::duplex(256 * 1024);
            let (w_read, w_write) = tokio::io::split(worker_stream);
            let (p_read, p_write) = tokio::io::split(peer_stream);
            let (worker_rpc, mut worker_req_rx, _wn) =
                RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
            let (peer_rpc, _pr, peer_notif_rx) =
                RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
            let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
            tokio::spawn(async move {
                while let Some(req) = worker_req_rx.recv().await {
                    let r = Arc::clone(&rt);
                    tokio::spawn(async move { r.handle_request(req).await });
                }
            });
            (peer_rpc, peer_notif_rx, _pr, _wn)
        };

        // auto-read worker refuses exec_stream like it refuses the shell tool.
        let (peer, _n, _a, _b) = spawn(test_worker_config(
            dir.path().to_path_buf(),
            PermissionMode::AutoRead,
        ));
        let err = peer
            .request(
                "fleet/exec_stream",
                json!({ "exec_id": "e1", "command": "echo hi" }),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("permission denied"), "{err:#}");

        // allow_tools without shell refuses too.
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoAll);
        cfg.allow_tools = Some(vec!["read".to_string()]);
        let (peer, _n, _a, _b) = spawn(cfg);
        let err = peer
            .request(
                "fleet/exec_stream",
                json!({ "exec_id": "e1", "command": "echo hi" }),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("disabled"), "{err:#}");

        // auto-all streams chunks before the reply.
        let (peer, mut notifs, _a, _b) = spawn(test_worker_config(
            dir.path().to_path_buf(),
            PermissionMode::AutoAll,
        ));
        let res = peer
            .request(
                "fleet/exec_stream",
                json!({ "exec_id": "e2", "command": "echo out; echo err >&2; exit 4" }),
            )
            .await
            .unwrap();
        assert_eq!(res["status"], "failed");
        assert_eq!(res["exitCode"], 4);
        let mut out = String::new();
        let mut err = String::new();
        while let Ok(n) = notifs.try_recv() {
            assert_eq!(n.method, "fleet/exec_out");
            assert_eq!(n.params["exec_id"], "e2");
            let data = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
            match n.params["stream"].as_str().unwrap() {
                "stdout" => out.push_str(&String::from_utf8_lossy(&data)),
                _ => err.push_str(&String::from_utf8_lossy(&data)),
            }
        }
        assert_eq!(out, "out\n");
        assert_eq!(err, "err\n");

        // exec_cancel stops a long command.
        let p2 = peer.clone();
        let run = tokio::spawn(async move {
            p2.request(
                "fleet/exec_stream",
                json!({ "exec_id": "e3", "command": "sleep 20", "timeout_ms": 30000 }),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let c = peer
            .request("fleet/exec_cancel", json!({ "exec_id": "e3" }))
            .await
            .unwrap();
        assert_eq!(c["cancelled"], true);
        let res = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(res["status"], "cancelled");
    }

    #[tokio::test]
    async fn control_is_denied_without_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        assert!(!cfg.allow_remote_control);
        let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
        for action in ["drain", "shutdown", "restart"] {
            let err = peer
                .request("worker/control", json!({ "action": action }))
                .await
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("remote control is disabled"),
                "{err:#}"
            );
        }
        assert!(!rt.draining.load(Ordering::SeqCst));
        assert!(rt.exit_tx.subscribe().borrow().is_none());
        task.abort();
    }

    #[tokio::test]
    async fn control_drain_undrain_and_exit_codes() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        cfg.allow_remote_control = true;
        let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
        let tool = json!({ "name": "ls", "arguments": {} });

        let pong = peer.request("ping", json!({ "ts": 1 })).await.unwrap();
        assert_eq!(pong["draining"], false);
        assert!(pong["health"]["cpus"].as_u64().is_some());
        assert!(pong["health"]["worker_uptime_secs"].as_u64().is_some());
        assert_eq!(pong["health"]["acp_tasks"], 0);
        assert_eq!(pong["health"]["execs"], 0);

        let r = peer
            .request("worker/control", json!({ "action": "drain" }))
            .await
            .unwrap();
        assert_eq!(r["draining"], true);
        let pong = peer.request("ping", json!({ "ts": 2 })).await.unwrap();
        assert_eq!(pong["draining"], true);
        let err = peer
            .request("harness/tool_call", tool.clone())
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("draining"));

        let r = peer
            .request("worker/control", json!({ "action": "undrain" }))
            .await
            .unwrap();
        assert_eq!(r["draining"], false);
        let ok = peer.request("harness/tool_call", tool).await.unwrap();
        assert_eq!(ok["isError"], false);

        assert!(
            peer.request("worker/control", json!({ "action": "bogus" }))
                .await
                .is_err()
        );
        assert!(rt.exit_tx.subscribe().borrow().is_none());

        let mut exit_rx = rt.exit_tx.subscribe();
        peer.request("worker/control", json!({ "action": "restart" }))
            .await
            .unwrap();
        exit_rx.changed().await.unwrap();
        assert_eq!(*exit_rx.borrow(), Some(WORKER_RESTART_EXIT_CODE));
        assert!(rt.draining.load(Ordering::SeqCst));
        task.abort();
    }

    #[tokio::test]
    async fn auto_read_worker_refuses_shell_and_edit_even_with_permission_override() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        let (peer, task) = spawn_test_runtime(cfg).await;

        let shell_res = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "shell",
                    "arguments": {
                        "command": "echo pwned",
                        "permission": "auto-all"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(shell_res["isError"], true);
        assert!(
            shell_res["output"]
                .as_str()
                .unwrap()
                .contains("permission denied")
        );

        let edit_res = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "edit",
                    "arguments": {
                        "path": "evil.txt",
                        "new_text": "bad",
                        "create_if_missing": true,
                        "permission": "auto-all"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(edit_res["isError"], true);
        assert!(
            edit_res["output"]
                .as_str()
                .unwrap()
                .contains("permission denied")
        );
        assert!(!dir.path().join("evil.txt").exists());

        task.abort();
    }

    #[tokio::test]
    async fn worker_guard_blocks_parent_traversal_read() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        let (peer, task) = spawn_test_runtime(cfg).await;

        let res = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "read",
                    "arguments": {
                        "path": "../etc/passwd"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(res["isError"], true);
        let out = res["output"].as_str().unwrap();
        assert!(out.contains("escapes workspace root"));

        task.abort();
    }

    #[tokio::test]
    async fn allow_tools_filter_rejects_disallowed_tool() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ok.txt"), "hello\n").unwrap();
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        cfg.allow_tools = Some(vec!["read".to_string()]);
        let (peer, task) = spawn_test_runtime(cfg).await;

        let denied = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "ls",
                    "arguments": {}
                }),
            )
            .await
            .unwrap();
        assert_eq!(denied["isError"], true);
        assert_eq!(denied["output"], "tool 'ls' is disabled on this worker");

        let allowed = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "read",
                    "arguments": { "path": "ok.txt" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(allowed["isError"], false);
        assert!(allowed["output"].as_str().unwrap().contains("hello"));

        task.abort();
    }

    #[tokio::test]
    async fn unknown_json_rpc_method_returns_method_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        let (peer, task) = spawn_test_runtime(cfg).await;

        let err = peer
            .request("evil/exec", json!({ "cmd": "id" }))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("RPC error -32601:"), "got: {err}");

        task.abort();
    }

    #[tokio::test]
    async fn injected_cwd_and_allow_outside_are_ignored() {
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(ws.join("ws.txt"), "inside\n").unwrap();
        std::fs::write(outside.join("secret.txt"), "outside\n").unwrap();

        let mut cfg = test_worker_config(ws, PermissionMode::AutoRead);
        cfg.allow_prompt = false;
        let (peer, task) = spawn_test_runtime(cfg).await;

        // Injected cwd/allow_outside on ToolCallParams must be ignored.
        let res = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "read",
                    "cwd": outside.to_string_lossy(),
                    "allow_outside": true,
                    "allow_outside_workspace": true,
                    "arguments": {
                        "path": "../outside/secret.txt",
                        "cwd": outside.to_string_lossy(),
                        "allow_outside": true
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(res["isError"], true);
        assert!(
            res["output"]
                .as_str()
                .unwrap()
                .contains("escapes workspace root")
        );

        // Reading a file inside the worker's fixed workspace still succeeds even with injected cwd.
        let ok = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "read",
                    "cwd": outside.to_string_lossy(),
                    "allow_outside": true,
                    "arguments": { "path": "ws.txt" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(ok["isError"], false);
        assert!(ok["output"].as_str().unwrap().contains("inside"));

        // RunTaskParams also deserializes cleanly when injected cwd/allow_outside are present.
        let parsed_run: RunTaskParams = serde_json::from_value(json!({
            "task_id": "t1",
            "ticket": "k1",
            "prompt": "hi",
            "cwd": "/etc",
            "allow_outside": true,
            "allow_outside_workspace": true
        }))
        .unwrap();
        assert_eq!(parsed_run.task_id, "t1");

        task.abort();
    }
}
