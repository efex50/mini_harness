use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use futures_util::task::AtomicWaker;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinSet;

use super::tunnels::{TunnelEvent, TunnelRequest};
use crate::fleet::audit::{AuditActor, AuditLog, truncate_detail};
use crate::fleet::events::{FLEET_EVENT_CHANNEL_CAP, FleetEvent};
use crate::fleet::health::{WorkerHealth, health_level};
use crate::fleet::hints::with_hint;
use crate::fleet::identity;
use crate::fleet::inventory::{
    IdentityStatus, WorkerInventory, WorkerInventoryView, WorkerRecord, default_inventory_path_for,
    normalize_tags,
};
use crate::fleet::pairing::{
    CreatePairingParams, PairCreateError, PairDecision, PairResolveError, PairingStore, PairingView,
};
use crate::fleet::proto::TUNNEL_OPEN;
use crate::fleet::proto::{
    APPROVAL_DEFAULT_TIMEOUT_SECS, APPROVAL_MAX_PENDING, APPROVAL_MAX_PENDING_PER_TASK,
    APPROVAL_MAX_TIMEOUT_SECS, APPROVAL_MIN_TIMEOUT_SECS, APPROVAL_SUMMARY_MAX_CHARS,
    APPROVAL_TITLE_MAX_CHARS, AdvisorPolicy, AuthChallenge, AuthResponse, CancelTaskParams,
    ControlAction, CtlHello, ERR_ACP_CAPACITY, ERR_DENIED, ERR_INVALID_PARAMS,
    ERR_METHOD_NOT_FOUND, ERR_NO_WORKERS, ERR_TARGET_EXISTS, ERR_TIMEOUT, ERR_WORKER_BUSY,
    ERR_WORKER_DISCONNECTED, FILE_CHUNK_BYTES, FILE_DOWNLOAD_MAX_BYTES, FILE_UPLOAD_MAX_BYTES,
    FLEET_PROTO_VERSION, FileWriteParams, FleetServerConfig, PAIR_AUTH_TRANSCRIPT_ID,
    PAIR_CODE_TTL_SECS, PAIR_KEEPALIVE_SECS, PAIR_MAX_ATTEMPTS_PER_MIN, PairPending, PairWait,
    PermissionRequestParams, RunTaskParams, SESSIONS_LIST_MAX, Selector, ToolCallParams,
    WORKER_AUTH_ACTIVATE, WORKER_AUTH_ED25519, WORKER_AUTH_PAIR, WORKER_AUTH_ROTATE, Welcome,
    WorkerCaps, WorkerHello, WorkerInfo, WorkerView, b64_decode, b64_encode, constant_time_eq,
    digest_hex, parse_shell_exit_code, random_hex, random_hex_secure, read_line_capped,
    validate_session_id, validate_upload_id, validate_worker_id,
};
use crate::fleet::registry::{ConnEntry, ConnEvent, ConnKind, ConnRegistry, ConnView};
use crate::fleet::runbooks::{RunbookStore, default_runbooks_path_for};
use crate::fleet::task_history::{
    TASK_SUMMARY_MAX_CHARS, TaskActor, TaskHistory, TaskKind, TaskRecord, WorkerTaskResult,
    default_task_history_path_for, extract_agent_text, prompt_params_json, prompt_task_status,
    push_tail_chars, summarize_output,
};
use crate::fleet::tokens::{
    ActivationError, ActivationTokenOpts, BindError, BindOutcome, CreateTokenOpts, CreatedToken,
    INTERNAL_MAIN_AGENT_TOKEN_ID, Role, TokenScope, TokenScopeExt, TokenStatus, TokenStore,
    TokenView,
};
use crate::profile::ProfileDefaults;
use crate::projects::EscapeMode;
use crate::rpc::{IncomingRequest, RpcClient};
use crate::server_settings::{ServerSettings, SettingsStore};
use harness_core::fleet::proto::{METHOD_TOOL_CALL_V1, ScopeGrantRpcParams, ScopedToolCallParams};
use harness_core::fleet::redact::redact_secrets;
use harness_core::permission::PermissionMode;
use harness_core::tools::{GrantOrigin, ScopeAccess, ScopeGrantSpec};

mod admin;
mod admin_remote;
mod agents;
mod approvals;
mod connection;
mod ctl;
mod ctl_ops;
mod exec;
pub(crate) mod origin;
mod shell;
mod tasks;
mod tg_relay;
mod transport;
mod worker_target;

#[allow(unused_imports)]
use admin::*;
#[allow(unused_imports)]
use admin_remote::*;
pub use agents::{
    AgentTrackingState, HandoffAgentsNode, LiveAgentNode, LiveAgentsTree, MainAgentNode,
    STALL_IDLE_THRESHOLD_MS, STALL_TOOL_IDLE_THRESHOLD_MS, TaskAgentsNode,
};
#[allow(unused_imports)]
use approvals::*;
#[allow(unused_imports)]
use connection::*;
pub use connection::{handle_worker, handle_worker_with_tls};
pub use ctl::handle_ctl;
#[allow(unused_imports)]
use ctl::*;
#[allow(unused_imports)]
use ctl_ops::*;
#[allow(unused_imports)]
use exec::*;
#[allow(unused_imports)]
use shell::*;
#[allow(unused_imports)]
use tasks::*;
#[allow(unused_imports)]
use transport::*;
pub use worker_target::{
    AdmittedTool, AuthorizedWorkerTarget, BOUND_DISPATCH_TTL, ExecutionTarget, InvocationAuthority,
    PreparedWorkerCall, ProjectBinding, TargetSelector, WorkerCallOutcome, WorkerTargetOutcome,
    admit_ctl_tool, create_bound_dispatch, discard_bound_dispatch, dispatch_worker_call,
    preflight_worker_call, prepare_admitted_worker_call, prepare_worker_call,
    recheck_prepared_call,
};
#[allow(unused_imports)]
use worker_target::{
    CtlFanoutSink, DispatchRecordStore, execute_prepared_on_workers, redact_json_value,
    validate_and_normalize_args,
};

const RTT_UNSET: u32 = u32::MAX;
const EVENT_CHANNEL_BOUND: usize = 512;
const PENDING_AUDIT_COALESCE: Duration = Duration::from_secs(600);

/// Shared server-side registry for fleet workers, active prompt tasks, tokens, connections, and ACP capacity.
pub struct FleetState {
    pub cfg: FleetServerConfig,
    /// Runtime-mutable settings; read these rather than the matching `cfg` fields.
    pub settings: SettingsStore,
    /// Fleet address for the admin agent when the public listener expects PROXY headers.
    pub internal_fleet_addr: OnceLock<String>,
    pub tokens: Arc<TokenStore>,
    pub registry: Arc<ConnRegistry>,
    pub audit: Arc<AuditLog>,
    /// Persistent known-workers inventory (F6) incl. admin tag overrides and notes (F10).
    pub inventory: Arc<WorkerInventory>,
    /// In-memory pending device-pairing requests (`worker --pair`).
    pub pairings: Arc<PairingStore>,
    /// Persistent fleet task history (F12).
    pub history: Arc<TaskHistory>,
    /// Persistent parameterized runbooks (F14).
    pub runbooks: Arc<RunbookStore>,
    /// Inventory details, jobs, webhooks, usage, groups and SSO (R7-R11, F20, F22).
    pub rmm: Arc<crate::fleet::rmm::Rmm>,
    /// Signs task leases (G15); persisted next to the token store.
    pub(super) lease_key: super::leases::LeaseKey,
    /// In-memory ledger of server-issued lease grants for exact trusted `LeaseRef` resolution.
    pub(super) lease_ledger: super::leases::LeaseLedger,
    /// Private single-use, expiring server-side bound dispatch records for `fleet/tool_bound`.
    pub(super) dispatch_records: DispatchRecordStore,
    workers: std::sync::Mutex<HashMap<String, Arc<WorkerHandle>>>,
    tasks: std::sync::Mutex<HashMap<String, TaskEntry>>,
    approvals: std::sync::Mutex<HashMap<String, ApprovalEntry>>,
    execs: std::sync::Mutex<HashMap<String, ExecEntry>>,
    /// Server-issued exec IDs for in-flight Main-Agent-origin tool/shell calls,
    /// mapping `exec_id -> MainToolExecMeta`.
    main_tool_execs: std::sync::Mutex<HashMap<String, MainToolExecMeta>>,
    shells: std::sync::Mutex<HashMap<String, ShellEntry>>,
    /// Port-forward tunnels (R1).
    pub(super) tunnels: super::tunnels::TunnelRegistry,
    pending_audit_last: std::sync::Mutex<HashMap<String, Instant>>,
    /// G10: per-IP sliding window for worker enrollment / activation attempts.
    enroll_attempts: std::sync::Mutex<HashMap<IpAddr, (Instant, u32)>>,
    /// Per-IP sliding window for `worker --pair` attempts (5/min).
    pair_attempts: std::sync::Mutex<HashMap<IpAddr, (Instant, u32)>>,
    fleet_events: broadcast::Sender<FleetEvent>,
    telegram_hub: std::sync::RwLock<Option<Arc<crate::telegram::TelegramHub>>>,
    /// Persistent SQLite database (`<data>/mini_harness.db`) when configured.
    db: Option<Arc<crate::db::ServerDb>>,
    /// Project registry (`<data>/projects.json` or SQLite `projects`).
    pub projects: Arc<crate::projects::ProjectRegistry>,
    /// In-memory reply-origin capability registry for Middle Manager -> Telegram relay.
    pub origins: Arc<origin::OriginRegistry>,
    /// Per-project turn exclusion gate shared by Telegram routing and MainAgent handoffs.
    pub project_gate: Arc<crate::project_gate::ProjectGate>,
    /// Dedicated bounded MM -> Telegram relay channel (cap 64; never `admin_events_tx`).
    tg_relay_tx: OnceLock<mpsc::Sender<crate::telegram::relay::RelayRequest>>,
    /// Secret-blind machine provisioning (`<data>/provision.json`).
    pub provision: Arc<crate::provision::ProvisionBroker>,
    main_hub: std::sync::RwLock<Option<Arc<crate::main_agent::MainAgentHub>>>,
    /// Per-task scope escalation budget, dropped with the task.
    scope_ledger: std::sync::Mutex<HashMap<String, ScopeLedger>>,
    acp_slots: Arc<Semaphore>,
    conn_seq: AtomicU64,
    task_seq: AtomicU64,
    probe_seq: AtomicU64,
}

/// Unified administrative facade shared by the TCP fleet server and HTTP Admin API.
#[derive(Clone)]
pub struct AdminCore {
    pub fleet: Arc<FleetState>,
    pub tokens: Arc<TokenStore>,
    pub registry: Arc<ConnRegistry>,
    pub audit: Arc<AuditLog>,
    pub inventory: Arc<WorkerInventory>,
    pub history: Arc<TaskHistory>,
    pub runbooks: Arc<RunbookStore>,
}

/// Live handle to a connected fleet worker.
pub struct WorkerHandle {
    pub info: WorkerInfo,
    pub nonce: String,
    pub conn_id: u64,
    pub token_id: String,
    pub token_name: String,
    pub rpc: RpcClient,
    pub inflight: Arc<Semaphore>,
    pub active_tasks: AtomicUsize,
    pub missed_pings: AtomicU32,
    pub rtt_ms: AtomicU32,
    pub connected_at: Instant,
    pub kill: watch::Sender<bool>,
    /// Effective tags: `(hello tags - removed) U extra`; updated on connect and on admin PATCH.
    tags: std::sync::RwLock<Vec<String>>,
    /// Runtime capability bits; updated by `worker/configure` so opt-ins take effect without
    /// reconnecting.
    caps: std::sync::RwLock<WorkerCaps>,
    /// Worker reported (heartbeat / control reply) that it is draining.
    draining: AtomicBool,
    disc_reason: std::sync::Mutex<Option<String>>,
    health: std::sync::Mutex<Option<(WorkerHealth, u64)>>,
}

impl WorkerHandle {
    /// Worker metadata with the *effective* tags; selectors and token scopes must match on this.
    pub fn eff_info(&self) -> WorkerInfo {
        let mut info = self.info.clone();
        info.tags = self.tags.read().expect("tags lock poisoned").clone();
        info
    }

    pub fn effective_tags(&self) -> Vec<String> {
        self.tags.read().expect("tags lock poisoned").clone()
    }

    /// Effective capability bits (hello defaults plus runtime `worker/configure` changes).
    pub fn caps(&self) -> WorkerCaps {
        self.caps.read().expect("caps lock poisoned").clone()
    }

    fn set_caps(&self, caps: WorkerCaps) {
        *self.caps.write().expect("caps lock poisoned") = caps;
    }

    fn set_tags(&self, tags: Vec<String>) {
        *self.tags.write().expect("tags lock poisoned") = tags;
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Relaxed)
    }

    /// Records why the connection ended (first writer wins).
    fn note_disconnect(&self, reason: &str) {
        let mut g = self.disc_reason.lock().expect("disc lock poisoned");
        if g.is_none() {
            *g = Some(reason.to_string());
        }
    }

    fn update_health_from_pong(&self, pong: &Value, received_ms: u64) {
        if let Some(raw) = pong.get("health")
            && let Ok(h) = serde_json::from_value::<WorkerHealth>(raw.clone())
        {
            *self.health.lock().expect("health lock poisoned") = Some((h, received_ms));
        }
    }

    pub(super) fn sync_health_acp_tasks(&self, acp_tasks: u32) {
        let mut g = self.health.lock().expect("health lock poisoned");
        if let Some((ref mut h, _)) = *g {
            h.acp_tasks = Some(acp_tasks);
        }
    }

    pub(super) fn clamp_health_acp_tasks(&self, max_acp_tasks: u32) {
        let mut g = self.health.lock().expect("health lock poisoned");
        if let Some((ref mut h, _)) = *g
            && h.acp_tasks.is_some_and(|v| v > max_acp_tasks)
        {
            h.acp_tasks = Some(max_acp_tasks);
        }
    }

    fn health_snapshot(&self) -> Option<(WorkerHealth, u64)> {
        self.health.lock().expect("health lock poisoned").clone()
    }
}

enum ApprovalResolution {
    Human(bool),
    FullAuto(crate::admin::auth::AdminPrincipal),
}

struct ApprovalEntry {
    approval_id: String,
    task_id: String,
    worker_id: String,
    worker_conn_id: u64,
    owner: TaskOwner,
    title: String,
    kind: Option<String>,
    summary: String,
    created_ms: u64,
    expires_ms: u64,
    reply: oneshot::Sender<ApprovalResolution>,
    /// Set for `kind == "scope"` requests; only a full admin may resolve those.
    scope: Option<ScopeApproval>,
    recommendation: Option<String>,
}

/// Public view of a pending remote approval request.
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalView {
    pub approval_id: String,
    pub task_id: String,
    pub worker_id: String,
    pub owner: TaskOwner,
    pub title: String,
    pub kind: Option<String>,
    pub summary: String,
    pub created_ms: u64,
    pub expires_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<ScopeApproval>,
    /// The Main Agent's advisory note (untrusted); it can never approve.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommendation: Option<String>,
}

/// Server-computed facts of a scope escalation.
#[derive(Debug, Clone, Serialize)]
pub struct ScopeApproval {
    /// Canonical absolute path on the worker.
    pub path_canon: String,
    pub access: ScopeAccess,
    /// `L2` (inside the worker root) or `L3` (outside it).
    pub level: &'static str,
    pub ttl_secs: u64,
    /// Written by the requesting model: show quoted.
    pub reason: String,
    /// SHA-256 over `{task, path, access, ttl}`; approvals may bind to it.
    pub binding_hash: String,
    pub project_id: Option<String>,
}

/// Extra fields of `fleet/permission_request` with `kind == "scope"`.
#[derive(Debug, Deserialize)]
struct ScopeParams {
    path_canon: String,
    access: ScopeAccess,
    #[serde(default)]
    ttl_secs: Option<u64>,
    #[serde(default)]
    reason: String,
}

/// Server-side project context of a prompt task.
#[derive(Debug, Clone)]
pub struct TaskProject {
    pub project_id: String,
    pub subdir: String,
    pub permission: PermissionMode,
    pub net_policy: harness_core::net_policy::NetPolicy,
    pub podman_policy: harness_core::net_policy::PodmanPolicy,
    pub git_policy: harness_core::net_policy::GitPolicy,
    pub podman_limits: harness_core::net_policy::PodmanLimits,
}

#[derive(Debug, Default)]
struct ScopeLedger {
    total: u32,
    denied: HashSet<String>,
}

const MAX_SCOPE_REQUESTS_PER_TASK: u32 = 10;
const MAX_SCOPE_REASON_CHARS: usize = 300;

/// Refuses paths no grant may cover, before anyone is asked. The worker checks again.
fn check_scope_path(worker_root: &Path, path: &Path) -> std::result::Result<(), &'static str> {
    let plain = path.components().all(|c| {
        matches!(
            c,
            std::path::Component::RootDir | std::path::Component::Normal(_)
        )
    });
    if !path.is_absolute() || !plain || path.as_os_str().len() > 4096 {
        return Err("path must be absolute and canonical");
    }
    if worker_root.starts_with(path) || path.parent().is_none() {
        return Err("path covers the worker root");
    }
    let text = path.to_string_lossy();
    if text.chars().any(char::is_control) {
        return Err("path contains control characters");
    }
    const DENY: &[&str] = &[
        "/.ssh",
        "/.gnupg",
        "/.aws",
        "/.azure",
        "/.kube",
        "/.docker",
        "/.config/mini_harness",
        "/.config/gcloud",
        "/.git/hooks",
        "/.git/config",
        "/etc/shadow",
    ];
    let with_slash = format!("{text}/");
    if DENY.iter().any(|d| with_slash.contains(&format!("{d}/"))) {
        return Err("path is on the credential/protected denylist");
    }
    Ok(())
}

/// Who is asking to resolve a pending remote approval; see [`FleetState::resolve_approval`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalAuthority {
    /// A fleet controller (`fleet/approve`): may resolve approvals of its own controller connection only.
    Ctl(u64),
    /// Admin panel at `operator` level: may resolve approvals of admin-owned tasks only.
    AdminOperator,
    /// Admin panel at `admin` level: may resolve any approval.
    AdminFull,
}

/// RAII guard for an ACP slot claimed via a fleet task ticket; releases both the global ACP
/// semaphore permit and the per-task active ACP count on drop so sequential subagents can reuse
/// task slots without leaking `max_acp_per_task`.
#[derive(Debug)]
pub struct TicketSlotGuard {
    permit: Option<OwnedSemaphorePermit>,
    active_acp: Arc<AtomicUsize>,
    slot_freed: Arc<Notify>,
}

impl Drop for TicketSlotGuard {
    fn drop(&mut self) {
        self.active_acp.fetch_sub(1, Ordering::AcqRel);
        // Release the global ACP semaphore permit before waking any waiting claimer.
        drop(self.permit.take());
        self.slot_freed.notify_waiters();
    }
}

struct TaskEntry {
    worker_id: String,
    worker_conn_id: u64,
    token_id: String,
    token_name: String,
    ticket: String,
    owner: TaskOwner,
    first_slot: Option<OwnedSemaphorePermit>,
    acp_count: Arc<AtomicUsize>,
    slot_freed: Arc<Notify>,
    acp_kills: Vec<watch::Sender<bool>>,
    events: mpsc::Sender<Value>,
    done: Option<oneshot::Sender<Value>>,
    dropped: Arc<AtomicU64>,
    project_id: Option<String>,
    agents: Option<agents::StoredAgentsSnapshot>,
}

struct ActiveTaskGuard {
    worker: Arc<WorkerHandle>,
}

impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        let prev = self.worker.active_tasks.fetch_sub(1, Ordering::SeqCst);
        let remaining = prev.saturating_sub(1);
        if let Ok(rem_u32) = u32::try_from(remaining) {
            self.worker.clamp_health_acp_tasks(rem_u32);
        }
    }
}

impl FleetState {
    /// Creates a new fleet registry, returning an error if loading `cfg.token_store_path` fails.
    pub fn try_new(cfg: FleetServerConfig, fallback_token: Option<String>) -> Result<Self> {
        let max_acp = cfg.max_acp.max(1);
        let db = match cfg.token_store_path.as_deref() {
            Some(token_path) => {
                let data_dir = token_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let db_path = data_dir.join(crate::db::DB_FILE_NAME);
                let db = Arc::new(crate::db::ServerDb::open(&db_path)?);
                let legacy = crate::db::LegacyJsonPaths::from_data_dir(data_dir, Some(token_path));
                let report = crate::db::import_legacy_json(&db, &legacy)?;
                let imported = report.total_imported();
                if imported > 0 {
                    eprintln!("[db] imported {imported} legacy JSON record(s) into SQLite");
                }
                Some(db)
            }
            None => None,
        };
        let tokens = Arc::new(match db.as_ref() {
            Some(db) => TokenStore::new_with_db(
                cfg.token_store_path.clone(),
                fallback_token,
                cfg.worker_token.clone(),
                cfg.ctl_token.clone(),
                Arc::clone(db),
            )?,
            None => TokenStore::new(
                cfg.token_store_path.clone(),
                fallback_token,
                cfg.worker_token.clone(),
                cfg.ctl_token.clone(),
            )?,
        });
        let audit = Arc::new(match (cfg.audit_log_path.as_ref(), db.as_ref()) {
            (Some(path), Some(db)) => AuditLog::open_with_db(path, Arc::clone(db))?,
            (Some(path), None) => AuditLog::open(path)?,
            (None, _) => AuditLog::memory(),
        });
        let registry = Arc::new(ConnRegistry::with_audit(Arc::clone(&audit)));
        let inventory = Arc::new(match cfg.token_store_path.as_deref() {
            Some(p) => WorkerInventory::open(default_inventory_path_for(p))?,
            None => WorkerInventory::memory(),
        });
        let history = Arc::new(match cfg.token_store_path.as_deref() {
            Some(p) => TaskHistory::open(default_task_history_path_for(p))?,
            None => TaskHistory::memory(),
        });
        let runbooks = Arc::new(match cfg.token_store_path.as_deref() {
            Some(p) => RunbookStore::open(default_runbooks_path_for(p))?,
            None => RunbookStore::memory(),
        });
        let rmm = Arc::new(crate::fleet::rmm::Rmm::open(
            cfg.token_store_path.as_deref(),
        )?);
        let lease_key = super::leases::LeaseKey::open(cfg.token_store_path.as_deref())?;
        let sibling =
            |name| crate::fleet::store_util::sibling(cfg.token_store_path.as_deref(), name);
        let projects = Arc::new(match db.as_ref() {
            Some(db) => crate::projects::ProjectRegistry::open_with_db(
                sibling("projects.json"),
                Arc::clone(db),
            )?,
            None => crate::projects::ProjectRegistry::open(sibling("projects.json"))?,
        });
        let provision = Arc::new(crate::provision::ProvisionBroker::open(sibling(
            "provision.json",
        ))?);
        let aborted = history.aborted_on_open();
        if aborted > 0 {
            audit.ok(
                "task.aborted_on_restart",
                AuditActor::system(),
                None,
                json!({ "count": aborted }),
            );
        }
        let settings = SettingsStore::new(ServerSettings {
            require_worker_approval: cfg.require_worker_approval,
            disable_legacy_worker_token: cfg.disable_legacy_worker_token,
            max_acp,
            ..ServerSettings::default()
        });
        let (fleet_events, _) = broadcast::channel(FLEET_EVENT_CHANNEL_CAP);
        Ok(Self {
            cfg,
            settings,
            internal_fleet_addr: OnceLock::new(),
            tokens,
            registry,
            audit,
            inventory,
            pairings: Arc::new(PairingStore::new()),
            history,
            runbooks,
            rmm,
            lease_key,
            lease_ledger: Default::default(),
            dispatch_records: Default::default(),
            workers: std::sync::Mutex::new(HashMap::new()),
            tasks: std::sync::Mutex::new(HashMap::new()),
            approvals: std::sync::Mutex::new(HashMap::new()),
            execs: std::sync::Mutex::new(HashMap::new()),
            main_tool_execs: std::sync::Mutex::new(HashMap::new()),
            shells: std::sync::Mutex::new(HashMap::new()),
            tunnels: Default::default(),
            pending_audit_last: std::sync::Mutex::new(HashMap::new()),
            enroll_attempts: std::sync::Mutex::new(HashMap::new()),
            pair_attempts: std::sync::Mutex::new(HashMap::new()),
            fleet_events,
            telegram_hub: std::sync::RwLock::new(None),
            db,
            projects,
            origins: Arc::new(origin::OriginRegistry::new()),
            project_gate: Arc::new(crate::project_gate::ProjectGate::new()),
            tg_relay_tx: OnceLock::new(),
            provision,
            main_hub: std::sync::RwLock::new(None),
            scope_ledger: std::sync::Mutex::new(HashMap::new()),
            acp_slots: Arc::new(Semaphore::new(max_acp)),
            conn_seq: AtomicU64::new(1),
            task_seq: AtomicU64::new(now_ms().max(1)),
            probe_seq: AtomicU64::new(1),
        })
    }

    /// Creates a new fleet registry using `cfg` and optional legacy `fallback_token`.
    pub fn new(cfg: FleetServerConfig, fallback_token: Option<String>) -> Self {
        Self::try_new(cfg, fallback_token).expect("failed to initialize FleetState token store")
    }

    /// Returns an `AdminCore` facade backed by this `FleetState`.
    pub fn admin_core(self: &Arc<Self>) -> AdminCore {
        AdminCore {
            fleet: Arc::clone(self),
            tokens: Arc::clone(&self.tokens),
            registry: Arc::clone(&self.registry),
            audit: Arc::clone(&self.audit),
            inventory: Arc::clone(&self.inventory),
            history: Arc::clone(&self.history),
            runbooks: Arc::clone(&self.runbooks),
        }
    }

    /// Returns the shared SQLite handle when server persistence is configured.
    pub fn db(&self) -> Option<Arc<crate::db::ServerDb>> {
        self.db.clone()
    }

    /// Subscribes to internal fleet broadcast events (RMM alerts, approvals, enrollments).
    pub fn subscribe_fleet_events(&self) -> broadcast::Receiver<FleetEvent> {
        self.fleet_events.subscribe()
    }

    /// Broadcasts a [`FleetEvent`] to all active subscribers (fire-and-forget).
    pub fn emit_fleet_event(&self, ev: FleetEvent) {
        let _ = self.fleet_events.send(ev);
    }

    /// Attaches (or clears) the live Telegram Bot API hub.
    pub fn set_telegram_hub(&self, hub: Option<Arc<crate::telegram::TelegramHub>>) {
        *self
            .telegram_hub
            .write()
            .expect("telegram_hub lock poisoned") = hub;
    }

    /// Registers the dedicated bounded Middle Manager -> Telegram relay sender.
    pub fn set_tg_relay(&self, tx: mpsc::Sender<crate::telegram::relay::RelayRequest>) -> bool {
        self.tg_relay_tx.set(tx).is_ok()
    }

    pub(super) fn tg_relay_tx(
        &self,
    ) -> Option<&mpsc::Sender<crate::telegram::relay::RelayRequest>> {
        self.tg_relay_tx.get()
    }

    /// Returns the attached Telegram Bot API hub, if any.
    pub fn telegram_hub(&self) -> Option<Arc<crate::telegram::TelegramHub>> {
        self.telegram_hub
            .read()
            .expect("telegram_hub lock poisoned")
            .clone()
    }

    /// Attaches the server Main Agent.
    pub fn set_main_hub(&self, hub: Arc<crate::main_agent::MainAgentHub>) {
        *self.main_hub.write().expect("main_hub lock poisoned") = Some(hub);
    }

    /// The server Main Agent, if one is running.
    pub fn main_hub(&self) -> Option<Arc<crate::main_agent::MainAgentHub>> {
        self.main_hub
            .read()
            .expect("main_hub lock poisoned")
            .clone()
    }

    /// Allocates a unique monotonic connection ID.
    pub fn next_conn_id(&self) -> u64 {
        self.conn_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Authenticates a handshake token and records the failure in the audit log.
    ///
    /// Successful authentications are audited by the registry as `conn.open`.
    pub fn authenticate_audited(
        &self,
        role: Role,
        presented: Option<&str>,
        peer: SocketAddr,
    ) -> std::result::Result<crate::fleet::tokens::AuthIdentity, &'static str> {
        let res = self.tokens.authenticate(role, presented, peer);
        if let Err(code) = res {
            self.audit.denied_coalesced(
                &format!("auth.{role}"),
                AuditActor::new(role.to_string()).peer(peer),
                peer.ip(),
                json!({ "token_presented": presented.is_some_and(|t| !t.is_empty()) }),
                code,
            );
        }
        res
    }

    /// Verifies a worker handshake token against the token store.
    pub fn verify_worker_token(&self, provided: Option<&str>) -> bool {
        let peer: SocketAddr = "0.0.0.0:0".parse().expect("valid addr");
        self.tokens
            .authenticate(Role::Worker, provided, peer)
            .is_ok()
    }

    /// Verifies a controller handshake token against the token store.
    pub fn verify_ctl_token(&self, provided: Option<&str>, peer: SocketAddr) -> bool {
        self.tokens.authenticate(Role::Ctl, provided, peer).is_ok()
    }

    /// Verifies a legacy `hello` token against the token store.
    pub fn verify_legacy_token(&self, provided: Option<&str>) -> bool {
        let peer: SocketAddr = "0.0.0.0:0".parse().expect("valid addr");
        self.tokens
            .authenticate(Role::Client, provided, peer)
            .is_ok()
    }

    /// Attempts a non-blocking acquisition of a global ACP slot.
    pub fn try_acquire_acp_slot(&self) -> Option<OwnedSemaphorePermit> {
        self.acp_slots.clone().try_acquire_owned().ok()
    }

    /// Queues (FIFO) for an ACP slot; `None` if none frees up within `wait`.
    pub async fn acquire_acp_slot(&self, wait: Duration) -> Option<OwnedSemaphorePermit> {
        tokio::time::timeout(wait, self.acp_slots.clone().acquire_owned())
            .await
            .ok()?
            .ok()
    }

    /// G10: maximum enrollment/activation attempts per IP per minute.
    pub const MAX_ENROLL_ATTEMPTS_PER_MIN: u32 = 30;

    /// G10: whether `ip` may attempt another worker enrollment / activation now.
    /// Records the attempt when allowed; prunes stale entries when the map grows.
    pub fn check_enroll_rate(&self, ip: IpAddr) -> bool {
        const WINDOW: Duration = Duration::from_secs(60);
        let now = Instant::now();
        let mut attempts = self
            .enroll_attempts
            .lock()
            .expect("enroll rate lock poisoned");
        if attempts.len() > 10_000 {
            attempts.retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
        }
        let entry = attempts.entry(ip).or_insert((now, 0));
        if now.duration_since(entry.0) >= WINDOW {
            *entry = (now, 1);
            return true;
        }
        let limit = ProfileDefaults::of(self.settings.get().profile)
            .enroll_per_min
            .min(Self::MAX_ENROLL_ATTEMPTS_PER_MIN);
        if entry.1 >= limit {
            return false;
        }
        entry.1 = entry.1.saturating_add(1);
        true
    }

    /// Whether `ip` may initiate another `worker --pair` attempt now (5/min sliding window).
    pub fn check_pair_rate(&self, ip: IpAddr) -> bool {
        const WINDOW: Duration = Duration::from_secs(60);
        let now = Instant::now();
        let mut attempts = self.pair_attempts.lock().expect("pair rate lock poisoned");
        if attempts.len() > 10_000 {
            attempts.retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
        }
        let entry = attempts.entry(ip).or_insert((now, 0));
        if now.duration_since(entry.0) >= WINDOW {
            *entry = (now, 1);
            return true;
        }
        if entry.1 >= PAIR_MAX_ATTEMPTS_PER_MIN {
            return false;
        }
        entry.1 = entry.1.saturating_add(1);
        true
    }

    /// Lists all active pending device-pairing requests.
    pub fn list_pairings(&self) -> Vec<PairingView> {
        self.pairings.list()
    }

    /// Validates a fleet task ticket and claims an ACP slot plus a kill-signal receiver and token attribution.
    pub fn claim_fleet_ticket(
        &self,
        task_id: &str,
        ticket: &str,
    ) -> Result<
        (
            String,
            TicketSlotGuard,
            watch::Receiver<bool>,
            String,
            String,
        ),
        &'static str,
    > {
        let mut tasks = self.tasks.lock().expect("tasks lock poisoned");
        let Some(entry) = tasks.get_mut(task_id) else {
            return Err("invalid ticket");
        };
        if !constant_time_eq(entry.ticket.as_bytes(), ticket.as_bytes()) {
            return Err("invalid ticket");
        }
        if entry.acp_count.load(Ordering::Acquire) >= self.cfg.max_acp_per_task {
            return Err("busy");
        }

        let permit = if let Some(first) = entry.first_slot.take() {
            first
        } else {
            match self.acp_slots.clone().try_acquire_owned() {
                Ok(p) => p,
                Err(_) => return Err("busy"),
            }
        };

        entry.acp_count.fetch_add(1, Ordering::AcqRel);
        entry.acp_kills.retain(|tx| !tx.is_closed());
        let (kill_tx, kill_rx) = watch::channel(false);
        entry.acp_kills.push(kill_tx);
        let guard = TicketSlotGuard {
            permit: Some(permit),
            active_acp: Arc::clone(&entry.acp_count),
            slot_freed: Arc::clone(&entry.slot_freed),
        };
        Ok((
            entry.worker_id.clone(),
            guard,
            kill_rx,
            entry.token_id.clone(),
            entry.token_name.clone(),
        ))
    }

    /// Like [`Self::claim_fleet_ticket`], but waits up to `wait` for a transiently busy slot to be
    /// released (e.g. while an aborted/previous ACP session for the same task is tearing down on
    /// quota failover or between sequential subagent calls).
    pub async fn claim_fleet_ticket_wait(
        &self,
        task_id: &str,
        ticket: &str,
        wait: Duration,
    ) -> Result<
        (
            String,
            TicketSlotGuard,
            watch::Receiver<bool>,
            String,
            String,
        ),
        &'static str,
    > {
        if wait.is_zero() {
            return self.claim_fleet_ticket(task_id, ticket);
        }
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let notify = {
                let tasks = self.tasks.lock().expect("tasks lock poisoned");
                tasks.get(task_id).map(|e| Arc::clone(&e.slot_freed))
            };
            let notified = notify.as_ref().map(|n| n.notified());
            tokio::pin!(notified);
            if let Some(fut) = notified.as_mut().as_pin_mut() {
                fut.enable();
            }
            match self.claim_fleet_ticket(task_id, ticket) {
                Ok(claimed) => return Ok(claimed),
                Err("busy") => {
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        return Err("busy");
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    let poll_slice = remaining.min(Duration::from_millis(25));
                    match notified.as_pin_mut() {
                        Some(fut) => {
                            let _ = tokio::time::timeout(poll_slice, fut).await;
                        }
                        None => {
                            tokio::time::sleep(poll_slice).await;
                        }
                    }
                }
                Err(other) => return Err(other),
            }
        }
    }

    /// Returns `(active, max)` global ACP slot counts.
    pub fn acp_counts(&self) -> (usize, usize) {
        let max = self.cfg.max_acp.max(1);
        let active = max.saturating_sub(self.acp_slots.available_permits());
        (active, max)
    }

    /// Returns all currently connected workers matching `selector`, sorted by worker id.
    pub fn matching_workers(&self, selector: &Selector) -> Vec<Arc<WorkerHandle>> {
        let mut list = self.snapshot_workers(selector);
        list.sort_by(|a, b| a.info.id.cmp(&b.info.id));
        list
    }

    /// Generates a unique task/exec/bulk id with the given prefix using `task_seq`.
    pub fn next_task_id(&self, prefix: &str) -> String {
        let seq = self.task_seq.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{seq}")
    }

    fn snapshot_workers(&self, selector: &Selector) -> Vec<Arc<WorkerHandle>> {
        let workers = self.workers.lock().expect("workers lock poisoned");
        workers
            .values()
            .filter(|w| selector.matches(&w.eff_info()))
            .cloned()
            .collect()
    }

    fn remove_task(&self, task_id: &str) -> Option<TaskEntry> {
        let mut tasks = self.tasks.lock().expect("tasks lock poisoned");
        let removed = tasks.remove(task_id);
        if removed.is_some() {
            self.approvals
                .lock()
                .expect("approvals lock poisoned")
                .retain(|_, a| a.task_id != task_id);
        }
        removed
    }

    /// F24: marks task-history rows and waiting task entries as interrupted after a worker
    /// restart. Returns the number of history rows changed.
    pub fn mark_interrupted_tasks(&self, worker_id: &str, conn_id: u64, params: &Value) -> usize {
        let tasks = params
            .get("tasks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let reason = params
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("restart");
        let mut changed = 0usize;
        for task in tasks {
            let Some(id) = task.get("id").and_then(Value::as_str) else {
                continue;
            };
            let tail = task
                .get("tail")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(TASK_SUMMARY_MAX_CHARS)
                .collect::<String>();
            let matches_worker = self
                .history
                .get(id)
                .is_some_and(|rec| rec.workers.iter().any(|w| w == worker_id));
            if !matches_worker {
                continue;
            }
            let updated = self.history.finish(id, "aborted", |rec| {
                rec.stop_reason = Some("interrupted".to_string());
                rec.error = Some(format!("task interrupted: worker restarted ({reason})"));
                if !tail.is_empty() {
                    if !rec.summary.is_empty() {
                        rec.summary.push_str(" | ");
                    }
                    rec.summary.push_str(&tail);
                }
            });
            if !updated {
                continue;
            }
            changed += 1;
            let interrupted_data = json!({ "task_id": id, "worker": worker_id, "reason": reason });
            self.rmm
                .webhooks
                .emit("task.interrupted", interrupted_data.clone());
            self.emit_fleet_event(FleetEvent::RmmAlert {
                event: "task.interrupted".to_string(),
                data: interrupted_data,
                ts_ms: now_ms(),
            });
            self.audit.ok(
                "task.interrupted",
                AuditActor::system(),
                Some(worker_id.to_string()),
                json!({
                    "task_id": id,
                    "reason": reason,
                    "tail": tail,
                }),
            );
            let mut live = self.tasks.lock().expect("tasks lock poisoned");
            if let Some(entry) = live.get_mut(id)
                && entry.worker_id == worker_id
                && entry.worker_conn_id == conn_id
                && let Some(done_tx) = entry.done.take()
            {
                let _ = done_tx.send(json!({
                    "task_id": id,
                    "interrupted": true,
                    "stop_reason": "interrupted",
                    "error": "task interrupted: worker restarted",
                }));
            }
        }
        changed
    }

    fn should_audit_pending(&self, worker_id: &str, now: Instant) -> bool {
        let mut map = self
            .pending_audit_last
            .lock()
            .expect("pending_audit_last lock poisoned");
        if let Some(last) = map.get(worker_id)
            && now.saturating_duration_since(*last) < PENDING_AUDIT_COALESCE
        {
            return false;
        }
        if map.len() >= 4096 && !map.contains_key(worker_id) {
            map.retain(|_, t| now.saturating_duration_since(*t) < PENDING_AUDIT_COALESCE);
        }
        map.insert(worker_id.to_string(), now);
        true
    }
}

/// Context for the `fleet.prompt.start` audit record, written once the target worker is
/// known and in scope.
pub struct PromptStartAudit {
    pub actor: AuditActor,
    pub target: Option<String>,
    pub detail: Value,
}

/// Who started a fleet prompt task.
///
/// Controller disconnect cleanup only cancels `Ctl(conn_id)` tasks of that connection; tasks
/// started from the admin panel (`Admin`) survive the short-lived HTTP request that created them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum TaskOwner {
    Ctl(u64),
    Admin(u64),
}

/// Who is asking to cancel a task; see [`FleetState::cancel_task`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelAuthority {
    /// A fleet controller (`fleet/cancel`): may cancel controller-owned tasks only.
    Ctl,
    /// Admin panel at `operator` level: may cancel admin-owned tasks only.
    AdminOperator,
    /// Admin panel at `admin` level: may cancel any task.
    AdminFull,
}

/// Parsed `fleet/prompt` request (shared by the ctl RPC and the admin HTTP API).
#[derive(Debug, Clone)]
pub struct PromptRequest {
    pub selector: String,
    pub prompt: String,
    pub backend: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub timeout_secs: u64,
    pub queue_secs: u64,
    pub show_thoughts: bool,
    pub advisor: Option<AdvisorPolicy>,
    pub resume_session: Option<String>,
}

impl PromptRequest {
    /// Parses `fleet/prompt` params (`selector` and `prompt` are required).
    pub fn from_params(params: &Value) -> std::result::Result<Self, (i64, String)> {
        let text = |key: &str| {
            params
                .get(key)
                .and_then(Value::as_str)
                .map(ToString::to_string)
        };
        let selector = text("selector")
            .ok_or_else(|| (ERR_INVALID_PARAMS, "missing `selector`".to_string()))?;
        let prompt =
            text("prompt").ok_or_else(|| (ERR_INVALID_PARAMS, "missing `prompt`".to_string()))?;
        let advisor: Option<AdvisorPolicy> = match params.get("advisor") {
            None | Some(Value::Null) => None,
            Some(val) => Some(
                serde_json::from_value(val.clone())
                    .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid `advisor` policy: {e}")))?,
            ),
        };
        let resume_session = match text("resume_session")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            Some(sid) => {
                validate_session_id(&sid)
                    .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid `resume_session`: {e}")))?;
                Some(sid)
            }
            None => None,
        };
        Ok(Self {
            selector,
            prompt,
            backend: text("backend"),
            model: text("model"),
            reasoning: text("reasoning"),
            timeout_secs: params
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(1800),
            queue_secs: params
                .get("queue_secs")
                .and_then(Value::as_u64)
                .unwrap_or(30),
            show_thoughts: params
                .get("show_thoughts")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            advisor,
            resume_session,
        })
    }
}

/// A started prompt task. Take the event stream with [`TaskHandle::take_events`], then
/// [`TaskHandle::wait`] for the final result. Dropping an unfinished handle cancels the task.
pub struct TaskHandle {
    pub task_id: String,
    pub worker_id: String,
    events: Option<mpsc::Receiver<Value>>,
    state: Arc<FleetState>,
    worker: Arc<WorkerHandle>,
    done_rx: Option<oneshot::Receiver<Value>>,
    dropped: Arc<AtomicU64>,
    timeout_secs: u64,
    finished: bool,
    _active_guard: ActiveTaskGuard,
}

impl TaskHandle {
    /// Takes the raw worker event stream (`fleet/event` payloads). Returns an empty, closed
    /// receiver on the second call.
    pub fn take_events(&mut self) -> mpsc::Receiver<Value> {
        self.events.take().unwrap_or_else(|| mpsc::channel(1).1)
    }

    /// Number of worker events dropped because the event channel was full.
    pub fn dropped_events(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Waits for the task to finish (worker `fleet/task_done`, disconnect, cancel or timeout).
    /// When `timeout_secs == 0`, no timeout deadline is enforced.
    pub async fn wait(self) -> std::result::Result<Value, (i64, String)> {
        self.wait_with_grace(Duration::from_secs(15)).await
    }

    pub(crate) async fn wait_with_grace(
        mut self,
        grace: Duration,
    ) -> std::result::Result<Value, (i64, String)> {
        let done_rx = self.done_rx.take().expect("wait called once");
        let res = if self.timeout_secs == 0 {
            Ok(done_rx.await)
        } else {
            let deadline = Duration::from_secs(self.timeout_secs).saturating_add(grace);
            tokio::time::timeout(deadline, done_rx).await
        };
        self.finished = true;
        let _ = self.state.finish_task(&self.task_id);
        match res {
            Err(_) => {
                send_worker_cancel(&self.worker, &self.task_id);
                Err((
                    ERR_TIMEOUT,
                    format!("fleet task `{}` timed out", self.task_id),
                ))
            }
            Ok(Err(_)) => Err((
                ERR_WORKER_DISCONNECTED,
                "worker disconnected before task completion".to_string(),
            )),
            Ok(Ok(done_val)) => {
                if done_val
                    .get("disconnected")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    let msg = done_val
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("worker disconnected")
                        .to_string();
                    return Err((ERR_WORKER_DISCONNECTED, msg));
                }
                Ok(json!({
                    "task_id": self.task_id,
                    "worker": self.worker_id,
                    "workers": [self.worker_id],
                    "stop_reason": done_val.get("stop_reason").cloned().unwrap_or(Value::Null),
                    "error": done_val.get("error").cloned().unwrap_or(Value::Null),
                    "duration_ms": done_val.get("duration_ms").cloned().unwrap_or(Value::Null),
                    "session_id": done_val.get("session_id").cloned().unwrap_or(Value::Null),
                    "dropped_events": self.dropped.load(Ordering::Relaxed),
                }))
            }
        }
    }
}

impl Drop for TaskHandle {
    fn drop(&mut self) {
        if !self.finished && self.state.finish_task(&self.task_id) {
            send_worker_cancel(&self.worker, &self.task_id);
        }
    }
}

/// Server-side routing entry for a running `fleet/exec_stream` command.
struct ExecEntry {
    worker_id: String,
    worker_conn_id: u64,
    is_main_origin: bool,
    tx: mpsc::Sender<ExecEvent>,
    /// Bytes dropped on the server (consumer too slow) not yet reported as a gap.
    pending_gap: Arc<AtomicU64>,
    /// `fleet/exec_out` notifications routed to this entry (delivered or turned into a gap).
    /// The exec task compares it with the worker's `chunks` count before finalizing.
    received: Arc<AtomicU64>,
}

/// Incremental output of a streamed exec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecEvent {
    /// `stream` is `stdout` or `stderr`.
    Out { stream: String, data: Vec<u8> },
    /// `bytes` of output were dropped (worker or server buffer full, or output cap reached).
    Gap { bytes: u64 },
}

/// Final result of a streamed exec (also produced for old workers via the shell tool).
#[derive(Debug, Clone, Serialize)]
pub struct ExecResult {
    pub exec_id: String,
    pub worker: String,
    /// `ok`, `failed`, `timeout`, `cancelled`, `denied`, `busy`, `offline`.
    pub status: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub error: Option<String>,
    pub dropped_bytes: u64,
    /// False when the worker lacks `caps.exec_stream` and the output arrived in one piece.
    pub streamed: bool,
}

/// A running streamed exec: read [`ExecHandle::events`] until it closes, then await `done`.
pub struct ExecHandle {
    pub exec_id: String,
    pub worker_id: String,
    pub events: mpsc::Receiver<ExecEvent>,
    pub done: oneshot::Receiver<ExecResult>,
}

/// Parameters of [`FleetState::start_exec`].
#[derive(Debug, Clone)]
pub struct ExecRequest {
    pub command: String,
    pub cwd: Option<String>,
    pub timeout_ms: u64,
    pub max_bytes: u64,
}

const EXEC_EVENT_BOUND: usize = 256;

/// Server-side routing entry for an open or detached interactive PTY shell.
struct ShellEntry {
    worker_id: String,
    worker_conn_id: u64,
    /// `None` when detached; `Some` while a primary admin WebSocket is attached.
    tx: Option<mpsc::Sender<ShellEvent>>,
    owner_token_id: String,
    owner_name: String,
    sandbox: String,
    pid: Option<i64>,
    started_ms: u64,
    detached_since_ms: Option<u64>,
    generation: u64,
    viewers: Vec<(u64, mpsc::Sender<ShellEvent>)>,
}

/// Public view of an active (attached or detached) interactive PTY shell on a worker.
#[derive(Debug, Clone, Serialize)]
pub struct ShellView {
    pub shell_id: String,
    pub worker_id: String,
    pub owner_name: String,
    pub attached: bool,
    pub detached_since_ms: Option<u64>,
    pub started_ms: u64,
    pub sandbox: String,
    pub viewers: usize,
}

/// Events streamed from a remote PTY shell on a worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellEvent {
    Output(Vec<u8>),
    Exit { code: Option<i32>, reason: String },
}

/// Handle to an open interactive PTY shell on a connected worker.
pub struct ShellHandle {
    pub shell_id: String,
    pub worker_id: String,
    pub sandbox: String,
    pub pid: Option<i64>,
    pub events: mpsc::Receiver<ShellEvent>,
}

const MAX_SERVER_SHELLS: usize = 32;
const MAX_SHELL_VIEWERS: usize = 4;
const SHELL_VIEWER_BOUND: usize = 1024;
const SHELL_DETACHED_TTL: Duration = Duration::from_secs(3600);
/// Output chunks buffered per shell. Bytes are bounded by the worker credit window
/// (SHELL_CREDIT_WINDOW), so this only needs to be large enough for many tiny chunks
/// (interactive echo) never to overflow while the WebSocket lags.
const SHELL_EVENT_BOUND: usize = 8192;
const SHELL_OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const SHELL_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn parse_rpc_error(err: &anyhow::Error) -> (i64, String) {
    let msg = err.to_string();
    if let Some(rest) = msg.strip_prefix("RPC error ")
        && let Some((code_str, reason)) = rest.split_once(": ")
        && let Ok(code) = code_str.parse::<i64>()
    {
        return (code, reason.to_string());
    }
    if msg.contains("EOF") || msg.contains("closed") {
        (ERR_WORKER_DISCONNECTED, msg)
    } else {
        (-32000, msg)
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests;
