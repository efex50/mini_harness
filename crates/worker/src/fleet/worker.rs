#[cfg(feature = "acp")]
use std::collections::HashSet;
use std::collections::{HashMap, VecDeque};
#[cfg(feature = "acp")]
use std::io::{BufRead, BufReader as StdBufReader};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::BufReader;
#[cfg(all(unix, feature = "shell-pty"))]
use tokio::sync::oneshot;
use tokio::sync::{Mutex, Notify, RwLock, Semaphore, mpsc, watch};

#[cfg(feature = "acp")]
use crate::acp::AcpSession;
#[cfg(feature = "acp")]
use crate::acp::callbacks::{CallbackHandler, HarnessEvent, PendingPermission, PermissionDecision};
#[cfg(feature = "acp")]
use crate::acp::types::{PermissionOption, SessionModels};
#[cfg(feature = "acp")]
use crate::config::{BackendPreset, HarnessConfig, parse_backend_name};
use crate::fleet::health::{self, WorkerHealth};
use crate::fleet::hints::with_hint;
use crate::fleet::identity::{
    WORKER_CREDENTIAL_VERSION, WorkerCredentialFile, default_worker_identity_path,
    generate_ed25519_keypair, load_credential_file, pubkey_fingerprint_from_b64,
    save_credential_file, sign_auth_challenge,
};
use crate::fleet::proto::PortAllowlist;
use crate::fleet::proto::{
    APPROVAL_MAX_TIMEOUT_SECS, APPROVAL_MIN_TIMEOUT_SECS, APPROVAL_SUMMARY_MAX_CHARS,
    APPROVAL_TITLE_MAX_CHARS, AuthChallenge, AuthResponse, CancelTaskParams, ControlAction,
    ControlParams, ERR_DENIED, ERR_INVALID_PARAMS, ERR_METHOD_NOT_FOUND, ERR_TARGET_EXISTS,
    ERR_WORKER_BUSY, EXEC_CHUNK_BYTES, EXEC_DEFAULT_MAX_BYTES, EXEC_HARD_MAX_BYTES,
    ExecCancelParams, ExecStreamParams, FILE_CHUNK_BYTES, FILE_DOWNLOAD_MAX_BYTES,
    FILE_LIST_MAX_ENTRIES, FILE_UPLOAD_IDLE_SECS, FILE_UPLOAD_MAX_BYTES,
    FILE_UPLOADS_MAX_CONCURRENT, FLEET_PROTO_VERSION, FileListParams, FileReadParams,
    FileStatParams, FileWriteParams, FirstLine, LogLine, METHOD_STEER_TASK, METHOD_TOOL_CALL_V1,
    METHOD_TOOL_PREFLIGHT_V1, PAIR_AUTH_TRANSCRIPT_ID, PAIR_CODE_TTL_SECS, PAIR_READ_TIMEOUT_SECS,
    PROBE_SUBDIR, PairPending, PermissionRequestParams, ProbeOutcome, ProbeSubdirParams,
    ProbeSubdirResult, ShellCloseParams, ToolCallParams, WORKER_AUTH_ACTIVATE, WORKER_AUTH_ED25519,
    WORKER_AUTH_PAIR, WORKER_AUTH_ROTATE, WORKER_RESTART_EXIT_CODE, Welcome, WorkerCaps,
    WorkerConfigureParams, WorkerConfigureResult, WorkerHello, WorkerKillParams, WorkerLogsParams,
    WorkerProcess, b64_decode, b64_encode, backoff_delay, constant_time_eq, digest_hex, random_hex,
    read_line_capped, validate_upload_id, validate_worker_id,
};
#[cfg(feature = "acp")]
use crate::fleet::proto::{
    ERR_TASK_NOT_FOUND, FleetSteerMode, FleetTicket, METHOD_AGENTS, RunTaskParams,
    SESSION_HISTORY_ENTRY_MAX_CHARS, SESSION_HISTORY_FILE_MAX_BYTES, SESSION_HISTORY_MAX_BYTES,
    SESSIONS_LIST_MAX, SteerTaskParams, SteerTaskResult, TgSendParams, validate_session_id,
};
#[cfg(all(unix, feature = "shell-pty"))]
use crate::fleet::proto::{
    SHELL_CREDIT_WINDOW, SHELL_INPUT_MAX_BYTES, SHELL_REPLAY_MAX_BYTES, ShellAckParams,
    ShellAttachParams, ShellDetachParams, ShellInputParams, ShellOpenParams, ShellResizeParams,
};
#[cfg(all(unix, feature = "shell-pty"))]
use crate::fleet::pty::PtyProcess;
#[cfg(feature = "acp")]
use crate::fleet::redact::redact_secrets;
#[cfg(feature = "acp")]
use crate::history::{HistoryEntry, HistoryStore, cwd_matches};
use crate::permission::PermissionMode;
use crate::rpc::{IncomingNotification, IncomingRequest, RpcClient};
#[cfg(feature = "acp")]
use crate::tools::RemoteSubagentTarget;
#[cfg(feature = "acp")]
use crate::tools::shell::build_interactive_shell_command;
use crate::tools::shell::{ShellArgs, ShellChunk, run_shell_streaming};
#[cfg(feature = "acp")]
use crate::tools::subagent_broker::{
    EscalationBinding, EscalationContext, with_escalation_context,
};
use crate::tools::{
    GrantOrigin, ScopeAccess, ScopeGrant, ScopeGrantSpec, ScopeSet, Toolset, WorkerRule,
    WorkspaceGuard, WorkspaceSurface, workspace_tool_descriptor, workspace_tool_names,
};
use harness_core::fleet::proto::ScopeGrantRpcParams;

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub server: String,
    pub token: Option<String>,
    pub activation_token: Option<String>,
    /// Read once at startup and removed after the first successful activation.
    pub activation_token_file: Option<PathBuf>,
    pub identity_file: Option<PathBuf>,
    pub worker_name: Option<String>,
    pub rotate_key: bool,
    pub reactivate: bool,
    pub pair: bool,
    pub tls: Option<crate::tls::TlsClientOptions>,
    pub id: String,
    pub tags: Vec<String>,
    pub cwd: PathBuf,
    pub permission: PermissionMode,
    /// Accept `worker/configure` updates from the fleet server (U3).
    pub managed: bool,
    /// Local ceiling for panel-managed permission changes.
    pub max_permission: PermissionMode,
    /// Persisted managed settings JSON (0600).
    pub managed_config_file: Option<PathBuf>,
    pub allow_outside_workspace: bool,
    pub allow_tools: Option<Vec<String>>,
    pub allow_prompt: bool,
    pub max_tasks: usize,
    pub max_inflight: usize,
    /// Maximum prompt task duration in seconds (0 = unlimited; caps per-task timeout when > 0).
    pub max_task_secs: u64,
    pub approval_timeout_secs: u64,
    /// Idle TTL after which a resumed session is replaced by a checkpoint (0 disables).
    pub resume_stale_ttl_secs: u64,
    pub persist_history: bool,
    /// Accept `worker/control` (drain/undrain/shutdown/restart) from the fleet server.
    pub allow_remote_control: bool,
    /// Accept interactive PTY shells (`shell/open`, ...) from the fleet server.
    pub allow_remote_shell: bool,
    /// Allow the fleet admin to upload files into this worker's workspace (`files/write`).
    pub allow_remote_upload: bool,
    pub max_shells: usize,
    pub shell_idle_secs: u64,
    pub shell_max_secs: u64,
    /// Local policy (G14); when set, everything it does not allow is denied.
    pub policy_file: Option<PathBuf>,
    /// Trusted `<key_id>.pub` files for signed policy updates.
    pub policy_keys_dir: Option<PathBuf>,
    /// Hash-chained local audit log (default: next to the identity file).
    pub audit_log_file: Option<PathBuf>,
    /// Loopback ports the server may tunnel to (empty = port forwarding off).
    pub allow_port_forward: PortAllowlist,
    /// Local-only opt-in: desktop ports are reachable without asking the user.
    pub allow_unattended_desktop: bool,
    /// Consent prompt / indicator / notification hook.
    pub desktop_consent_cmd: Option<String>,
    /// KVKK disclosure and retention policy (JSON).
    pub kvkk_policy_file: Option<PathBuf>,
    /// Employee-viewable access log (default: next to the identity file).
    pub access_log_file: Option<PathBuf>,
    /// Persisted list of running tasks used to report interruptions after a crash/restart.
    pub running_tasks_file: Option<PathBuf>,
    /// Ed25519 public keys accepted for signed self-updates (empty = compiled-in keys).
    pub update_pubkeys: Vec<[u8; 32]>,
    /// Accept signed worker/self_update requests.
    pub allow_self_update: bool,
    /// Local ceiling for L2 scope grants. Not part of [`ManagedWorkerSettings`].
    pub max_project_escape: MaxProjectEscape,
    /// Let project (subdir) tasks use `subagent`. Local flag only.
    pub allow_task_subagents: bool,
    /// Let a project task be raised to `auto-all`. Local flag only.
    pub allow_project_auto_all: bool,
}

/// Params for worker/self_update.
#[derive(Debug, Deserialize)]
struct SelfUpdateParams {
    /// Exact signed manifest bytes, base64 encoded.
    manifest_b64: String,
    /// Ed25519 signature (base64 or 128 hex chars).
    signature: String,
    #[serde(default)]
    artifact_b64: Option<String>,
    #[serde(default)]
    artifact_path: Option<String>,
    /// Target triple override; defaults to the host target.
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    restart: bool,
}

trait WorkerLogTarget {
    fn worker_log(&self) -> &WorkerLog;
}

impl WorkerLogTarget for WorkerLog {
    fn worker_log(&self) -> &WorkerLog {
        self
    }
}

impl WorkerLogTarget for WorkerRuntime {
    fn worker_log(&self) -> &WorkerLog {
        &self.log
    }
}

macro_rules! wlog {
    ($target:expr, warn: $($arg:tt)+) => {{
        let msg = format!($($arg)+);
        eprintln!("[worker] {msg}");
        $target.worker_log().push("warn", msg);
    }};
    ($target:expr, error: $($arg:tt)+) => {{
        let msg = format!($($arg)+);
        eprintln!("[worker] {msg}");
        $target.worker_log().push("error", msg);
    }};
    ($target:expr, info: $($arg:tt)+) => {{
        let msg = format!($($arg)+);
        eprintln!("[worker] {msg}");
        $target.worker_log().push("info", msg);
    }};
    ($target:expr, $($arg:tt)+) => {{
        let msg = format!($($arg)+);
        eprintln!("[worker] {msg}");
        $target.worker_log().push("info", msg);
    }};
}

// Declared after `wlog!` so the child module can use the macro.
#[cfg(feature = "acp")]
mod escalation;
mod policy_gate;
mod scope;
use policy_gate::{LeaseState, PolicyHost};
pub use scope::MaxProjectEscape;
mod tunnel;
pub use tunnel::default_access_log_path;
use tunnel::{DesktopHost, TunnelTable};

#[cfg(feature = "acp")]
mod bug_relay;
mod connection;
mod control;
mod exec;
mod files;
mod fleet_task;
#[cfg(feature = "acp")]
mod knowledge_relay;
mod managed;
mod pty_shell;
mod scoped_tool;
mod sessions;
mod state;
#[cfg(feature = "acp")]
mod tg_relay;
#[cfg(all(feature = "acp", target_os = "linux"))]
mod user_memory;

pub use connection::run_worker;
pub use managed::{
    ManagedWorkerSettings, default_worker_id, load_managed_settings, save_managed_settings,
};
pub use state::{
    RUNNING_TASKS_FILE, RunningTaskRecord, RunningTaskStore, WORKER_LOG_MAX_BYTES,
    WORKER_LOG_MAX_LINES, WorkerLog, default_running_tasks_path, default_update_pending_path,
    default_update_target, worker_state_dir,
};
#[allow(unused_imports)]
use {
    connection::*, control::*, exec::*, files::*, fleet_task::*, managed::*, pty_shell::*,
    sessions::*, state::*,
};

#[derive(Clone)]
struct ActiveTaskEntry {
    cancel_tx: watch::Sender<bool>,
    started_ms: u64,
    summary: String,
    backend: String,
    model: Option<String>,
    session_id: Arc<std::sync::Mutex<Option<String>>>,
    /// Live grants of this task, shared with its workspace guard.
    scope: ScopeSet,
}

#[cfg(feature = "acp")]
#[derive(Clone)]
struct TaskInboxEntry {
    inbox: Arc<harness_core::inbox::AgentInbox>,
    active_handler: Arc<std::sync::Mutex<Option<std::sync::Weak<CallbackHandler>>>>,
}

#[derive(Clone)]
struct ActiveExecEntry {
    cancel_tx: watch::Sender<bool>,
    started_ms: u64,
    summary: String,
}

struct WorkerRuntime {
    cfg: WorkerConfig,
    guard: WorkspaceGuard,
    #[cfg(feature = "acp")]
    direct_handler: Arc<CallbackHandler>,
    /// Effective permission mode, shared with the ACP direct handler so `worker/configure`
    /// takes effect without a restart.
    permission: Arc<RwLock<PermissionMode>>,
    /// Runtime-mutable flags/tags/limits (U3).
    managed: Arc<std::sync::RwLock<ManagedWorkerSettings>>,
    rpc: RpcClient,
    log: WorkerLog,
    started_at: Instant,
    last_ping: Arc<Mutex<Instant>>,
    health_cache: Mutex<Option<(Instant, WorkerHealth)>>,
    draining: Arc<AtomicBool>,
    inflight_sem: Arc<Semaphore>,
    active_tasks: Arc<Mutex<HashMap<String, ActiveTaskEntry>>>,
    #[cfg(feature = "acp")]
    task_inboxes: Arc<std::sync::Mutex<HashMap<String, TaskInboxEntry>>>,
    /// Running `fleet/exec_stream` commands by exec id.
    active_execs: Arc<Mutex<HashMap<String, ActiveExecEntry>>>,
    #[cfg(all(unix, feature = "shell-pty"))]
    active_shells: Arc<Mutex<HashMap<String, ShellControl>>>,
    #[cfg(all(unix, feature = "shell-pty"))]
    shells_finished: Arc<Notify>,
    tasks_finished: Arc<Notify>,
    active_uploads: Arc<Mutex<HashMap<String, UploadSlot>>>,
    /// `Some(code)` once a remote `shutdown`/`restart` asks the daemon to exit with `code`.
    exit_tx: watch::Sender<Option<i32>>,
    /// Local policy shared across reconnects (G14).
    host: Option<Arc<PolicyHost>>,
    /// Audit chain for scope grants on a worker without a policy file.
    scope_audit: Option<harness_core::lease::AuditChain>,
    /// Files no scope grant may overlap.
    protected: Vec<PathBuf>,
    /// In-memory task leases: dropped with this connection (G15).
    leases: std::sync::Mutex<LeaseState>,
    /// Open port-forward tunnels (R1).
    tunnels: TunnelTable,
    desktop: Arc<DesktopHost>,
    /// Persisted running-task journal for F24 interrupted-task reports.
    running_tasks: RunningTaskStore,
    #[cfg(feature = "acp")]
    tg_tx: mpsc::UnboundedSender<TgSendParams>,
    #[cfg(feature = "acp")]
    tg_rx: Mutex<Option<mpsc::UnboundedReceiver<TgSendParams>>>,
    #[cfg(feature = "acp")]
    tg_pending: tg_relay::TgPendingMap,
    #[cfg(feature = "acp")]
    tg_next_req_id: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(feature = "acp")]
    kb_tx: mpsc::UnboundedSender<harness_core::fleet::proto::KnowledgeCallParams>,
    #[cfg(feature = "acp")]
    kb_rx: Mutex<Option<mpsc::UnboundedReceiver<harness_core::fleet::proto::KnowledgeCallParams>>>,
    #[cfg(feature = "acp")]
    kb_pending: knowledge_relay::KnowledgePendingMap,
    #[cfg(feature = "acp")]
    kb_next_req_id: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(feature = "acp")]
    bug_tx: mpsc::UnboundedSender<harness_core::fleet::proto::BugReportCallParams>,
    #[cfg(feature = "acp")]
    bug_rx: Mutex<Option<mpsc::UnboundedReceiver<harness_core::fleet::proto::BugReportCallParams>>>,
    #[cfg(feature = "acp")]
    bug_pending: bug_relay::BugPendingMap,
    #[cfg(feature = "acp")]
    bug_next_req_id: Arc<std::sync::atomic::AtomicU64>,
}

struct ActiveUpload {
    target: PathBuf,
    temp_path: PathBuf,
    file: std::fs::File,
    next_offset: u64,
    bytes: u64,
    hasher: ring::digest::Context,
    overwrite: bool,
    /// Unix permission bits to apply when finalizing the upload.
    mode: u32,
    last_activity: Instant,
}

enum UploadSlot {
    Busy,
    Ready(Box<ActiveUpload>),
}

#[cfg(all(unix, feature = "shell-pty"))]
struct CreditState {
    sent: u64,
    acked: u64,
}

#[cfg(all(unix, feature = "shell-pty"))]
struct ShellCredit {
    state: std::sync::Mutex<CreditState>,
    acked_tx: watch::Sender<u64>,
}

#[cfg(all(unix, feature = "shell-pty"))]
impl ShellCredit {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(CreditState { sent: 0, acked: 0 }),
            acked_tx: watch::channel(0).0,
        }
    }

    fn has_credit(&self) -> bool {
        let st = harness_core::sync::lock_or_recover(&self.state, "shell credit");
        st.sent.saturating_sub(st.acked) < SHELL_CREDIT_WINDOW
    }

    fn add_sent(&self, bytes: u64) {
        let mut st = harness_core::sync::lock_or_recover(&self.state, "shell credit");
        st.sent = st.sent.saturating_add(bytes);
    }

    fn add_ack(&self, bytes: u64) {
        let new_acked = {
            let mut st = harness_core::sync::lock_or_recover(&self.state, "shell credit");
            st.acked = st.acked.saturating_add(bytes).min(st.sent);
            st.acked
        };
        let _ = self.acked_tx.send(new_acked);
    }

    fn reset(&self) {
        {
            let mut st = harness_core::sync::lock_or_recover(&self.state, "shell credit");
            st.sent = 0;
            st.acked = 0;
        }
        let _ = self.acked_tx.send(0);
    }
}

#[cfg(all(unix, feature = "shell-pty"))]
enum ShellAttachCmd {
    Detach,
    Attach {
        cols: u16,
        rows: u16,
        reply: oneshot::Sender<usize>,
    },
}

#[cfg(all(unix, feature = "shell-pty"))]
#[derive(Clone)]
struct ShellControl {
    input_tx: mpsc::Sender<Vec<u8>>,
    resize_tx: watch::Sender<(u16, u16)>,
    close_tx: watch::Sender<Option<&'static str>>,
    attach_tx: mpsc::Sender<ShellAttachCmd>,
    credit: Arc<ShellCredit>,
    done_tx: watch::Sender<bool>,
    started_ms: u64,
    pid: Option<i64>,
    sandbox: String,
}

#[cfg(all(unix, feature = "shell-pty"))]
impl ShellControl {
    fn request_close(&self, reason: &'static str) {
        let _ = self.close_tx.send_if_modified(|cur| {
            if cur.is_none() {
                *cur = Some(reason);
                true
            } else {
                false
            }
        });
    }
}

impl WorkerRuntime {
    #[cfg_attr(not(test), allow(dead_code))]
    fn new(cfg: WorkerConfig, guard: WorkspaceGuard, rpc: RpcClient) -> Arc<Self> {
        let host = PolicyHost::load(&cfg).expect("test policy must load");
        let desktop = DesktopHost::load(&cfg).expect("test KVKK policy must load");
        Self::with_log(
            cfg,
            guard,
            rpc,
            WorkerLog::new(),
            host,
            desktop,
            RunningTaskStore::disabled(),
        )
    }

    fn with_log(
        cfg: WorkerConfig,
        guard: WorkspaceGuard,
        rpc: RpcClient,
        log: WorkerLog,
        host: Option<Arc<PolicyHost>>,
        desktop: Arc<DesktopHost>,
        running_tasks: RunningTaskStore,
    ) -> Arc<Self> {
        #[cfg(feature = "acp")]
        let (noop_tx, mut noop_rx) = mpsc::unbounded_channel();
        #[cfg(feature = "acp")]
        tokio::spawn(async move { while noop_rx.recv().await.is_some() {} });

        let permission = Arc::new(RwLock::new(cfg.permission));
        let managed = Arc::new(std::sync::RwLock::new(ManagedWorkerSettings::from_config(
            &cfg,
        )));

        #[cfg(feature = "acp")]
        let direct_handler = Arc::new(
            CallbackHandler::new(
                guard.clone(),
                Arc::clone(&permission),
                Arc::new(RwLock::new(SessionModels::default())),
                false,
                noop_tx,
                false,
                Arc::new(Mutex::new(String::new())),
                None,
                0,
            )
            .with_allowed_tools(Some(advertised_tools(&cfg)))
            .with_remote_target(Some(RemoteSubagentTarget {
                server_addr: cfg.server.clone(),
                token: cfg.token.clone(),
                fleet: None,
                tls: cfg.tls.clone(),
                advisor: None,
                ..Default::default()
            })),
        );

        let max_inflight = cfg.max_inflight;
        let sweep = host.is_some();
        let scope_audit = (host.is_none() && cfg.max_project_escape != MaxProjectEscape::None)
            .then(|| harness_core::lease::AuditChain::open(&scope::audit_log_path(&cfg)))
            .and_then(|opened| {
                opened
                    .inspect_err(|err| {
                        wlog!(log, error: "scope grants disabled, no audit log: {err:#}");
                    })
                    .ok()
            });
        let protected = scope::protected_paths(&cfg);
        #[cfg(feature = "acp")]
        let (tg_tx, tg_rx) = mpsc::unbounded_channel();
        #[cfg(feature = "acp")]
        let tg_pending: tg_relay::TgPendingMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
        #[cfg(feature = "acp")]
        let tg_next_req_id = Arc::new(std::sync::atomic::AtomicU64::new(1));
        #[cfg(feature = "acp")]
        let (kb_tx, kb_rx) = mpsc::unbounded_channel();
        #[cfg(feature = "acp")]
        let kb_pending: knowledge_relay::KnowledgePendingMap =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        #[cfg(feature = "acp")]
        let kb_next_req_id = Arc::new(std::sync::atomic::AtomicU64::new(1));
        #[cfg(feature = "acp")]
        let (bug_tx, bug_rx) = mpsc::unbounded_channel();
        #[cfg(feature = "acp")]
        let bug_pending: bug_relay::BugPendingMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
        #[cfg(feature = "acp")]
        let bug_next_req_id = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let runtime = Arc::new(Self {
            cfg,
            guard,
            #[cfg(feature = "acp")]
            direct_handler,
            permission,
            managed,
            rpc,
            log,
            started_at: Instant::now(),
            last_ping: Arc::new(Mutex::new(Instant::now())),
            health_cache: Mutex::new(None),
            draining: Arc::new(AtomicBool::new(false)),
            inflight_sem: Arc::new(Semaphore::new(max_inflight)),
            active_tasks: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(feature = "acp")]
            task_inboxes: Arc::new(std::sync::Mutex::new(HashMap::new())),
            active_execs: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(all(unix, feature = "shell-pty"))]
            active_shells: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(all(unix, feature = "shell-pty"))]
            shells_finished: Arc::new(Notify::new()),
            tasks_finished: Arc::new(Notify::new()),
            active_uploads: Arc::new(Mutex::new(HashMap::new())),
            exit_tx: watch::channel(None).0,
            host,
            scope_audit,
            protected,
            leases: std::sync::Mutex::new(LeaseState::default()),
            tunnels: TunnelTable::default(),
            desktop,
            running_tasks,
            #[cfg(feature = "acp")]
            tg_tx,
            #[cfg(feature = "acp")]
            tg_rx: Mutex::new(Some(tg_rx)),
            #[cfg(feature = "acp")]
            tg_pending,
            #[cfg(feature = "acp")]
            tg_next_req_id,
            #[cfg(feature = "acp")]
            kb_tx,
            #[cfg(feature = "acp")]
            kb_rx: Mutex::new(Some(kb_rx)),
            #[cfg(feature = "acp")]
            kb_pending,
            #[cfg(feature = "acp")]
            kb_next_req_id,
            #[cfg(feature = "acp")]
            bug_tx,
            #[cfg(feature = "acp")]
            bug_rx: Mutex::new(Some(bug_rx)),
            #[cfg(feature = "acp")]
            bug_pending,
            #[cfg(feature = "acp")]
            bug_next_req_id,
        });
        if sweep {
            let weak = Arc::downgrade(&runtime);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let Some(rt) = weak.upgrade() else { break };
                    rt.sweep_leases().await;
                }
            });
        }
        runtime
    }

    async fn handle_request(self: Arc<Self>, mut req: IncomingRequest) {
        if let Err((code, msg)) = self.policy_gate(&mut req).await {
            wlog!(self, warn: "{} refused: {msg}", req.method);
            let _ = req.responder.err(code, msg).await;
            return;
        }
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
            "worker/action" => {
                self.handle_action(req).await;
            }
            "worker/policy_update" => {
                self.handle_policy_update(req).await;
            }
            "worker/lease_grant" => {
                self.handle_lease_grant(req).await;
            }
            "worker/lease_revoke" => {
                self.handle_lease_revoke(req).await;
            }
            "worker/task_ended" => {
                self.handle_task_ended(req).await;
            }
            "worker/configure" => {
                self.handle_configure(req).await;
            }
            "scope/grant" => {
                self.handle_scope_grant(req).await;
            }
            PROBE_SUBDIR => {
                self.handle_probe_subdir(req).await;
            }
            "worker/inventory_collect" => {
                self.handle_inventory_collect(req).await;
            }
            "worker/logs" => {
                self.handle_logs(req).await;
            }
            "worker/processes" => {
                self.handle_processes(req).await;
            }
            "worker/kill" => {
                self.handle_kill(req).await;
            }
            "worker/self_update" => {
                self.handle_self_update(req).await;
            }
            "worker/os_updates" => {
                self.handle_os_updates(req).await;
            }
            #[cfg(feature = "acp")]
            "sessions/list" => {
                self.handle_sessions_list(req).await;
            }
            #[cfg(feature = "acp")]
            "sessions/history" => {
                self.handle_sessions_history(req).await;
            }
            #[cfg(not(feature = "acp"))]
            "sessions/list" | "sessions/history" | "fleet/run_task" => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, "not supported by worker-lite")
                    .await;
            }
            "files/list" => {
                self.handle_files_list(req).await;
            }
            "files/stat" => {
                self.handle_files_stat(req).await;
            }
            "files/read" => {
                self.handle_files_read(req).await;
            }
            "files/write" => {
                self.handle_files_write(req).await;
            }
            "harness/tool_call" => {
                self.handle_tool_call(req).await;
            }
            METHOD_TOOL_PREFLIGHT_V1 | METHOD_TOOL_CALL_V1 => {
                let preflight = req.method == METHOD_TOOL_PREFLIGHT_V1;
                self.handle_scoped_tool_call(req, preflight).await;
            }
            #[cfg(feature = "acp")]
            "fleet/run_task" => {
                self.handle_run_task(req).await;
            }
            #[cfg(feature = "acp")]
            METHOD_STEER_TASK => {
                self.handle_steer_task(req).await;
            }
            #[cfg(not(feature = "acp"))]
            METHOD_STEER_TASK => {
                let _ = req
                    .responder
                    .err(ERR_METHOD_NOT_FOUND, "not supported by worker-lite")
                    .await;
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
            "tunnel/open" => {
                self.handle_tunnel_open(req).await;
            }
            "shell/open" => {
                self.handle_shell_open(req).await;
            }
            "shell/attach" => {
                self.handle_shell_attach(req).await;
            }
            "shell/close" => {
                self.handle_shell_close(req).await;
            }
            other => {
                let _ = req
                    .responder
                    .err(ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))
                    .await;
            }
        }
    }

    async fn handle_notification(&self, notif: IncomingNotification) {
        if notif.method.starts_with("tunnel/") {
            self.handle_tunnel_notification(&notif.method, notif.params);
            return;
        }
        #[cfg(all(unix, feature = "shell-pty"))]
        match notif.method.as_str() {
            "shell/input" => {
                let Ok(params) = serde_json::from_value::<ShellInputParams>(notif.params) else {
                    return;
                };
                let Some(ctrl) = self
                    .active_shells
                    .lock()
                    .await
                    .get(&params.shell_id)
                    .cloned()
                else {
                    return;
                };
                let max_b64 = SHELL_INPUT_MAX_BYTES.div_ceil(3) * 4 + 4;
                if params.b64.len() > max_b64 {
                    ctrl.request_close("input overflow");
                    return;
                }
                let Some(data) = b64_decode(&params.b64) else {
                    return;
                };
                if data.len() > SHELL_INPUT_MAX_BYTES {
                    ctrl.request_close("input overflow");
                    return;
                }
                if let Err(mpsc::error::TrySendError::Full(_)) = ctrl.input_tx.try_send(data) {
                    ctrl.request_close("input overflow");
                }
            }
            "shell/resize" => {
                let Ok(params) = serde_json::from_value::<ShellResizeParams>(notif.params) else {
                    return;
                };
                if let Some(ctrl) = self
                    .active_shells
                    .lock()
                    .await
                    .get(&params.shell_id)
                    .cloned()
                {
                    let _ = ctrl.resize_tx.send((params.cols, params.rows));
                }
            }
            "shell/ack" => {
                let Ok(params) = serde_json::from_value::<ShellAckParams>(notif.params) else {
                    return;
                };
                if let Some(ctrl) = self
                    .active_shells
                    .lock()
                    .await
                    .get(&params.shell_id)
                    .cloned()
                {
                    ctrl.credit.add_ack(params.bytes);
                }
            }
            "shell/detach" => {
                let Ok(params) = serde_json::from_value::<ShellDetachParams>(notif.params) else {
                    return;
                };
                if let Some(ctrl) = self
                    .active_shells
                    .lock()
                    .await
                    .get(&params.shell_id)
                    .cloned()
                {
                    let _ = ctrl.attach_tx.try_send(ShellAttachCmd::Detach);
                }
            }
            _ => {}
        }
        #[cfg(not(all(unix, feature = "shell-pty")))]
        let _ = notif;
    }

    async fn cancel_all_and_drain(&self, grace: Duration) {
        self.draining.store(true, Ordering::SeqCst);
        #[cfg(feature = "acp")]
        tg_relay::clear_tg_pending(&self.tg_pending);
        #[cfg(feature = "acp")]
        knowledge_relay::clear_knowledge_pending(&self.kb_pending);
        #[cfg(feature = "acp")]
        bug_relay::clear_bug_pending(&self.bug_pending);
        self.drop_all_leases("disconnect_or_drain").await;
        self.tunnels.cancel_all("worker disconnect or drain");
        let mut senders: Vec<watch::Sender<bool>> = {
            let guard = self.active_tasks.lock().await;
            guard.values().map(|e| e.cancel_tx.clone()).collect()
        };
        senders.extend(
            self.active_execs
                .lock()
                .await
                .values()
                .map(|e| e.cancel_tx.clone()),
        );
        for tx in senders {
            let _ = tx.send(true);
        }
        #[cfg(all(unix, feature = "shell-pty"))]
        {
            let shells: Vec<ShellControl> = {
                let guard = self.active_shells.lock().await;
                guard.values().cloned().collect()
            };
            for ctrl in shells {
                ctrl.request_close("drain");
            }
        }
        {
            let mut uploads = self.active_uploads.lock().await;
            for (_, slot) in uploads.drain() {
                if let UploadSlot::Ready(u) = slot {
                    drop(u.file);
                    let _ = std::fs::remove_file(u.temp_path);
                }
            }
        }

        let deadline = tokio::time::Instant::now() + grace;
        loop {
            let tasks_empty = self.active_tasks.lock().await.is_empty();
            #[cfg(all(unix, feature = "shell-pty"))]
            let shells_empty = self.active_shells.lock().await.is_empty();
            #[cfg(not(all(unix, feature = "shell-pty")))]
            let shells_empty = true;
            if tasks_empty && shells_empty && self.tunnels.is_empty() {
                break;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            if tasks_empty && shells_empty {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
            #[cfg(all(unix, feature = "shell-pty"))]
            {
                let _ = tokio::time::timeout(deadline - now, async {
                    if !tasks_empty {
                        self.tasks_finished.notified().await;
                    } else {
                        self.shells_finished.notified().await;
                    }
                })
                .await;
            }
            #[cfg(not(all(unix, feature = "shell-pty")))]
            {
                let _ = tokio::time::timeout(deadline - now, self.tasks_finished.notified()).await;
            }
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

#[cfg(test)]
mod tests;
