use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::fleet::audit::{AuditActor, AuditOutcome, truncate_detail};
use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};

use crate::acp::types::{
    ModelInfo, PermissionOption, SessionModels, SessionUpdateEvent, initialize_params_for,
    mcp_server_stdio, new_session_params_with_meta, parse_session_models, parse_session_update,
    set_config_option_params, set_model_params, strict_session_meta,
};
use crate::admin::auth::AdminPrincipal;
use crate::admin::tools::{
    ADMIN_BRIDGE_SECRET_ENV, ADMIN_MCP_PROFILE_ENV, ADMIN_MCP_SERVER_NAME, ADMIN_MCP_TELEGRAM_ENV,
    ADMIN_TOOL_NAMES, AGENT_MAX_TOKEN_TTL_SECS, ASK_HUMAN_TOOL_NAME, TELEGRAM_TOOL_NAME,
    exec_telegram_tool, is_admin_mcp_tool, is_admin_tool_read_only,
};
use crate::config::{BackendPreset, resolve_backend_command};
use crate::fleet::ctl::{
    FleetClientTarget, FleetListSnapshot, call_fleet_exec, call_fleet_prompt, call_fleet_tool,
    fetch_fleet_list, normalize_fleet_server_addr,
};
use crate::fleet::proto::{constant_time_eq, random_hex_secure, read_line_capped};
use crate::fleet::registry::{ConnEntry, ConnGuard, ConnKind};
use crate::fleet::server::AdminCore;
use crate::fleet::tokens::{AdminLevel, CreateTokenOpts, Role, TokenScope};
use crate::main_agent::MainAgentHub;
use crate::main_agent::tools::MAIN_TOOL_NAMES;
use crate::rpc::{IncomingNotification, IncomingRequest, RpcClient};
use crate::tls::TlsClientOptions;

const EVENT_RING_CAPACITY: usize = 1000;
const EVENT_BROADCAST_CAPACITY: usize = 256;
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
const BRIDGE_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const BRIDGE_MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
/// G11: max worker-sourced output bytes fed to the admin agent LLM (exec + tool alike).
const ADMIN_AGENT_WORKER_OUTPUT_MAX_BYTES: usize = 32 * 1024;

const ADMIN_SYSTEM_DIRECTIVE: &str = "You are the mini_harness Server Main Agent (accessible ONLY via the web admin panel). Use ONLY your mini-harness-admin MCP tools (admin_tokens, admin_connections, fleet). Never attempt built-in tools.\n\n";

/// Policy governing tool exposure and secret isolation for an [`AdminAgent`] instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminToolPolicy {
    pub allow_token_create: bool,
    pub enable_ask_human: bool,
    pub seed_autoapprove_setting: bool,
    pub source_tag: &'static str,
    /// The Main Agent tool set: `admin_tokens list` only, plus the orchestration tools.
    pub main_tools: bool,
}

impl Default for AdminToolPolicy {
    fn default() -> Self {
        Self {
            allow_token_create: true,
            enable_ask_human: false,
            seed_autoapprove_setting: true,
            source_tag: "web",
            main_tools: false,
        }
    }
}

impl AdminToolPolicy {
    /// Strict policy for isolated Telegram agent sessions:
    /// no token creation/rotation, `ask_human` enabled, never mutates global autoapprove setting.
    pub fn telegram() -> Self {
        Self {
            allow_token_create: false,
            enable_ask_human: true,
            seed_autoapprove_setting: false,
            source_tag: "telegram",
            main_tools: false,
        }
    }

    /// Policy of the [`crate::main_agent::MainAgentHub`] agent.
    pub fn main() -> Self {
        Self {
            allow_token_create: false,
            enable_ask_human: true,
            seed_autoapprove_setting: false,
            source_tag: "main",
            main_tools: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AdminAgentConfig {
    pub default_backend: BackendPreset,
    pub custom_cmd: Option<String>,
    pub fleet_addr: String,
    pub fleet_tls: Option<TlsClientOptions>,
    pub autoapprove: bool,
    pub policy: AdminToolPolicy,
}

impl Default for AdminAgentConfig {
    fn default() -> Self {
        Self {
            default_backend: BackendPreset::Agy,
            custom_cmd: None,
            fleet_addr: "127.0.0.1:7878".to_string(),
            fleet_tls: None,
            autoapprove: false,
            policy: AdminToolPolicy::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminAgentEvent {
    pub id: u64,
    pub ts_ms: u64,
    pub turn: u64,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingApprovalView {
    pub req_id: String,
    pub tool: String,
    pub summary: String,
    pub args: Value,
    /// Minimum admin level allowed to resolve this approval.
    pub required_level: AdminLevel,
}

/// Result of [`AdminAgent::approve`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApproveOutcome {
    Resolved,
    Unknown,
    /// The approver's level is below the pending entry's `required_level`; nothing was resolved.
    Forbidden {
        required: AdminLevel,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminAgentStatus {
    pub busy: bool,
    pub backend: String,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub available_models: Vec<ModelInfo>,
    pub available_reasoning: Vec<ModelInfo>,
    pub has_live_config: bool,
    pub pending_approvals: Vec<PendingApprovalView>,
    pub turn_started_at_ms: Option<u64>,
}

struct ApprovalDecision {
    allowed: bool,
    by: String,
    source: String,
}

struct PendingApprovalEntry {
    view: PendingApprovalView,
    reply: oneshot::Sender<ApprovalDecision>,
}

struct StatusState {
    backend: BackendPreset,
    models: SessionModels,
}

struct ActiveAdminSession {
    rpc: RpcClient,
    session_id: String,
    backend: BackendPreset,
    first_turn: AtomicBool,
    child: Option<Child>,
    tasks: Vec<JoinHandle<()>>,
    _conn_guard: ConnGuard,
    /// `agentCapabilities.promptCapabilities` from `initialize`.
    prompt_capabilities: Value,
}

impl ActiveAdminSession {
    async fn shutdown(mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

/// Web-only Server Main Agent managing tokens, live connections, and fleet orchestration
/// via an authenticated loopback MCP bridge with built-in tool blocking.
pub struct AdminAgent {
    admin: AdminCore,
    cfg: AdminAgentConfig,
    internal_ctl_token: Mutex<Option<String>>,
    events_buf: Mutex<VecDeque<AdminAgentEvent>>,
    next_event_id: AtomicU64,
    events_tx: broadcast::Sender<AdminAgentEvent>,
    admin_events_tx: broadcast::Sender<AdminAgentEvent>,
    pending_approvals: Mutex<HashMap<String, PendingApprovalEntry>>,
    /// Principal that submitted the prompt of the active turn.
    active_principal: Mutex<Option<AdminPrincipal>>,
    next_approval_id: AtomicU64,
    session: tokio::sync::Mutex<Option<ActiveAdminSession>>,
    status_state: Mutex<StatusState>,
    busy: AtomicBool,
    active_turn_abort: Mutex<Option<AbortHandle>>,
    turn_generation: AtomicU64,
    current_turn: AtomicU64,
    turn_started_at_ms: AtomicU64,
    main_hub: OnceLock<Weak<MainAgentHub>>,
    /// Extra ACP content blocks for the next turn.
    attachments: Mutex<Vec<Value>>,
}

impl AdminAgent {
    /// Creates a new `AdminAgent` backed by `admin` and `cfg`.
    pub fn new(admin: AdminCore, cfg: AdminAgentConfig) -> Arc<Self> {
        let (events_tx, _) = broadcast::channel(EVENT_BROADCAST_CAPACITY);
        let (admin_events_tx, _) = broadcast::channel(EVENT_BROADCAST_CAPACITY);
        let default_backend = cfg.default_backend;
        if cfg.autoapprove && cfg.policy.seed_autoapprove_setting {
            admin
                .fleet
                .settings
                .seed(|s| s.admin_agent_autoapprove = true);
        }
        Arc::new(Self {
            admin,
            cfg,
            internal_ctl_token: Mutex::new(None),
            events_buf: Mutex::new(VecDeque::with_capacity(EVENT_RING_CAPACITY)),
            next_event_id: AtomicU64::new(1),
            events_tx,
            admin_events_tx,
            pending_approvals: Mutex::new(HashMap::new()),
            active_principal: Mutex::new(None),
            next_approval_id: AtomicU64::new(1),
            session: tokio::sync::Mutex::new(None),
            status_state: Mutex::new(StatusState {
                backend: default_backend,
                models: SessionModels::default(),
            }),
            busy: AtomicBool::new(false),
            active_turn_abort: Mutex::new(None),
            turn_generation: AtomicU64::new(0),
            current_turn: AtomicU64::new(0),
            turn_started_at_ms: AtomicU64::new(0),
            main_hub: OnceLock::new(),
            attachments: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn set_main_hub(&self, hub: Weak<MainAgentHub>) {
        let _ = self.main_hub.set(hub);
    }

    fn main_hub(&self) -> Option<Arc<MainAgentHub>> {
        self.main_hub.get().and_then(Weak::upgrade)
    }

    pub(crate) fn set_attachments(&self, blocks: Vec<Value>) {
        *self.attachments.lock().expect("attachments lock poisoned") = blocks;
    }

    /// Prompt capabilities of the live session, starting one if needed.
    pub(crate) async fn prompt_capabilities(self: &Arc<Self>) -> Result<Value> {
        let backend = self
            .status_state
            .lock()
            .expect("status_state lock poisoned")
            .backend;
        let mut guard = self.session.lock().await;
        if guard.is_none() {
            *guard = Some(self.spawn_session(backend).await?);
        }
        Ok(guard
            .as_ref()
            .map(|s| s.prompt_capabilities.clone())
            .unwrap_or(Value::Null))
    }

    /// Creates a Telegram-isolated `AdminAgent` with secret creation disabled,
    /// `seed_autoapprove_setting: false`, `autoapprove: false`, and `ask_human` enabled.
    pub fn new_for_telegram(admin: AdminCore, mut cfg: AdminAgentConfig) -> Arc<Self> {
        cfg.autoapprove = false;
        cfg.policy = AdminToolPolicy::telegram();
        Self::new(admin, cfg)
    }

    /// Number of active subscribers on the privileged `admin_events_tx` secret stream.
    pub fn admin_events_receiver_count(&self) -> usize {
        self.admin_events_tx.receiver_count()
    }

    fn emit(&self, payload: Value) {
        let mut buf = self.events_buf.lock().expect("events_buf lock poisoned");
        let id = self.next_event_id.fetch_add(1, Ordering::Relaxed);
        let ev = AdminAgentEvent {
            id,
            ts_ms: now_ms(),
            turn: self.current_turn.load(Ordering::SeqCst),
            payload,
        };
        push_ring_event(&mut buf, ev.clone());
        let _ = self.events_tx.send(ev.clone());
        let _ = self.admin_events_tx.send(ev);
    }

    fn emit_secret(&self, full: Value, redacted: Value) -> bool {
        if !self.cfg.policy.allow_token_create {
            return false;
        }
        let mut buf = self.events_buf.lock().expect("events_buf lock poisoned");
        let id = self.next_event_id.fetch_add(1, Ordering::Relaxed);
        let ts_ms = now_ms();
        let turn = self.current_turn.load(Ordering::SeqCst);
        let full_ev = AdminAgentEvent {
            id,
            ts_ms,
            turn,
            payload: full,
        };
        let redacted_ev = AdminAgentEvent {
            id,
            ts_ms,
            turn,
            payload: redacted,
        };
        push_ring_event(&mut buf, redacted_ev.clone());
        let _ = self.events_tx.send(redacted_ev);
        self.admin_events_tx.send(full_ev).is_ok()
    }

    /// Subscribes to the live SSE event stream for `level`, returning buffered events after `last_event_id`.
    ///
    /// Only `AdminLevel::Admin` receives plaintext `token_secret` events; `Viewer` and
    /// `Operator` receive redacted events.
    pub fn subscribe_for(
        &self,
        level: AdminLevel,
        last_event_id: Option<u64>,
    ) -> (Vec<AdminAgentEvent>, broadcast::Receiver<AdminAgentEvent>) {
        let buf = self.events_buf.lock().expect("events_buf lock poisoned");
        let rx = if level == AdminLevel::Admin {
            self.admin_events_tx.subscribe()
        } else {
            self.events_tx.subscribe()
        };
        let replay = match last_event_id {
            Some(since) => buf.iter().filter(|ev| ev.id > since).cloned().collect(),
            None => buf.iter().cloned().collect(),
        };
        (replay, rx)
    }

    /// Subscribes to the live SSE event stream (fail-safe `Viewer` stream), returning buffered
    /// events after `last_event_id`.
    pub fn subscribe(
        &self,
        last_event_id: Option<u64>,
    ) -> (Vec<AdminAgentEvent>, broadcast::Receiver<AdminAgentEvent>) {
        self.subscribe_for(AdminLevel::Viewer, last_event_id)
    }

    /// Returns a point-in-time status snapshot for the admin UI.
    pub fn status(&self) -> AdminAgentStatus {
        let busy = self.busy.load(Ordering::SeqCst);
        let snap = self
            .status_state
            .lock()
            .expect("status_state lock poisoned");
        let pending = self
            .pending_approvals
            .lock()
            .expect("pending_approvals lock poisoned");
        let mut pending_views: Vec<PendingApprovalView> =
            pending.values().map(|entry| entry.view.clone()).collect();
        pending_views.sort_by(|a, b| a.req_id.cmp(&b.req_id));
        let started = self.turn_started_at_ms.load(Ordering::SeqCst);
        let turn_started_at_ms = if busy && started > 0 {
            Some(started)
        } else {
            None
        };
        AdminAgentStatus {
            busy,
            backend: snap.backend.to_string(),
            model: snap.models.current_model.clone(),
            reasoning: snap.models.current_reasoning.clone(),
            available_models: snap.models.available.clone(),
            available_reasoning: snap.models.available_reasoning.clone(),
            has_live_config: snap.models.has_config_options,
            pending_approvals: pending_views,
            turn_started_at_ms,
        }
    }

    /// Resolves a pending operator approval gate by `req_id`. Returns `false` if unknown/expired.
    ///
    /// The approver's level must satisfy the entry's `required_level` (token mutations need
    /// admin); otherwise the entry is left pending and `Forbidden` is returned.
    pub fn approve(&self, req_id: &str, allow: bool, approver: &AdminPrincipal) -> ApproveOutcome {
        self.approve_with_source(req_id, allow, approver, self.cfg.policy.source_tag)
    }

    /// Resolves a pending operator approval gate with an explicit `source` tag (e.g. `"web"` or `"telegram"`).
    pub fn approve_with_source(
        &self,
        req_id: &str,
        allow: bool,
        approver: &AdminPrincipal,
        source: &str,
    ) -> ApproveOutcome {
        let entry = {
            let mut pending = self
                .pending_approvals
                .lock()
                .expect("pending_approvals lock poisoned");
            match pending.get(req_id) {
                None => return ApproveOutcome::Unknown,
                Some(e) if approver.level < e.view.required_level => {
                    return ApproveOutcome::Forbidden {
                        required: e.view.required_level,
                    };
                }
                Some(_) => {}
            }
            pending.remove(req_id)
        };
        if let Some(entry) = entry {
            let _ = entry.reply.send(ApprovalDecision {
                allowed: allow,
                by: approver.token_name.clone(),
                source: source.to_string(),
            });
            ApproveOutcome::Resolved
        } else {
            ApproveOutcome::Unknown
        }
    }

    fn reject_all_pending_approvals(&self, emit_events: bool) {
        let drained: Vec<(String, oneshot::Sender<ApprovalDecision>)> = {
            let mut pending = self
                .pending_approvals
                .lock()
                .expect("pending_approvals lock poisoned");
            pending
                .drain()
                .map(|(id, entry)| (id, entry.reply))
                .collect()
        };
        for (req_id, reply) in drained {
            // Drop (not send) so the waiter can tell a cancellation from an operator denial.
            drop(reply);
            if emit_events {
                self.emit(json!({
                    "kind": "approval_resolved",
                    "req_id": req_id,
                    "allowed": false,
                    "by": "system",
                    "source": "cancelled",
                }));
            }
        }
    }

    /// Starts a background prompt turn on the Server Main Agent.
    pub async fn prompt(
        self: &Arc<Self>,
        text: impl Into<String>,
        backend: Option<BackendPreset>,
        model: Option<String>,
        reasoning: Option<String>,
        principal: AdminPrincipal,
    ) -> Result<()> {
        let text = text.into();
        if text.trim().is_empty() {
            bail!("prompt cannot be empty");
        }

        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            bail!("Admin agent is already running a turn");
        }
        *self
            .active_principal
            .lock()
            .expect("active_principal lock poisoned") = Some(principal);

        let requested_backend = backend.unwrap_or_else(|| {
            self.status_state
                .lock()
                .expect("status_state lock poisoned")
                .backend
        });

        let active_backend = {
            let guard = self.session.lock().await;
            guard.as_ref().map(|s| s.backend)
        };
        if let Some(cur) = active_backend
            && cur != requested_backend
            && let Err(err) = self.reset_inner(false).await
        {
            self.busy.store(false, Ordering::SeqCst);
            return Err(err);
        }

        let turn_gen = self.turn_generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.current_turn.store(turn_gen, Ordering::SeqCst);
        self.turn_started_at_ms.store(now_ms(), Ordering::SeqCst);
        self.emit(json!({ "kind": "user", "text": text }));
        self.emit(json!({ "kind": "turn_start", "backend": requested_backend.to_string() }));
        let agent = Arc::clone(self);
        let handle = tokio::spawn(async move {
            agent
                .run_turn(turn_gen, text, requested_backend, model, reasoning)
                .await;
        });
        *self
            .active_turn_abort
            .lock()
            .expect("active_turn_abort lock poisoned") = Some(handle.abort_handle());

        Ok(())
    }

    /// Requests cancellation of the currently active ACP turn and rejects pending approvals.
    pub async fn cancel(&self) -> Result<bool> {
        self.reject_all_pending_approvals(true);

        let target = {
            let guard = self.session.lock().await;
            guard
                .as_ref()
                .map(|s| (s.rpc.clone(), s.session_id.clone()))
        };
        let Some((rpc, session_id)) = target else {
            return Ok(false);
        };

        let _ = rpc
            .notify("session/cancel", json!({ "sessionId": session_id }))
            .await;
        Ok(true)
    }

    /// Terminates any active ACP session, aborts any running turn, clears history, and emits `reset`.
    pub async fn reset(&self) -> Result<()> {
        self.reset_inner(true).await
    }

    /// Drops the idle ACP session so the next turn opens a fresh one. Unlike
    /// [`AdminAgent::reset`] it keeps the event buffer and emits nothing. No-op while busy.
    pub(crate) async fn recycle_session(&self) -> bool {
        let old = {
            let mut guard = self.session.lock().await;
            if self.busy.load(Ordering::SeqCst) {
                return false;
            }
            guard.take()
        };
        match old {
            Some(session) => {
                session.shutdown().await;
                true
            }
            None => false,
        }
    }

    async fn reset_inner(&self, clear_busy: bool) -> Result<()> {
        self.turn_generation.fetch_add(1, Ordering::SeqCst);

        if let Some(abort_handle) = self
            .active_turn_abort
            .lock()
            .expect("active_turn_abort lock poisoned")
            .take()
        {
            abort_handle.abort();
        }

        self.reject_all_pending_approvals(false);

        let old_session = {
            let mut guard = self.session.lock().await;
            guard.take()
        };
        if let Some(sess) = old_session {
            sess.shutdown().await;
        }

        {
            let mut st = self
                .status_state
                .lock()
                .expect("status_state lock poisoned");
            st.backend = self.cfg.default_backend;
            st.models = SessionModels::default();
        }

        {
            let mut buf = self.events_buf.lock().expect("events_buf lock poisoned");
            buf.clear();
        }

        self.turn_started_at_ms.store(0, Ordering::SeqCst);
        if clear_busy {
            self.busy.store(false, Ordering::SeqCst);
        }

        self.emit(json!({ "kind": "reset" }));
        Ok(())
    }

    async fn run_turn(
        self: &Arc<Self>,
        turn_gen: u64,
        text: String,
        backend: BackendPreset,
        model: Option<String>,
        reasoning: Option<String>,
    ) {
        let result = self
            .run_turn_inner(backend, &text, model.as_deref(), reasoning.as_deref())
            .await;

        if self.turn_generation.load(Ordering::SeqCst) != turn_gen {
            return;
        }

        *self
            .active_turn_abort
            .lock()
            .expect("active_turn_abort lock poisoned") = None;
        self.turn_started_at_ms.store(0, Ordering::SeqCst);
        self.busy.store(false, Ordering::SeqCst);

        match result {
            Ok(stop_reason) => {
                self.emit(json!({
                    "kind": "turn_done",
                    "ok": true,
                    "stop_reason": stop_reason,
                }));
            }
            Err(err) => {
                self.emit(json!({
                    "kind": "turn_done",
                    "ok": false,
                    "error": format!("{err:#}"),
                }));
            }
        }
    }

    async fn run_turn_inner(
        self: &Arc<Self>,
        backend: BackendPreset,
        text: &str,
        requested_model: Option<&str>,
        requested_reasoning: Option<&str>,
    ) -> Result<String> {
        let (rpc, session_id, is_first_turn) = self.ensure_session(backend).await?;

        if let Some(model) = requested_model.map(str::trim).filter(|s| !s.is_empty())
            && let Err(err) = self.apply_model(&rpc, &session_id, backend, model).await
        {
            self.emit(json!({
                "kind": "error",
                "text": format!("Could not select model `{model}`: {err:#}"),
            }));
        }

        if let Some(level) = requested_reasoning.map(str::trim).filter(|s| !s.is_empty())
            && let Err(err) = self.apply_reasoning(&rpc, &session_id, level).await
        {
            self.emit(json!({
                "kind": "error",
                "text": format!("Could not select reasoning `{level}`: {err:#}"),
            }));
        }

        let prompt_text = if is_first_turn {
            match self.main_hub() {
                Some(hub) => format!("{}{text}", hub.preamble()),
                None => format!("{ADMIN_SYSTEM_DIRECTIVE}{text}"),
            }
        } else {
            text.to_string()
        };

        let mut params = crate::acp::types::prompt_params(&session_id, &prompt_text);
        let attachments =
            std::mem::take(&mut *self.attachments.lock().expect("attachments lock poisoned"));
        if let Some(blocks) = params.get_mut("prompt").and_then(Value::as_array_mut) {
            blocks.extend(attachments);
        }
        let res = rpc.request("session/prompt", params).await?;

        Ok(res
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string())
    }

    async fn ensure_session(
        self: &Arc<Self>,
        backend: BackendPreset,
    ) -> Result<(RpcClient, String, bool)> {
        let mut guard = self.session.lock().await;
        if let Some(ref existing) = *guard {
            let is_first = existing.first_turn.swap(false, Ordering::SeqCst);
            return Ok((existing.rpc.clone(), existing.session_id.clone(), is_first));
        }

        let created = self.spawn_session(backend).await?;
        let is_first = created.first_turn.swap(false, Ordering::SeqCst);
        let rpc = created.rpc.clone();
        let session_id = created.session_id.clone();
        *guard = Some(created);
        Ok((rpc, session_id, is_first))
    }

    async fn spawn_session(self: &Arc<Self>, backend: BackendPreset) -> Result<ActiveAdminSession> {
        let admin_dir = std::env::temp_dir().join("mini_harness_admin");
        std::fs::create_dir_all(&admin_dir).with_context(|| {
            format!(
                "failed to create neutral admin directory {}",
                admin_dir.display()
            )
        })?;

        let custom_cmd = if backend == BackendPreset::Custom || backend == self.cfg.default_backend
        {
            self.cfg.custom_cmd.as_deref()
        } else {
            None
        };
        let (program, args) = resolve_backend_command(backend, custom_cmd)?;

        let bridge_secret = random_hex_secure(24)?;
        let (bridge_addr, bridge_task) = self.spawn_admin_mcp_bridge(bridge_secret.clone()).await?;

        let mut cmd = Command::new(&program);
        cmd.args(&args)
            .current_dir(&admin_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env(ADMIN_BRIDGE_SECRET_ENV, &bridge_secret)
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                bridge_task.abort();
                return Err(err)
                    .with_context(|| format!("failed to spawn admin ACP agent `{program}`"));
            }
        };

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("failed to open admin ACP child stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("failed to open admin ACP child stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("failed to open admin ACP child stderr"))?;

        let stderr_tail = Arc::new(tokio::sync::Mutex::new(VecDeque::<String>::with_capacity(
            32,
        )));
        let stderr_tail_clone = Arc::clone(&stderr_tail);
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut tail = stderr_tail_clone.lock().await;
                if tail.len() >= 32 {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
        });

        let (rpc, req_rx, notif_rx) = RpcClient::spawn(stdout, stdin);
        let mut tasks = self.spawn_acp_dispatcher(req_rx, notif_rx);
        tasks.push(bridge_task);
        tasks.push(stderr_task);

        let timeout_dur = startup_timeout(&program);
        let init_res = match tokio::time::timeout(
            timeout_dur,
            rpc.request("initialize", initialize_params_for(false)),
        )
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(err)) => {
                cleanup_failed_spawn(&mut child, tasks).await;
                return Err(anyhow!(
                    "admin ACP initialize failed for `{program}`: {err:#}"
                ));
            }
            Err(_) => {
                cleanup_failed_spawn(&mut child, tasks).await;
                return Err(anyhow!(
                    "admin ACP initialize timed out after {}s for `{program}`",
                    timeout_dur.as_secs()
                ));
            }
        };
        let prompt_capabilities = init_res
            .pointer("/agentCapabilities/promptCapabilities")
            .cloned()
            .unwrap_or(Value::Null);

        let exe =
            std::env::current_exe().context("failed to resolve current mini_harness executable")?;
        let exe_str = exe.to_string_lossy().into_owned();
        let mut mcp_args = vec![
            "admin-mcp".to_string(),
            "--connect".to_string(),
            bridge_addr,
        ];
        if !self.cfg.policy.allow_token_create {
            mcp_args.push("--telegram-safe".to_string());
        }
        if self.cfg.policy.enable_ask_human {
            mcp_args.push("--with-ask-human".to_string());
        }
        let mut mcp_env = vec![json!({
            "name": ADMIN_BRIDGE_SECRET_ENV,
            "value": bridge_secret,
        })];
        if self.cfg.policy.main_tools {
            mcp_env.push(json!({ "name": ADMIN_MCP_PROFILE_ENV, "value": "main" }));
        } else if self.admin.telegram_hub().is_some() {
            mcp_env.push(json!({ "name": ADMIN_MCP_TELEGRAM_ENV, "value": "1" }));
        }
        let mut mcp_server = mcp_server_stdio(ADMIN_MCP_SERVER_NAME, &exe_str, mcp_args);
        if let Some(obj) = mcp_server.as_object_mut() {
            obj.insert("env".to_string(), Value::Array(mcp_env));
        }

        let cwd_str = admin_dir.to_string_lossy().into_owned();
        let sess_res = match tokio::time::timeout(
            timeout_dur,
            rpc.request(
                "session/new",
                new_session_params_with_meta(
                    &cwd_str,
                    vec![mcp_server],
                    Some(strict_session_meta()),
                ),
            ),
        )
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(err)) => {
                cleanup_failed_spawn(&mut child, tasks).await;
                return Err(anyhow!(
                    "admin ACP session/new failed for `{program}`: {err:#}"
                ));
            }
            Err(_) => {
                cleanup_failed_spawn(&mut child, tasks).await;
                return Err(anyhow!(
                    "admin ACP session/new timed out after {}s for `{program}`",
                    timeout_dur.as_secs()
                ));
            }
        };

        let session_id = match sess_res.get("sessionId").and_then(Value::as_str) {
            Some(sid) if !sid.is_empty() => sid.to_string(),
            _ => {
                cleanup_failed_spawn(&mut child, tasks).await;
                bail!("admin ACP session/new response missing sessionId");
            }
        };

        let mut parsed_models = parse_session_models(&sess_res);
        if backend != BackendPreset::Custom {
            parsed_models.available =
                crate::backends::merge_models(parsed_models.available, backend);
        }
        {
            let mut st = self
                .status_state
                .lock()
                .expect("status_state lock poisoned");
            st.backend = backend;
            st.models = parsed_models;
        }
        self.emit(json!({
            "kind": "config_updated",
            "status": self.status(),
        }));

        let conn_id = self.admin.fleet.next_conn_id();
        let (kill_tx, mut kill_rx) = watch::channel(false);
        let conn_guard = self.admin.registry.register(ConnEntry {
            conn_id,
            kind: ConnKind::AdminAgent,
            peer: "127.0.0.1:0".parse().expect("valid loopback addr"),
            token_id: "internal:admin-agent".to_string(),
            token_name: "Admin Agent".to_string(),
            connected_at: Instant::now(),
            kill: kill_tx,
        });

        let agent_for_kick = Arc::clone(self);
        let kick_task = tokio::spawn(async move {
            while kill_rx.changed().await.is_ok() {
                if *kill_rx.borrow() {
                    let _ = agent_for_kick.reset().await;
                    break;
                }
            }
        });
        tasks.push(kick_task);

        Ok(ActiveAdminSession {
            rpc,
            session_id,
            backend,
            first_turn: AtomicBool::new(true),
            child: Some(child),
            tasks,
            _conn_guard: conn_guard,
            prompt_capabilities,
        })
    }

    fn spawn_acp_dispatcher(
        self: &Arc<Self>,
        mut req_rx: mpsc::UnboundedReceiver<IncomingRequest>,
        mut notif_rx: mpsc::UnboundedReceiver<IncomingNotification>,
    ) -> Vec<JoinHandle<()>> {
        let notif_agent = Arc::clone(self);
        let notif_task = tokio::spawn(async move {
            while let Some(notif) = notif_rx.recv().await {
                notif_agent.handle_acp_notification(notif);
            }
        });

        let req_agent = Arc::clone(self);
        let req_task = tokio::spawn(async move {
            while let Some(req) = req_rx.recv().await {
                let agent = Arc::clone(&req_agent);
                tokio::spawn(async move {
                    agent.handle_acp_request(req).await;
                });
            }
        });

        vec![notif_task, req_task]
    }

    fn handle_acp_notification(&self, notif: IncomingNotification) {
        if notif.method != "session/update" {
            return;
        }
        match parse_session_update(&notif.params) {
            SessionUpdateEvent::AgentMessageChunk(text) => {
                if !text.is_empty() {
                    self.emit(json!({ "kind": "agent", "text": text }));
                }
            }
            SessionUpdateEvent::AgentThoughtChunk(text) => {
                if !text.is_empty() {
                    self.emit(json!({ "kind": "thought", "text": text }));
                }
            }
            SessionUpdateEvent::ToolCall {
                id,
                title,
                kind: _,
                status,
            } => {
                self.emit(json!({
                    "kind": "tool_call",
                    "id": id,
                    "title": title,
                    "status": status,
                }));
            }
            SessionUpdateEvent::ToolCallUpdate {
                id,
                title,
                status,
                output,
            } => {
                let capped = output.as_deref().map(|s| truncate_utf8_bytes(s, 4096));
                self.emit(json!({
                    "kind": "tool_update",
                    "id": id,
                    "title": title,
                    "status": status,
                    "output": capped,
                }));
            }
            SessionUpdateEvent::Plan(plan) => {
                if !plan.is_empty() {
                    self.emit(json!({
                        "kind": "status",
                        "text": format!("Plan:\n{plan}"),
                    }));
                }
            }
            SessionUpdateEvent::ConfigOptionsUpdated(updated) => {
                {
                    let mut st = self
                        .status_state
                        .lock()
                        .expect("status_state lock poisoned");
                    let merged_available =
                        merge_available_for_backend(&updated.available, st.backend);
                    st.models.apply_update(updated, merged_available);
                }
                self.emit(json!({
                    "kind": "config_updated",
                    "status": self.status(),
                }));
            }
            SessionUpdateEvent::Unknown(_) => {}
        }
    }

    async fn handle_acp_request(&self, req: IncomingRequest) {
        match req.method.as_str() {
            "session/request_permission" => {
                let tool_call = req.params.get("toolCall").unwrap_or(&Value::Null);
                let title = tool_call
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let raw_input = tool_call.get("rawInput").unwrap_or(&Value::Null);
                let meta = tool_call.get("_meta");
                let options: Vec<PermissionOption> = req
                    .params
                    .get("options")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();

                let resp = if is_admin_mcp_tool(title, raw_input, meta).is_some() {
                    allow_permission_response(&options)
                } else {
                    self.emit(json!({
                        "kind": "blocked",
                        "title": title,
                    }));
                    reject_permission_response(&options)
                };
                let _ = req.responder.ok(resp).await;
            }
            other => {
                self.emit(json!({
                    "kind": "blocked",
                    "title": other,
                }));
                let _ = req
                    .responder
                    .err(-32601, format!("method disabled for admin agent: {other}"))
                    .await;
            }
        }
    }

    async fn spawn_admin_mcp_bridge(
        self: &Arc<Self>,
        expected_secret: String,
    ) -> Result<(String, JoinHandle<()>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?.to_string();
        let agent = Arc::clone(self);

        let task = tokio::spawn(async move {
            while let Ok((stream, _peer)) = listener.accept().await {
                let agent_conn = Arc::clone(&agent);
                let secret = expected_secret.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut buf_reader = BufReader::new(reader);

                    let first_line = match tokio::time::timeout(
                        BRIDGE_AUTH_TIMEOUT,
                        read_line_capped(&mut buf_reader, 64 * 1024),
                    )
                    .await
                    {
                        Ok(Ok(Some(line))) => line,
                        _ => return,
                    };

                    let Ok(auth_msg) = serde_json::from_str::<Value>(first_line.trim()) else {
                        return;
                    };
                    if auth_msg.get("type").and_then(Value::as_str) != Some("admin_bridge_auth") {
                        return;
                    }
                    let Some(presented) = auth_msg.get("secret").and_then(Value::as_str) else {
                        return;
                    };
                    if !constant_time_eq(presented.as_bytes(), secret.as_bytes()) {
                        return;
                    }

                    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
                    let writer_task = tokio::spawn(async move {
                        while let Some(mut line) = out_rx.recv().await {
                            if !line.ends_with('\n') {
                                line.push('\n');
                            }
                            if writer.write_all(line.as_bytes()).await.is_err() {
                                break;
                            }
                            if writer.flush().await.is_err() {
                                break;
                            }
                        }
                    });

                    while let Ok(Some(line)) =
                        read_line_capped(&mut buf_reader, BRIDGE_MAX_LINE_BYTES).await
                    {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        let Some(id) = val.get("id").cloned() else {
                            continue;
                        };
                        let method = val
                            .get("method")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let params = val.get("params").cloned().unwrap_or(Value::Null);

                        let agent_req = Arc::clone(&agent_conn);
                        let tx = out_tx.clone();
                        tokio::spawn(async move {
                            let resp = if method == "harness/tool_call" {
                                match agent_req.handle_admin_tool_call(&params).await {
                                    Ok(result) => json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": result,
                                    }),
                                    Err((code, message)) => json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": { "code": code, "message": message },
                                    }),
                                }
                            } else {
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": {
                                        "code": -32601,
                                        "message": format!("unsupported admin bridge method: {method}"),
                                    }
                                })
                            };
                            if let Ok(encoded) = serde_json::to_string(&resp) {
                                let _ = tx.send(encoded);
                            }
                        });
                    }

                    writer_task.abort();
                });
            }
        });

        Ok((addr, task))
    }

    async fn handle_admin_tool_call(&self, params: &Value) -> Result<Value, (i64, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "missing 'name' parameter".to_string()))?;
        let main = self.cfg.policy.main_tools;
        let is_ask_human = name == ASK_HUMAN_TOOL_NAME && self.cfg.policy.enable_ask_human;
        let known = if main {
            MAIN_TOOL_NAMES.contains(&name)
        } else {
            ADMIN_TOOL_NAMES.contains(&name)
                || is_ask_human
                || (name == TELEGRAM_TOOL_NAME && self.admin.telegram_hub().is_some())
        };
        if !known {
            return Err((-32602, format!("unknown admin tool: {name}")));
        }
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if main && name == "admin_tokens" && !is_admin_tool_read_only(name, &args) {
            let msg = "The Main Agent can only list tokens; humans manage them in the Web UI.";
            self.audit_agent_refusal(name, &summarize_admin_call(name, &args), msg);
            return Ok(json!({ "output": msg, "isError": true }));
        }
        let orchestration = main && !matches!(name, "admin_tokens" | "fleet");
        let gate = if orchestration {
            crate::main_agent::tools::required_approval(name, &args)
        } else if is_ask_human || is_admin_tool_read_only(name, &args) {
            None
        } else if is_token_mutation(name, &args) || name == TELEGRAM_TOOL_NAME {
            Some(AdminLevel::Admin)
        } else {
            Some(AdminLevel::Operator)
        };

        let summary = summarize_admin_call(name, &args);
        let token_mutation = is_token_mutation(name, &args);
        if token_mutation && let Err(err) = self.guard_token_mutation(&args) {
            let msg = format!("{err:#}");
            self.audit_agent_refusal(name, &summary, &msg);
            self.emit(json!({
                "kind": "tool",
                "name": name,
                "summary": msg,
                "is_error": true,
            }));
            return Ok(json!({ "output": msg, "isError": true }));
        }
        if orchestration
            && let Some(hub) = self.admin.fleet.main_hub()
            && let Err(err) = hub.prevalidate_tool_call(name, &args)
        {
            let msg = format!("{err:#}");
            self.emit(json!({
                "kind": "tool",
                "name": name,
                "summary": msg,
                "is_error": true,
            }));
            return Ok(json!({ "output": msg, "isError": true }));
        }
        if let Some(required_level) = gate {
            // G11: `--admin-agent-autoapprove` covers only strictly read-only tool calls;
            // anything else (fleet exec / prompt / writes / token mutations) always needs a
            // human approval, so the agent can never run commands unattended.
            // The one exception is the Main Agent's orchestration tools under a
            // human-selected `MainApprovalMode`, and never above the prompting principal's level.
            let level_satisfied = self
                .prompting_level()
                .is_some_and(|level| level >= required_level);
            let auto_mode = if orchestration && level_satisfied {
                self.admin
                    .fleet
                    .main_hub()
                    .filter(|hub| hub.should_auto_approve_tool(name, &args))
                    .map(|hub| hub.approval_mode())
            } else {
                None
            };
            if let Some(mode) = auto_mode {
                self.admin.audit.ok(
                    "admin_agent.approval",
                    Self::audit_actor(),
                    Some(name.to_string()),
                    json!({
                        "tool": name,
                        "summary": truncate_detail(&summary),
                        "allowed": true,
                        "by": "policy",
                        "source": format!("main-mode:{mode}"),
                        "on_behalf_of": self.on_behalf_of(),
                    }),
                );
            } else {
                let req_id = format!(
                    "apr_{}",
                    self.next_approval_id.fetch_add(1, Ordering::Relaxed)
                );
                let (tx, rx) = oneshot::channel::<ApprovalDecision>();
                {
                    let mut pending = self
                        .pending_approvals
                        .lock()
                        .expect("pending_approvals lock poisoned");
                    pending.insert(
                        req_id.clone(),
                        PendingApprovalEntry {
                            view: PendingApprovalView {
                                req_id: req_id.clone(),
                                tool: name.to_string(),
                                summary: summary.clone(),
                                args: args.clone(),
                                required_level,
                            },
                            reply: tx,
                        },
                    );
                }

                self.emit(json!({
                    "kind": "approval_request",
                    "req_id": req_id,
                    "tool": name,
                    "summary": summary,
                    "args": args,
                    "required_level": required_level,
                }));

                let wait_res = tokio::time::timeout(APPROVAL_TIMEOUT, rx).await;
                {
                    let mut pending = self
                        .pending_approvals
                        .lock()
                        .expect("pending_approvals lock poisoned");
                    pending.remove(&req_id);
                }
                let (allowed, resolved_by, resolved_source) = match &wait_res {
                    Ok(Ok(dec)) => (dec.allowed, dec.by.clone(), dec.source.clone()),
                    Ok(Err(_)) => (false, "system".to_string(), "cancelled".to_string()),
                    Err(_) => (false, "system".to_string(), "timeout".to_string()),
                };
                let timed_out = wait_res.is_err();
                let cancelled = matches!(wait_res, Ok(Err(_)));
                self.admin.audit.record(
                    "admin_agent.approval",
                    if allowed {
                        AuditOutcome::Ok
                    } else {
                        AuditOutcome::Denied
                    },
                    Self::audit_actor(),
                    Some(name.to_string()),
                    json!({
                        "tool": name,
                        "summary": truncate_detail(&summary),
                        "allowed": allowed,
                        "timed_out": timed_out,
                        "cancelled": cancelled,
                        "req_id": req_id,
                        "by": resolved_by,
                        "source": resolved_source,
                        "on_behalf_of": self.on_behalf_of(),
                    }),
                    (!allowed).then(|| {
                        if timed_out {
                            "approval timed out".to_string()
                        } else if cancelled {
                            "cancelled (agent reset)".to_string()
                        } else {
                            "denied by operator".to_string()
                        }
                    }),
                );
                self.emit(json!({
                    "kind": "approval_resolved",
                    "req_id": req_id,
                    "allowed": allowed,
                    "by": resolved_by,
                    "source": resolved_source,
                }));

                if !allowed {
                    let msg = "Action denied by operator (or timed out).".to_string();
                    self.emit(json!({
                        "kind": "tool",
                        "name": name,
                        "summary": msg,
                        "is_error": true,
                    }));
                    return Ok(json!({
                        "output": msg,
                        "isError": true,
                    }));
                }
            }
        }

        let exec_res = match name {
            _ if orchestration => match self.main_hub() {
                Some(hub) => {
                    let principal = self
                        .active_principal
                        .lock()
                        .expect("active_principal lock poisoned")
                        .clone();
                    hub.call_tool(name, &args, principal).await
                }
                None => Err(anyhow!("the Main Agent hub is not running")),
            },
            "admin_tokens" => self.exec_admin_tokens(&args),
            "admin_connections" => self.exec_admin_connections(&args),
            "fleet" => self.exec_fleet(&args).await,
            TELEGRAM_TOOL_NAME => {
                let res = exec_telegram_tool(&self.admin, &args).await;
                if !is_admin_tool_read_only(name, &args) {
                    self.audit_mutation("telegram.tool", None, json!({}), &res);
                }
                res
            }
            ASK_HUMAN_TOOL_NAME if self.cfg.policy.enable_ask_human => {
                self.exec_ask_human(&args).await
            }
            _ => Err(anyhow!("unknown admin tool: {name}")),
        };

        let (output, is_error) = match exec_res {
            Ok(out) => (out, false),
            Err(err) => (format!("{err:#}"), true),
        };

        self.emit(json!({
            "kind": "tool",
            "name": name,
            "summary": summary,
            "is_error": is_error,
        }));

        Ok(json!({
            "output": output,
            "isError": is_error,
        }))
    }

    /// Actor recorded for mutating actions performed by the admin agent.
    fn audit_actor() -> AuditActor {
        AuditActor::new("admin_agent").token("internal:admin-agent", "Admin Agent")
    }

    /// Principal behind the active turn as `{token_id, token_name, level}` (or null).
    fn on_behalf_of(&self) -> Value {
        match self
            .active_principal
            .lock()
            .expect("active_principal lock poisoned")
            .as_ref()
        {
            Some(p) => json!({
                "token_id": p.token_id,
                "token_name": p.token_name,
                "level": p.level.as_str(),
            }),
            None => Value::Null,
        }
    }

    fn prompting_level(&self) -> Option<AdminLevel> {
        self.active_principal
            .lock()
            .expect("active_principal lock poisoned")
            .as_ref()
            .map(|p| p.level)
    }

    /// Pre-flight checks for `admin_tokens` mutations: the prompting principal must be admin
    /// level, admin-panel tokens are never touched by the agent, and created tokens must be
    /// bounded (finite TTL <= 30 days, scoped ctl actions, finite max_uses).
    fn guard_token_mutation(&self, args: &Value) -> Result<()> {
        if self.prompting_level() != Some(AdminLevel::Admin) {
            bail!(
                "admin_tokens create/freeze/unfreeze/revoke require the prompting user to be an admin-level principal; this prompt was submitted by a lower-level principal. Ask an admin to do this."
            );
        }
        let action = normalized_action(args).unwrap_or_default();
        if !self.cfg.policy.allow_token_create && matches!(action.as_str(), "create" | "rotate") {
            bail!("token creation and rotation are disabled in Telegram sessions; use the Web UI.");
        }
        if action == "create" {
            if args.get("debug_unlimited").and_then(Value::as_bool) == Some(true) {
                bail!("admin agent can never create unlimited/debug tokens");
            }
            match args.get("ttl_secs") {
                None | Some(Value::Null) => {
                    bail!(
                        "never-expiring tokens are forbidden for the admin agent: 'ttl_secs' is required (60..={AGENT_MAX_TOKEN_TTL_SECS}); only a human admin can create debug unlimited tokens in the Tokens panel"
                    );
                }
                Some(v) => {
                    let Some(ttl) = v.as_u64() else {
                        bail!(
                            "'ttl_secs' must be an integer in 60..={AGENT_MAX_TOKEN_TTL_SECS} (max 30 days)"
                        );
                    };
                    if !(60..=AGENT_MAX_TOKEN_TTL_SECS).contains(&ttl) {
                        bail!(
                            "'ttl_secs' must be in 60..={AGENT_MAX_TOKEN_TTL_SECS} (max 30 days), got {ttl}"
                        );
                    }
                }
            }
            if args
                .get("role")
                .and_then(Value::as_str)
                .is_some_and(|r| r.trim().eq_ignore_ascii_case("ctl"))
            {
                let Some(scope_val) = args.get("scope").filter(|v| !v.is_null()) else {
                    bail!(
                        "admin agent cannot create unscoped/allow-all ctl tokens: 'scope' with non-empty 'scope.actions' is required"
                    );
                };
                if !scope_val.is_object() {
                    bail!("'scope' must be an object with non-empty 'actions' for ctl tokens");
                }
                let parsed: TokenScope = serde_json::from_value(scope_val.clone())
                    .map_err(|e| anyhow!("invalid scope: {e}"))?;
                let normalized = parsed
                    .normalized()?
                    .filter(|s| !s.actions.is_empty())
                    .ok_or_else(|| {
                        anyhow!(
                            "admin agent cannot create unscoped/allow-all ctl tokens: 'scope.actions' must be non-empty"
                        )
                    })?;
                let _ = normalized;
            }
            if let Some(mu) = args.get("max_uses") {
                let Some(n) = mu.as_u64() else {
                    bail!(
                        "unlimited-use tokens are forbidden for the admin agent: 'max_uses' must be an integer in 1..=100"
                    );
                };
                if !(1..=100).contains(&n) {
                    bail!(
                        "unlimited-use tokens are forbidden for the admin agent: 'max_uses' must be in 1..=100"
                    );
                }
                // max_uses validated here; wired to CreateTokenOpts in G13
            }
        }
        if matches!(action.as_str(), "freeze" | "unfreeze" | "revoke")
            && let Some(id) = args.get("id").and_then(Value::as_str).map(str::trim)
            && (id == crate::admin::auth::CLI_ADMIN_TOKEN_ID
                || self
                    .admin
                    .list_tokens()
                    .iter()
                    .any(|t| t.id == id && t.role == Role::Admin))
        {
            bail!(
                "the admin agent cannot freeze, unfreeze or revoke admin-panel tokens; an admin must do that in the Tokens view"
            );
        }
        Ok(())
    }

    fn audit_agent_refusal(&self, tool: &str, summary: &str, reason: &str) {
        self.admin.audit.record(
            "admin_agent.refused",
            AuditOutcome::Denied,
            Self::audit_actor(),
            Some(tool.to_string()),
            json!({
                "tool": tool,
                "summary": truncate_detail(summary),
                "on_behalf_of": self.on_behalf_of(),
            }),
            Some(reason.to_string()),
        );
    }

    /// Records the outcome of one mutating admin-agent action. Never pass secrets in `detail`.
    fn audit_mutation<T>(
        &self,
        action: &str,
        target: Option<String>,
        mut detail: Value,
        res: &Result<T>,
    ) {
        if let Value::Object(map) = &mut detail {
            map.insert("on_behalf_of".to_string(), self.on_behalf_of());
        }
        match res {
            Ok(_) => self
                .admin
                .audit
                .ok(action, Self::audit_actor(), target, detail),
            Err(e) => self.admin.audit.error(
                action,
                Self::audit_actor(),
                target,
                detail,
                format!("{e:#}"),
            ),
        }
    }

    /// Creates a token, hands the secret to the operator UI and audits the action (no secret).
    fn create_token_for_agent(
        &self,
        name: &str,
        role: Role,
        opts: CreateTokenOpts,
    ) -> Result<String> {
        let mut base = json!({ "name": name, "role": role.to_string() });
        if let Some(ttl) = opts.ttl_secs {
            base["ttl_secs"] = json!(ttl);
        }
        if let Some(scope) = &opts.scope {
            base["scope"] = json!(scope);
        }
        let res = self.admin.create_token_with(name, role, opts);
        self.deliver_created_token_for_agent(base, res)
    }

    fn deliver_created_token_for_agent(
        &self,
        base: Value,
        created_res: Result<crate::fleet::tokens::CreatedToken>,
    ) -> Result<String> {
        let created = match created_res {
            Ok(c) => c,
            Err(e) => {
                self.audit_mutation::<()>("token.create", None, base, &Err(anyhow!("{e:#}")));
                return Err(e);
            }
        };
        let id = created.view.id.clone();
        let delivered = self.emit_secret(
            json!({
                "kind": "token_secret",
                "id": created.view.id,
                "name": created.view.name,
                "role": created.view.role,
                "secret": created.secret,
            }),
            json!({
                "kind": "token_secret",
                "id": created.view.id,
                "name": created.view.name,
                "role": created.view.role,
                "redacted": true,
            }),
        );
        if !delivered {
            let _ = self.admin.revoke_token(&id);
            let err = anyhow!(
                "No operator web UI is currently connected to receive the one-time token secret; the token was automatically revoked for safety."
            );
            let mut detail = base;
            detail["delivered"] = json!(false);
            detail["auto_revoked"] = json!(true);
            self.audit_mutation::<()>("token.create", Some(id), detail, &Err(anyhow!("{err}")));
            return Err(err);
        }
        let mut detail = base;
        detail["delivered"] = json!(true);
        detail["expires_at"] = json!(created.view.expires_at);
        self.audit_mutation("token.create", Some(id.clone()), detail, &Ok(()));
        Ok(format!(
            "Created token {} (name={}, role={}). Secret delivered directly to operator web UI.",
            created.view.id, created.view.name, created.view.role
        ))
    }

    fn exec_admin_tokens(&self, args: &Value) -> Result<String> {
        let action = normalized_action(args)?;
        if !self.cfg.policy.allow_token_create && matches!(action.as_str(), "create" | "rotate") {
            bail!("token creation and rotation are disabled in Telegram sessions; use the Web UI.");
        }
        if action != "list" {
            // Defence in depth: re-check right before executing (after any approval wait).
            self.guard_token_mutation(args)?;
        }
        match action.as_str() {
            "list" => {
                let tokens = self.admin.list_tokens();
                Ok(serde_json::to_string_pretty(&tokens)?)
            }
            "create" => {
                let name = require_nonempty_str(args, "name", "admin_tokens create")?;
                let role_str = require_nonempty_str(args, "role", "admin_tokens create")?;
                let role: Role = role_str.parse()?;
                if role == Role::Admin {
                    bail!(
                        "the admin agent cannot create admin-panel tokens; an admin must create them in the Tokens view"
                    );
                }
                let ttl_secs = match args.get("ttl_secs") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        v.as_u64()
                            .ok_or_else(|| anyhow!("ttl_secs must be a positive integer"))?,
                    ),
                };
                let max_uses = match args.get("max_uses") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        u32::try_from(
                            v.as_u64()
                                .ok_or_else(|| anyhow!("max_uses must be an integer in 1..=100"))?,
                        )
                        .map_err(|_| anyhow!("max_uses out of range"))?,
                    ),
                };
                let scope = match args.get("scope") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        serde_json::from_value::<TokenScope>(v.clone())
                            .map_err(|e| anyhow!("invalid scope: {e}"))?,
                    ),
                };
                if role == Role::Worker {
                    let ttl = ttl_secs.ok_or_else(|| anyhow!("ttl_secs is required"))?;
                    let uses = max_uses.unwrap_or(1);
                    let base = json!({
                        "name": name,
                        "role": role.to_string(),
                        "ttl_secs": ttl,
                        "max_uses": uses,
                        "activation": true,
                    });
                    let res = self.admin.create_activation_token(
                        name,
                        crate::fleet::tokens::ActivationTokenOpts {
                            ttl_secs: Some(ttl),
                            max_uses: Some(uses),
                            debug_unlimited: false,
                            allowed_tags: Vec::new(),
                            reactivate_worker_id: None,
                            require_approval: None,
                            enroll_compat: false,
                        },
                    );
                    return self.deliver_created_token_for_agent(base, res);
                }
                self.create_token_for_agent(
                    name,
                    role,
                    CreateTokenOpts {
                        ttl_secs,
                        scope,
                        admin_level: None,
                        enroll: false,
                    },
                )
            }
            "freeze" => {
                let id = require_nonempty_str(args, "id", "admin_tokens freeze")?;
                let res = self.admin.freeze_token(id);
                let detail = match &res {
                    Ok((view, kicked)) => {
                        json!({ "name": view.name, "kicked": kicked, "status": view.status.to_string() })
                    }
                    Err(_) => json!({}),
                };
                self.audit_mutation("token.freeze", Some(id.to_string()), detail, &res);
                let (view, kicked) = res?;
                Ok(format!(
                    "Frozen token {} (name={}, status={}, kicked_connections={kicked}).",
                    view.id, view.name, view.status
                ))
            }
            "unfreeze" => {
                let id = require_nonempty_str(args, "id", "admin_tokens unfreeze")?;
                let res = self.admin.unfreeze_token(id);
                let detail = match &res {
                    Ok(view) => json!({ "name": view.name, "status": view.status.to_string() }),
                    Err(_) => json!({}),
                };
                self.audit_mutation("token.unfreeze", Some(id.to_string()), detail, &res);
                let view = res?;
                Ok(format!(
                    "Unfrozen token {} (name={}, status={}).",
                    view.id, view.name, view.status
                ))
            }
            "revoke" => {
                let id = require_nonempty_str(args, "id", "admin_tokens revoke")?;
                let res = self.admin.revoke_token(id);
                let detail = match &res {
                    Ok((view, kicked)) => {
                        json!({ "name": view.name, "kicked": kicked, "status": view.status.to_string() })
                    }
                    Err(_) => json!({}),
                };
                self.audit_mutation("token.revoke", Some(id.to_string()), detail, &res);
                let (view, kicked) = res?;
                Ok(format!(
                    "Revoked token {} (name={}, status={}, kicked_connections={kicked}).",
                    view.id, view.name, view.status
                ))
            }
            other => bail!(
                "unknown admin_tokens action `{other}`; expected 'list', 'create', 'freeze', 'unfreeze', or 'revoke'"
            ),
        }
    }

    async fn exec_ask_human(&self, args: &Value) -> Result<String> {
        let question = require_nonempty_str(args, "question", "ask_human")?;
        let options_val = args
            .get("options")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("ask_human requires non-empty 'options' array"))?;
        let options: Vec<String> = options_val
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if options.is_empty() || options.len() > 8 {
            bail!("ask_human requires 1..=8 non-empty string options");
        }
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(120)
            .clamp(5, 3600);
        let target = match args.get("chat_id").and_then(Value::as_i64) {
            Some(chat_id) => crate::telegram::Target::Chat {
                chat_id,
                thread_id: None,
            },
            None => crate::telegram::Target::ApprovalAdmins,
        };
        let hub = self
            .admin
            .telegram_hub()
            .ok_or_else(|| anyhow!("Telegram bridge is not active on this server"))?;
        let opt_refs: Vec<&str> = options.iter().map(String::as_str).collect();
        let ans = hub
            .ask(
                target,
                question,
                &opt_refs,
                Duration::from_secs(timeout_secs),
            )
            .await
            .map_err(|e| anyhow!("{e}"))?;
        Ok(serde_json::to_string(&ans)?)
    }

    fn exec_admin_connections(&self, args: &Value) -> Result<String> {
        let action = normalized_action(args)?;
        match action.as_str() {
            "list" => {
                let conns = self.admin.list_connections();
                Ok(serde_json::to_string_pretty(&conns)?)
            }
            "disconnect" => {
                let conn_id = args.get("conn_id").and_then(Value::as_u64).ok_or_else(|| {
                    anyhow!("admin_connections disconnect requires integer 'conn_id'")
                })?;
                let res = if self.admin.disconnect_connection(conn_id) {
                    Ok(format!("Disconnected connection {conn_id}."))
                } else {
                    Err(anyhow!("connection {conn_id} not found"))
                };
                self.audit_mutation(
                    "conn.disconnect",
                    Some(format!("conn:{conn_id}")),
                    json!({ "conn_id": conn_id }),
                    &res,
                );
                res
            }
            other => {
                bail!("unknown admin_connections action `{other}`; expected 'list' or 'disconnect'")
            }
        }
    }

    fn get_or_mint_internal_ctl_token(&self) -> Result<String> {
        let mut guard = self
            .internal_ctl_token
            .lock()
            .expect("internal_ctl_token lock poisoned");
        if let Some(ref tok) = *guard {
            return Ok(tok.clone());
        }
        let tok = self.admin.tokens.register_internal_ctl_token()?;
        *guard = Some(tok.clone());
        Ok(tok)
    }

    async fn exec_fleet(&self, args: &Value) -> Result<String> {
        let action = normalized_action(args)?;
        let token = self.get_or_mint_internal_ctl_token()?;
        let target = FleetClientTarget {
            server: loopback_dial_addr(
                self.admin
                    .fleet
                    .internal_fleet_addr
                    .get()
                    .unwrap_or(&self.cfg.fleet_addr),
            ),
            token: Some(token),
            tls: self.cfg.fleet_tls.clone(),
        };

        match action.as_str() {
            "list" => {
                let selector = optional_nonempty_str(args, "selector");
                let snap = fetch_fleet_list(&target, selector).await?;
                Ok(format_fleet_list(&snap, selector))
            }
            "exec" => {
                let selector = require_nonempty_str(args, "selector", "fleet exec")?;
                let command = require_nonempty_str(args, "command", "fleet exec")?;
                let cwd = optional_nonempty_str(args, "cwd");
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(30_000)
                    .clamp(100, 300_000);
                let parallel = args
                    .get("parallel")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(64)
                    .clamp(1, 128);
                let (report, _) =
                    call_fleet_exec(&target, selector, command, cwd, timeout_ms, parallel).await?;
                Ok(format_untrusted_worker_report(&report))
            }
            "tool" => {
                let selector = require_nonempty_str(args, "selector", "fleet tool")?;
                let tool_name = require_nonempty_str(args, "tool_name", "fleet tool")?;
                let tool_args = args.get("tool_args").cloned().unwrap_or_else(|| json!({}));
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(30_000)
                    .clamp(100, 300_000);
                let parallel = args
                    .get("parallel")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(64)
                    .clamp(1, 128);
                let (report, _) = call_fleet_tool(
                    &target, selector, tool_name, tool_args, timeout_ms, parallel,
                )
                .await?;
                Ok(format_untrusted_worker_report(&report))
            }
            "prompt" => {
                let selector = require_nonempty_str(args, "selector", "fleet prompt")?;
                let prompt = require_nonempty_str(args, "prompt", "fleet prompt")?;
                let backend = optional_nonempty_str(args, "backend");
                let model = optional_nonempty_str(args, "model");
                let reasoning = optional_nonempty_str(args, "reasoning");
                let timeout_secs = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .map(|ms| ms.div_ceil(1000).max(1))
                    .unwrap_or(1800);
                call_fleet_prompt(
                    &target,
                    selector,
                    prompt,
                    backend,
                    model,
                    reasoning,
                    timeout_secs,
                    30,
                    None,
                )
                .await
            }
            other => bail!(
                "unknown fleet action `{other}`; expected 'list', 'exec', 'tool', or 'prompt'"
            ),
        }
    }

    async fn apply_model(
        &self,
        rpc: &RpcClient,
        session_id: &str,
        backend: BackendPreset,
        requested: &str,
    ) -> Result<()> {
        let (config_id, resolved_id, unchanged) = {
            let st = self
                .status_state
                .lock()
                .expect("status_state lock poisoned");
            let resolved = resolve_live_id(requested, &st.models.available);
            if !st.models.available.is_empty()
                && !st.models.available.iter().any(|m| m.id == resolved)
            {
                bail!("unknown model `{requested}`");
            }
            let unchanged = st.models.current_model.as_deref() == Some(resolved.as_str());
            (st.models.config_id.clone(), resolved, unchanged)
        };
        if unchanged {
            return Ok(());
        }

        let res = match config_id {
            Some(cid) => {
                let first = rpc
                    .request(
                        "session/set_config_option",
                        set_config_option_params(session_id, &cid, &resolved_id),
                    )
                    .await;
                match first {
                    Ok(v) => v,
                    Err(err) if is_method_not_found_error(&err) => {
                        rpc.request(
                            "session/set_model",
                            set_model_params(session_id, &resolved_id),
                        )
                        .await?
                    }
                    Err(err) => return Err(err),
                }
            }
            None => {
                let first = rpc
                    .request(
                        "session/set_model",
                        set_model_params(session_id, &resolved_id),
                    )
                    .await;
                match first {
                    Ok(v) => v,
                    Err(err) if is_method_not_found_error(&err) => {
                        rpc.request(
                            "session/set_config_option",
                            set_config_option_params(session_id, "model", &resolved_id),
                        )
                        .await?
                    }
                    Err(err) => return Err(err),
                }
            }
        };

        let updated = parse_session_models(&res);
        let merged_available = merge_available_for_backend(&updated.available, backend);
        {
            let mut st = self
                .status_state
                .lock()
                .expect("status_state lock poisoned");
            st.models.apply_update(updated, merged_available);
            st.models.current_model = Some(resolved_id);
        }
        self.emit(json!({
            "kind": "config_updated",
            "status": self.status(),
        }));
        Ok(())
    }

    async fn apply_reasoning(
        &self,
        rpc: &RpcClient,
        session_id: &str,
        requested: &str,
    ) -> Result<()> {
        let (config_id, resolved_id, unchanged) = {
            let st = self
                .status_state
                .lock()
                .expect("status_state lock poisoned");
            if requested.trim().eq_ignore_ascii_case("default")
                && !st
                    .models
                    .available_reasoning
                    .iter()
                    .any(|m| m.id.eq_ignore_ascii_case("default"))
            {
                return Ok(());
            }
            let Some(cid) = st.models.reasoning_config_id.clone() else {
                bail!("this backend/model does not expose a reasoning/effort config option");
            };
            let resolved = resolve_reasoning_id(requested, &st.models.available_reasoning);
            if !st.models.available_reasoning.is_empty()
                && !st
                    .models
                    .available_reasoning
                    .iter()
                    .any(|m| m.id == resolved)
            {
                bail!("unknown reasoning level `{requested}`");
            }
            let unchanged = st.models.current_reasoning.as_deref() == Some(resolved.as_str());
            (cid, resolved, unchanged)
        };
        if unchanged {
            return Ok(());
        }

        let res = rpc
            .request(
                "session/set_config_option",
                set_config_option_params(session_id, &config_id, &resolved_id),
            )
            .await?;

        let updated = parse_session_models(&res);
        {
            let mut st = self
                .status_state
                .lock()
                .expect("status_state lock poisoned");
            let merged_available = merge_available_for_backend(&updated.available, st.backend);
            st.models.apply_update(updated, merged_available);
            st.models.current_reasoning = Some(resolved_id);
        }
        self.emit(json!({
            "kind": "config_updated",
            "status": self.status(),
        }));
        Ok(())
    }
}

fn merge_available_for_backend(
    available: &[ModelInfo],
    backend: BackendPreset,
) -> Option<Vec<ModelInfo>> {
    if available.is_empty() {
        return None;
    }
    Some(if backend == BackendPreset::Custom {
        available.to_vec()
    } else {
        crate::backends::merge_models(available.to_vec(), backend)
    })
}

async fn cleanup_failed_spawn(child: &mut Child, mut tasks: Vec<JoinHandle<()>>) {
    for task in tasks.drain(..) {
        task.abort();
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn push_ring_event(buf: &mut VecDeque<AdminAgentEvent>, ev: AdminAgentEvent) {
    if buf.len() >= EVENT_RING_CAPACITY {
        buf.pop_front();
    }
    buf.push_back(ev);
}

fn startup_timeout(program: &str) -> Duration {
    if let Ok(raw) = std::env::var("MINI_HARNESS_STARTUP_TIMEOUT_SECS")
        && let Ok(secs) = raw.trim().parse::<u64>()
        && secs > 0
    {
        return Duration::from_secs(secs);
    }
    let default_secs = if matches!(program, "npx" | "bunx") {
        45
    } else {
        20
    };
    Duration::from_secs(default_secs)
}

fn loopback_dial_addr(raw: &str) -> String {
    let norm = normalize_fleet_server_addr(raw);
    if let Some(port) = norm.strip_prefix("0.0.0.0:") {
        return format!("127.0.0.1:{port}");
    }
    if let Some(port) = norm.strip_prefix("[::]:") {
        return format!("[::1]:{port}");
    }
    norm
}

/// True for any non-read-only `admin_tokens` call (create/freeze/unfreeze/revoke/unknown).
fn is_token_mutation(name: &str, args: &Value) -> bool {
    name == "admin_tokens" && !is_admin_tool_read_only(name, args)
}

fn normalized_action(args: &Value) -> Result<String> {
    match args.get("action") {
        None | Some(Value::Null) => Ok("list".to_string()),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok("list".to_string())
            } else {
                Ok(trimmed.to_ascii_lowercase())
            }
        }
        Some(_) => bail!("'action' must be a string"),
    }
}

fn optional_nonempty_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn require_nonempty_str<'a>(args: &'a Value, key: &str, ctx: &str) -> Result<&'a str> {
    optional_nonempty_str(args, key).with_context(|| format!("{ctx} requires non-empty '{key}'"))
}

fn summarize_admin_call(name: &str, args: &Value) -> String {
    let raw = format!("{name} {args}");
    let mut chars = raw.chars();
    let head: String = chars.by_ref().take(180).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

fn format_fleet_list(snap: &FleetListSnapshot, selector: Option<&str>) -> String {
    let mut lines = Vec::new();
    if snap.workers.is_empty() {
        if selector.is_some() {
            lines.push("No workers matched.".to_string());
        } else {
            lines.push("No workers connected.".to_string());
        }
    } else {
        for w in &snap.workers {
            let tags = if w.tags.is_empty() {
                "-".to_string()
            } else {
                w.tags.join(",")
            };
            lines.push(format!(
                "{} ({}/{}) tags={} perm={} cwd={} status={} tasks={}/{}",
                w.id, w.os, w.arch, tags, w.permission, w.cwd, w.status, w.active_tasks, w.inflight
            ));
        }
    }
    lines.push(format!("ACP: {}/{}", snap.acp_active, snap.acp_max));
    lines.join("\n")
}

fn selected_response(option_id: &str) -> Value {
    json!({
        "outcome": {
            "outcome": "selected",
            "optionId": option_id
        }
    })
}

fn allow_permission_response(options: &[PermissionOption]) -> Value {
    if let Some(opt) = options
        .iter()
        .find(|o| o.kind == "allow_once" || o.kind == "allow_always")
        .or_else(|| options.iter().find(|o| o.kind.starts_with("allow")))
        .or_else(|| options.first())
    {
        selected_response(&opt.option_id)
    } else {
        json!({ "outcome": { "outcome": "cancelled" } })
    }
}

fn reject_permission_response(options: &[PermissionOption]) -> Value {
    if let Some(opt) = options
        .iter()
        .find(|o| o.kind == "reject_always")
        .or_else(|| options.iter().find(|o| o.kind == "reject_once"))
        .or_else(|| options.iter().find(|o| o.kind.starts_with("reject")))
    {
        selected_response(&opt.option_id)
    } else {
        json!({ "outcome": { "outcome": "cancelled" } })
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    &s[..idx]
}

/// G11 (neon review): worker-sourced `fleet exec`/`fleet tool` output is untrusted LLM
/// input. The banner and size cap are applied here — at the LLM boundary — so raw
/// `fleet/tool` ctl RPC results stay untouched for programmatic callers, and exec output
/// is covered too (it previously kept no marker).
fn format_untrusted_worker_report(report: &str) -> String {
    format!(
        "[untrusted worker output]\n{}",
        truncate_utf8_bytes(report, ADMIN_AGENT_WORKER_OUTPUT_MAX_BYTES)
    )
}

fn is_method_not_found_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    msg.contains("RPC error -32601:") || msg.contains("RPC error -32002:")
}

fn normalize_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn resolve_live_id(requested: &str, available: &[ModelInfo]) -> String {
    let trimmed = requested.trim();
    if available.is_empty() {
        return trimmed.to_string();
    }
    if let Some(m) = available
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(trimmed))
    {
        return m.id.clone();
    }
    let req_norm = normalize_key(trimmed);
    if !req_norm.is_empty()
        && let Some(m) = available
            .iter()
            .find(|m| normalize_key(&m.name) == req_norm || normalize_key(&m.id) == req_norm)
    {
        return m.id.clone();
    }
    trimmed.to_string()
}

fn resolve_reasoning_id(requested: &str, available: &[ModelInfo]) -> String {
    let trimmed = requested.trim();
    let req_norm = normalize_key(trimmed);
    let alias_target = match req_norm.as_str() {
        "extra" | "extrahigh" => Some("xhigh"),
        "med" => Some("medium"),
        "min" => Some("low"),
        _ => None,
    };
    if available.is_empty() {
        return alias_target.unwrap_or(trimmed).to_string();
    }
    if let Some(m) = available
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(trimmed))
    {
        return m.id.clone();
    }
    if !req_norm.is_empty() {
        if let Some(m) = available
            .iter()
            .find(|m| normalize_key(&m.name) == req_norm || normalize_key(&m.id) == req_norm)
        {
            return m.id.clone();
        }
        if let Some(alias) = alias_target
            && let Some(m) = available.iter().find(|m| m.id.eq_ignore_ascii_case(alias))
        {
            return m.id.clone();
        }
    }
    trimmed.to_string()
}

#[cfg(test)]
mod audit_tests {
    use super::*;
    use crate::fleet::audit::AuditQuery;
    use crate::fleet::proto::FleetServerConfig;
    use crate::fleet::server::FleetState;

    #[test]
    fn untrusted_worker_report_is_bannered_and_capped_g11() {
        // Short output keeps its content, prefixed with the untrusted banner.
        let out = format_untrusted_worker_report("hello\nworld");
        assert!(out.starts_with("[untrusted worker output]\n"), "{out}");
        assert!(out.contains("hello\nworld"));

        // Oversized output is truncated on a char boundary under the cap.
        let big = "x".repeat(ADMIN_AGENT_WORKER_OUTPUT_MAX_BYTES + 100);
        let capped = format_untrusted_worker_report(&big);
        assert_eq!(
            capped.len(),
            "[untrusted worker output]\n".len() + ADMIN_AGENT_WORKER_OUTPUT_MAX_BYTES
        );

        // Multi-byte characters are never split.
        let unicode = "é".repeat(ADMIN_AGENT_WORKER_OUTPUT_MAX_BYTES);
        let capped_unicode = format_untrusted_worker_report(&unicode);
        let body = capped_unicode
            .strip_prefix("[untrusted worker output]\n")
            .unwrap();
        assert!(body.chars().all(|c| c == 'é'));
    }

    fn agent(autoapprove: bool) -> (Arc<FleetState>, Arc<AdminAgent>) {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let agent = AdminAgent::new(
            state.admin_core(),
            AdminAgentConfig {
                default_backend: BackendPreset::Custom,
                custom_cmd: Some("cat".to_string()),
                fleet_addr: "127.0.0.1:1".to_string(),
                fleet_tls: None,
                autoapprove,
                ..AdminAgentConfig::default()
            },
        );
        (state, agent)
    }

    fn principal(level: AdminLevel) -> AdminPrincipal {
        AdminPrincipal {
            level,
            token_id: format!("tk_{level}"),
            token_name: format!("{level}-user"),
        }
    }

    fn set_principal(agent: &AdminAgent, level: AdminLevel) {
        *agent.active_principal.lock().unwrap() = Some(principal(level));
    }

    async fn wait_pending(agent: &AdminAgent) -> String {
        loop {
            let id = agent
                .pending_approvals
                .lock()
                .unwrap()
                .keys()
                .next()
                .cloned();
            if let Some(id) = id {
                return id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Runs a tool call and resolves its approval as an admin-level approver.
    async fn call_approved(agent: &Arc<AdminAgent>, name: &str, args: Value) -> Value {
        let a2 = Arc::clone(agent);
        let params = json!({ "name": name, "arguments": args });
        let run = tokio::spawn(async move { a2.handle_admin_tool_call(&params).await.unwrap() });
        let req_id = wait_pending(agent).await;
        assert_eq!(
            agent.approve(&req_id, true, &principal(AdminLevel::Admin)),
            ApproveOutcome::Resolved
        );
        run.await.unwrap()
    }

    fn records(state: &FleetState, prefix: &str) -> Vec<crate::fleet::audit::AuditRecord> {
        state.audit.recent(&AuditQuery {
            action_prefix: Some(prefix.to_string()),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn agent_mutations_are_audited_without_secrets() {
        let (state, agent) = agent(true);
        set_principal(&agent, AdminLevel::Admin);

        // No operator UI is connected: create fails, token is auto-revoked, secret never logged.
        // Token mutations need approval even with autoapprove on.
        let out = call_approved(
            &agent,
            "admin_tokens",
            json!({ "action": "create", "name": "box", "role": "worker", "ttl_secs": 3600 }),
        )
        .await;
        assert_eq!(out["isError"], true);
        let create = records(&state, "token.create");
        assert_eq!(create.len(), 1);
        assert_eq!(create[0].actor.role.as_deref(), Some("admin_agent"));
        assert_eq!(
            create[0].actor.token_id.as_deref(),
            Some("internal:admin-agent")
        );
        assert_eq!(create[0].detail["name"], "box");
        assert_eq!(create[0].detail["on_behalf_of"]["level"], "admin");
        assert_eq!(create[0].detail["on_behalf_of"]["token_id"], "tk_admin");
        assert!(
            create[0]
                .target
                .as_deref()
                .is_some_and(|t| t.starts_with("tk_")),
            "{:?}",
            create[0]
        );
        assert_eq!(create[0].outcome, AuditOutcome::Error);
        assert!(!serde_json::to_string(&create).unwrap().contains("mht_"));

        let out = call_approved(
            &agent,
            "admin_tokens",
            json!({ "action": "freeze", "id": "tok_missing" }),
        )
        .await;
        assert_eq!(out["isError"], true);
        let freeze = records(&state, "token.freeze");
        assert_eq!(freeze.len(), 1);
        assert_eq!(freeze[0].target.as_deref(), Some("tok_missing"));
        assert_eq!(freeze[0].outcome, AuditOutcome::Error);

        // G11: even with autoapprove on, a mutating call (disconnect) needs approval.
        let out = call_approved(
            &agent,
            "admin_connections",
            json!({ "action": "disconnect", "conn_id": 4242 }),
        )
        .await;
        assert_eq!(out["isError"], true);
        let disc = records(&state, "conn.disconnect");
        assert_eq!(disc.len(), 1);
        assert_eq!(disc[0].target.as_deref(), Some("conn:4242"));
    }

    #[tokio::test]
    async fn approval_decisions_are_audited_with_summary() {
        let (state, agent) = agent(false);
        let a2 = Arc::clone(&agent);
        let run = tokio::spawn(async move {
            a2.handle_admin_tool_call(&json!({
                "name": "admin_connections",
                "arguments": { "action": "disconnect", "conn_id": 1 }
            }))
            .await
            .unwrap()
        });
        let req_id = loop {
            let id = agent
                .pending_approvals
                .lock()
                .unwrap()
                .keys()
                .next()
                .cloned();
            if let Some(id) = id {
                break id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(
            agent.approve(&req_id, false, &principal(AdminLevel::Operator)),
            ApproveOutcome::Resolved
        );
        let out = run.await.unwrap();
        assert_eq!(out["isError"], true);

        let recs = records(&state, "admin_agent.approval");
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].outcome, AuditOutcome::Denied);
        assert_eq!(recs[0].detail["tool"], "admin_connections");
        assert_eq!(recs[0].detail["allowed"], false);
        assert_eq!(recs[0].detail["timed_out"], false);
        assert_eq!(recs[0].detail["cancelled"], false);
        assert_eq!(recs[0].detail["req_id"], req_id.as_str());
        assert!(
            recs[0].detail["summary"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert!(records(&state, "conn.disconnect").is_empty());
    }

    #[tokio::test]
    async fn approval_cancelled_by_reset_is_audited_as_cancelled() {
        let (state, agent) = agent(false);
        let a2 = Arc::clone(&agent);
        let run = tokio::spawn(async move {
            a2.handle_admin_tool_call(&json!({
                "name": "admin_connections",
                "arguments": { "action": "disconnect", "conn_id": 1 }
            }))
            .await
            .unwrap()
        });
        let req_id = loop {
            let id = agent
                .pending_approvals
                .lock()
                .unwrap()
                .keys()
                .next()
                .cloned();
            if let Some(id) = id {
                break id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        agent.reject_all_pending_approvals(false);
        let out = run.await.unwrap();
        assert_eq!(out["isError"], true);
        let recs = records(&state, "admin_agent.approval");
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].detail["cancelled"], true);
        assert_eq!(recs[0].detail["allowed"], false);
        assert_eq!(recs[0].detail["req_id"], req_id.as_str());
        assert_eq!(recs[0].error.as_deref(), Some("cancelled (agent reset)"));
    }

    #[tokio::test]
    async fn operator_prompt_cannot_mutate_tokens() {
        let (state, agent) = agent(true);
        set_principal(&agent, AdminLevel::Operator);
        for args in [
            json!({
                "action": "create",
                "name": "x",
                "role": "ctl",
                "ttl_secs": 3600,
                "scope": { "actions": ["list"] }
            }),
            json!({ "action": "freeze", "id": "tk_1" }),
            json!({ "action": "unfreeze", "id": "tk_1" }),
            json!({ "action": "revoke", "id": "tk_1" }),
        ] {
            let out = agent
                .handle_admin_tool_call(&json!({ "name": "admin_tokens", "arguments": args }))
                .await
                .unwrap();
            assert_eq!(out["isError"], true, "{args}");
            assert!(
                out["output"].as_str().unwrap().contains("admin-level"),
                "{out}"
            );
        }
        assert!(agent.pending_approvals.lock().unwrap().is_empty());
        assert!(state.admin_core().list_tokens().is_empty());
        let refused = records(&state, "admin_agent.refused");
        assert_eq!(refused.len(), 4);
        assert_eq!(refused[0].detail["on_behalf_of"]["level"], "operator");
        // Read-only list stays allowed.
        let out = agent
            .handle_admin_tool_call(
                &json!({ "name": "admin_tokens", "arguments": { "action": "list" } }),
            )
            .await
            .unwrap();
        assert_eq!(out["isError"], false);
    }

    #[tokio::test]
    async fn admin_prompt_token_mutation_needs_admin_approver() {
        let (state, agent) = agent(true);
        let core = state.admin_core();
        let created = core
            .create_token_with("w", Role::Worker, CreateTokenOpts::default())
            .unwrap();
        set_principal(&agent, AdminLevel::Admin);

        let a2 = Arc::clone(&agent);
        let id = created.view.id.clone();
        let run = tokio::spawn(async move {
            a2.handle_admin_tool_call(&json!({
                "name": "admin_tokens",
                "arguments": { "action": "freeze", "id": id }
            }))
            .await
            .unwrap()
        });
        let req_id = wait_pending(&agent).await;
        let view = agent.status().pending_approvals.remove(0);
        assert_eq!(view.required_level, AdminLevel::Admin);

        // Operator approver is refused and the entry stays pending.
        assert_eq!(
            agent.approve(&req_id, true, &principal(AdminLevel::Operator)),
            ApproveOutcome::Forbidden {
                required: AdminLevel::Admin
            }
        );
        assert_eq!(agent.status().pending_approvals.len(), 1);
        assert_eq!(
            agent.approve(&req_id, true, &principal(AdminLevel::Viewer)),
            ApproveOutcome::Forbidden {
                required: AdminLevel::Admin
            }
        );

        assert_eq!(
            agent.approve(&req_id, true, &principal(AdminLevel::Admin)),
            ApproveOutcome::Resolved
        );
        let out = run.await.unwrap();
        assert_eq!(out["isError"], false, "{out}");
        let tok = core
            .list_tokens()
            .into_iter()
            .find(|t| t.id == created.view.id)
            .unwrap();
        assert_eq!(tok.status, crate::fleet::tokens::TokenStatus::Frozen);
        assert_eq!(
            records(&state, "token.freeze")[0].detail["on_behalf_of"]["token_name"],
            "admin-user"
        );
    }

    #[tokio::test]
    async fn operator_can_approve_non_token_tools() {
        let (_state, agent) = agent(false);
        set_principal(&agent, AdminLevel::Operator);
        let a2 = Arc::clone(&agent);
        let run = tokio::spawn(async move {
            a2.handle_admin_tool_call(&json!({
                "name": "admin_connections",
                "arguments": { "action": "disconnect", "conn_id": 1 }
            }))
            .await
            .unwrap()
        });
        let req_id = wait_pending(&agent).await;
        assert_eq!(
            agent.status().pending_approvals[0].required_level,
            AdminLevel::Operator
        );
        assert_eq!(
            agent.approve(&req_id, true, &principal(AdminLevel::Operator)),
            ApproveOutcome::Resolved
        );
        run.await.unwrap();
    }

    #[tokio::test]
    async fn agent_never_touches_admin_panel_tokens() {
        let (state, agent) = agent(true);
        let core = state.admin_core();
        let panel = core
            .create_token_with(
                "panel",
                Role::Admin,
                CreateTokenOpts {
                    admin_level: Some(AdminLevel::Operator),
                    ..Default::default()
                },
            )
            .unwrap();
        set_principal(&agent, AdminLevel::Admin);
        for action in ["freeze", "unfreeze", "revoke"] {
            let out = agent
                .handle_admin_tool_call(&json!({
                    "name": "admin_tokens",
                    "arguments": { "action": action, "id": panel.view.id }
                }))
                .await
                .unwrap();
            assert_eq!(out["isError"], true, "{action}");
            assert!(out["output"].as_str().unwrap().contains("admin-panel"));
        }
        assert!(agent.pending_approvals.lock().unwrap().is_empty());
        let tok = core
            .list_tokens()
            .into_iter()
            .find(|t| t.id == panel.view.id)
            .unwrap();
        assert_eq!(tok.status, crate::fleet::tokens::TokenStatus::Active);
    }

    #[tokio::test]
    async fn g1_secret_only_delivered_to_admin_subscribers_never_viewer_or_operator() {
        let (state, agent) = agent(false);
        set_principal(&agent, AdminLevel::Admin);

        let (_vr, mut viewer_rx) = agent.subscribe_for(AdminLevel::Viewer, None);
        let (_or, mut operator_rx) = agent.subscribe_for(AdminLevel::Operator, None);
        let (_ar, mut admin_rx) = agent.subscribe_for(AdminLevel::Admin, None);
        // Default subscribe() must also be fail-safe (Viewer).
        let (_dr, mut default_rx) = agent.subscribe(None);

        let out = call_approved(
            &agent,
            "admin_tokens",
            json!({ "action": "create", "name": "scoped-w", "role": "worker", "ttl_secs": 3600 }),
        )
        .await;
        assert_eq!(out["isError"], false, "{out}");

        let mut admin_secret_ev = None;
        while let Ok(ev) = admin_rx.try_recv() {
            if ev.payload["kind"] == "token_secret" {
                admin_secret_ev = Some(ev);
                break;
            }
        }
        let admin_ev = admin_secret_ev.expect("admin must receive token_secret");
        let secret = admin_ev.payload["secret"].as_str().unwrap();
        assert!(secret.starts_with("mht_"));

        for (label, rx) in [
            ("viewer", &mut viewer_rx),
            ("operator", &mut operator_rx),
            ("default", &mut default_rx),
        ] {
            let mut found = None;
            while let Ok(ev) = rx.try_recv() {
                if ev.payload["kind"] == "token_secret" {
                    found = Some(ev);
                    break;
                }
            }
            let ev = found.unwrap_or_else(|| panic!("{label} must receive redacted event"));
            assert_eq!(ev.id, admin_ev.id);
            assert_eq!(ev.payload["redacted"], true);
            assert!(ev.payload.get("secret").is_none());
            let raw = serde_json::to_string(&ev).unwrap();
            assert!(
                !raw.contains("mht_"),
                "{label} received plaintext secret: {raw}"
            );
        }
        assert!(
            state
                .admin_core()
                .list_tokens()
                .iter()
                .any(|t| t.name == "scoped-w"
                    && t.status == crate::fleet::tokens::TokenStatus::Active)
        );
    }

    #[tokio::test]
    async fn g1_viewer_and_operator_only_subscribers_cause_auto_revoke() {
        let (state, agent) = agent(false);
        set_principal(&agent, AdminLevel::Admin);

        let (_vr, mut viewer_rx) = agent.subscribe_for(AdminLevel::Viewer, None);
        let (_or, mut operator_rx) = agent.subscribe_for(AdminLevel::Operator, None);

        let out = call_approved(
            &agent,
            "admin_tokens",
            json!({ "action": "create", "name": "no-admin-sub", "role": "worker", "ttl_secs": 3600 }),
        )
        .await;
        assert_eq!(out["isError"], true, "{out}");
        assert!(
            out["output"]
                .as_str()
                .unwrap()
                .contains("automatically revoked")
        );

        for (label, rx) in [("viewer", &mut viewer_rx), ("operator", &mut operator_rx)] {
            while let Ok(ev) = rx.try_recv() {
                let raw = serde_json::to_string(&ev).unwrap();
                assert!(
                    !raw.contains("mht_"),
                    "{label} must never see secret: {raw}"
                );
                if ev.payload["kind"] == "token_secret" {
                    assert_eq!(ev.payload["redacted"], true);
                    assert!(ev.payload.get("secret").is_none());
                }
            }
        }

        let tok = state
            .admin_core()
            .list_tokens()
            .into_iter()
            .find(|t| t.name == "no-admin-sub")
            .expect("expected auto-revoked token record");
        assert_eq!(tok.status, crate::fleet::tokens::TokenStatus::Revoked);
    }

    #[tokio::test]
    async fn g16_agent_cannot_create_never_expiring_or_unscoped_tokens() {
        let (state, agent) = agent(true);
        set_principal(&agent, AdminLevel::Admin);
        let (_ar, _admin_rx) = agent.subscribe_for(AdminLevel::Admin, None);

        let refused_cases = [
            // Missing ttl_secs
            json!({ "action": "create", "name": "forever", "role": "worker" }),
            // Null ttl_secs
            json!({ "action": "create", "name": "forever-null", "role": "worker", "ttl_secs": null }),
            // ttl_secs > 30 days
            json!({ "action": "create", "name": "too-long", "role": "worker", "ttl_secs": AGENT_MAX_TOKEN_TTL_SECS + 1 }),
            // ttl_secs < 60
            json!({ "action": "create", "name": "too-short", "role": "worker", "ttl_secs": 59 }),
            // debug_unlimited: true
            json!({ "action": "create", "name": "dbg", "role": "worker", "ttl_secs": 3600, "debug_unlimited": true }),
            // ctl without scope
            json!({ "action": "create", "name": "unscoped-ctl", "role": "ctl", "ttl_secs": 3600 }),
            // ctl with empty scope.actions
            json!({ "action": "create", "name": "empty-actions", "role": "ctl", "ttl_secs": 3600, "scope": { "actions": [] } }),
            // ctl with workers only and no actions
            json!({ "action": "create", "name": "workers-only", "role": "ctl", "ttl_secs": 3600, "scope": { "workers": ["w-1"] } }),
            // max_uses null / 0 / > 100
            json!({ "action": "create", "name": "unlim-uses-null", "role": "worker", "ttl_secs": 3600, "max_uses": null }),
            json!({ "action": "create", "name": "unlim-uses-zero", "role": "worker", "ttl_secs": 3600, "max_uses": 0 }),
            json!({ "action": "create", "name": "too-many-uses", "role": "worker", "ttl_secs": 3600, "max_uses": 101 }),
        ];

        for args in &refused_cases {
            let out = agent
                .handle_admin_tool_call(&json!({ "name": "admin_tokens", "arguments": args }))
                .await
                .unwrap();
            assert_eq!(out["isError"], true, "expected refusal for {args}");
        }
        assert!(agent.pending_approvals.lock().unwrap().is_empty());
        assert!(state.admin_core().list_tokens().is_empty());
        assert_eq!(
            records(&state, "admin_agent.refused").len(),
            refused_cases.len()
        );

        // Valid scoped ctl token with finite ttl_secs succeeds once Admin approves.
        let ok_out = call_approved(
            &agent,
            "admin_tokens",
            json!({
                "action": "create",
                "name": "scoped-ctl",
                "role": "ctl",
                "ttl_secs": 3600,
                "scope": { "actions": ["list"] }
            }),
        )
        .await;
        assert_eq!(ok_out["isError"], false, "{ok_out}");
        let tok = state
            .admin_core()
            .list_tokens()
            .into_iter()
            .find(|t| t.name == "scoped-ctl")
            .expect("expected created scoped ctl token");
        assert!(tok.expires_at.is_some());
        assert_eq!(
            tok.scope.as_ref().map(|s| s.actions.clone()),
            Some(vec!["list".to_string()])
        );
    }
}
