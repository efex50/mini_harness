use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use futures_util::task::AtomicWaker;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinSet;

use super::tunnels::{TunnelEvent, TunnelRequest};
use crate::fleet::audit::{AuditActor, AuditLog, truncate_detail};
use crate::fleet::health::{WorkerHealth, health_level};
use crate::fleet::hints::with_hint;
use crate::fleet::identity;
use crate::fleet::inventory::{
    IdentityStatus, WorkerInventory, WorkerInventoryView, WorkerRecord, default_inventory_path_for,
    normalize_tags,
};
use crate::fleet::proto::TUNNEL_OPEN;
use crate::fleet::proto::{
    APPROVAL_DEFAULT_TIMEOUT_SECS, APPROVAL_MAX_PENDING, APPROVAL_MAX_PENDING_PER_TASK,
    APPROVAL_MAX_TIMEOUT_SECS, APPROVAL_MIN_TIMEOUT_SECS, APPROVAL_SUMMARY_MAX_CHARS,
    APPROVAL_TITLE_MAX_CHARS, AdvisorPolicy, AuthChallenge, AuthResponse, CancelTaskParams,
    ControlAction, CtlHello, ERR_ACP_CAPACITY, ERR_DENIED, ERR_INVALID_PARAMS,
    ERR_METHOD_NOT_FOUND, ERR_NO_WORKERS, ERR_TARGET_EXISTS, ERR_TIMEOUT, ERR_WORKER_BUSY,
    ERR_WORKER_DISCONNECTED, FILE_CHUNK_BYTES, FILE_DOWNLOAD_MAX_BYTES, FILE_UPLOAD_MAX_BYTES,
    FLEET_PROTO_VERSION, FileWriteParams, FleetServerConfig, PermissionRequestParams,
    RunTaskParams, SESSIONS_LIST_MAX, Selector, ToolCallParams, WORKER_AUTH_ACTIVATE,
    WORKER_AUTH_ED25519, WORKER_AUTH_ROTATE, Welcome, WorkerCaps, WorkerHello, WorkerInfo,
    WorkerView, b64_decode, b64_encode, constant_time_eq, digest_hex, parse_shell_exit_code,
    random_hex, random_hex_secure, read_line_capped, validate_session_id, validate_upload_id,
    validate_worker_id,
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
    Role, TokenScope, TokenStatus, TokenStore, TokenView,
};
use crate::profile::ProfileDefaults;
use crate::rpc::{IncomingRequest, RpcClient};
use crate::server_settings::{ServerSettings, SettingsStore};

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
    /// Persistent fleet task history (F12).
    pub history: Arc<TaskHistory>,
    /// Persistent parameterized runbooks (F14).
    pub runbooks: Arc<RunbookStore>,
    /// Inventory details, jobs, webhooks, usage, groups and SSO (R7-R11, F20, F22).
    pub rmm: Arc<crate::fleet::rmm::Rmm>,
    /// Signs task leases (G15); persisted next to the token store.
    pub(super) lease_key: super::leases::LeaseKey,
    workers: std::sync::Mutex<HashMap<String, Arc<WorkerHandle>>>,
    tasks: std::sync::Mutex<HashMap<String, TaskEntry>>,
    approvals: std::sync::Mutex<HashMap<String, ApprovalEntry>>,
    execs: std::sync::Mutex<HashMap<String, ExecEntry>>,
    shells: std::sync::Mutex<HashMap<String, ShellEntry>>,
    /// Port-forward tunnels (R1).
    pub(super) tunnels: super::tunnels::TunnelRegistry,
    pending_audit_last: std::sync::Mutex<HashMap<String, Instant>>,
    /// G10: per-IP sliding window for worker enrollment / activation attempts.
    enroll_attempts: std::sync::Mutex<HashMap<IpAddr, (Instant, u32)>>,
    acp_slots: Arc<Semaphore>,
    conn_seq: AtomicU64,
    task_seq: AtomicU64,
}

/// Unified administrative facade shared by the TCP fleet server and HTTP web admin panel.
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

    fn health_snapshot(&self) -> Option<(WorkerHealth, u64)> {
        self.health.lock().expect("health lock poisoned").clone()
    }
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
    reply: oneshot::Sender<bool>,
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

struct TaskEntry {
    worker_id: String,
    worker_conn_id: u64,
    token_id: String,
    token_name: String,
    ticket: String,
    owner: TaskOwner,
    first_slot: Option<OwnedSemaphorePermit>,
    acp_count: usize,
    acp_kills: Vec<watch::Sender<bool>>,
    events: mpsc::Sender<Value>,
    done: Option<oneshot::Sender<Value>>,
    dropped: Arc<AtomicU64>,
}

struct ActiveTaskGuard {
    worker: Arc<WorkerHandle>,
}

impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        self.worker.active_tasks.fetch_sub(1, Ordering::SeqCst);
    }
}

impl FleetState {
    /// Creates a new fleet registry, returning an error if loading `cfg.token_store_path` fails.
    pub fn try_new(cfg: FleetServerConfig, fallback_token: Option<String>) -> Result<Self> {
        let max_acp = cfg.max_acp.max(1);
        let tokens = Arc::new(TokenStore::new(
            cfg.token_store_path.clone(),
            fallback_token,
            cfg.worker_token.clone(),
            cfg.ctl_token.clone(),
        )?);
        let audit = Arc::new(match cfg.audit_log_path.as_ref() {
            Some(path) => AuditLog::open(path)?,
            None => AuditLog::memory(),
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
        Ok(Self {
            cfg,
            settings,
            internal_fleet_addr: OnceLock::new(),
            tokens,
            registry,
            audit,
            inventory,
            history,
            runbooks,
            rmm,
            lease_key,
            workers: std::sync::Mutex::new(HashMap::new()),
            tasks: std::sync::Mutex::new(HashMap::new()),
            approvals: std::sync::Mutex::new(HashMap::new()),
            execs: std::sync::Mutex::new(HashMap::new()),
            shells: std::sync::Mutex::new(HashMap::new()),
            tunnels: Default::default(),
            pending_audit_last: std::sync::Mutex::new(HashMap::new()),
            enroll_attempts: std::sync::Mutex::new(HashMap::new()),
            acp_slots: Arc::new(Semaphore::new(max_acp)),
            conn_seq: AtomicU64::new(1),
            task_seq: AtomicU64::new(now_ms().max(1)),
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

    /// Validates a fleet task ticket and claims an ACP slot plus a kill-signal receiver and token attribution.
    pub fn claim_fleet_ticket(
        &self,
        task_id: &str,
        ticket: &str,
    ) -> Result<
        (
            String,
            OwnedSemaphorePermit,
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
        if entry.acp_count >= self.cfg.max_acp_per_task {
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

        entry.acp_count += 1;
        let (kill_tx, kill_rx) = watch::channel(false);
        entry.acp_kills.push(kill_tx);
        Ok((
            entry.worker_id.clone(),
            permit,
            kill_rx,
            entry.token_id.clone(),
            entry.token_name.clone(),
        ))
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
            self.rmm.webhooks.emit(
                "task.interrupted",
                json!({ "task_id": id, "worker": worker_id, "reason": reason }),
            );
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

impl AdminCore {
    /// Lists all managed and synthetic CLI tokens enriched with live connection counts and labels.
    pub fn list_tokens(&self) -> Vec<TokenView> {
        let conns = self.registry.list();
        let mut by_token: HashMap<String, Vec<String>> = HashMap::new();
        for conn in conns {
            by_token
                .entry(conn.token_id)
                .or_default()
                .push(conn.kind.token_connected_label());
        }

        let mut views = self.tokens.list();
        for view in &mut views {
            if let Some(ids) = by_token.remove(&view.id) {
                view.active_connections = ids.len();
                view.connected_ids = ids;
            }
        }
        views
    }

    /// Creates a new managed token and notifies live event subscribers.
    pub fn create_token(&self, name: &str, role: Role) -> Result<CreatedToken> {
        self.create_token_with(name, role, CreateTokenOpts::default())
    }

    /// Creates a managed token with optional TTL / ctl scope.
    pub fn create_token_with(
        &self,
        name: &str,
        role: Role,
        opts: CreateTokenOpts,
    ) -> Result<CreatedToken> {
        let created = self.tokens.create_with(name, role, opts)?;
        self.registry
            .notify_token_changed(&created.view.id, "active");
        Ok(created)
    }

    /// Creates a G13 worker activation token and notifies live event subscribers.
    pub fn create_activation_token(
        &self,
        name: &str,
        opts: ActivationTokenOpts,
    ) -> Result<CreatedToken> {
        let created = self.tokens.create_activation(name, opts)?;
        self.registry
            .notify_token_changed(&created.view.id, "active");
        Ok(created)
    }

    /// Creates an explicit debug-unlimited token (always sets `debug_unlimited = true`)
    /// and notifies live event subscribers.
    pub fn create_debug_token(
        &self,
        name: &str,
        role: Role,
        opts: CreateTokenOpts,
    ) -> Result<CreatedToken> {
        let mut created = self.tokens.create_with(name, role, opts)?;
        created.view = self.tokens.set_debug_unlimited(&created.view.id)?;
        self.registry
            .notify_token_changed(&created.view.id, "active");
        Ok(created)
    }

    /// Kicks live connections of managed tokens that expired at `now` (unix seconds) and audits
    /// each as `token.expired`. Returns `(token_id, kicked)` for every token handled that is
    /// either newly reported or still had live connections.
    pub fn sweep_expired_tokens(&self, now: u64) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        for id in self.tokens.expired_active_ids(now) {
            // G12: an expired token must also stop tasks it started.
            self.fleet.cancel_tasks_of_token(&id);
            self.fleet.close_tunnels_of_token(&id);
            let kicked = self.registry.kick_token(&id);
            let first = self.tokens.mark_expiry_reported(&id);
            if !first && kicked == 0 {
                continue;
            }
            let (name, expires_at) = self.tokens.expiry_info(&id).unwrap_or_default();
            self.audit.ok(
                "token.expired",
                AuditActor::system(),
                Some(id.clone()),
                json!({ "name": name, "expires_at": expires_at, "kicked": kicked }),
            );
            self.registry.notify_token_changed(&id, "expired");
            out.push((id, kicked));
        }
        out
    }

    /// Spawns the periodic expiry sweep (runs until the returned handle is aborted).
    pub fn spawn_expiry_sweep(&self, interval: Duration) -> tokio::task::JoinHandle<()> {
        let core = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                core.sweep_expired_tokens(now_unix_secs());
                core.enforce_audit_retention();
            }
        })
    }

    /// Deletes rotated audit files older than the configured retention (U2).
    pub fn enforce_audit_retention(&self) {
        let days = u64::from(self.fleet.settings.get().audit_retention_days);
        if days > 0 {
            self.audit.prune_rotated(Duration::from_secs(days * 86_400));
        }
    }

    /// Extends a token's expiry (U10). With `rotate` a new secret is returned and live
    /// connections using the old one are dropped.
    pub fn renew_token(
        &self,
        id: &str,
        ttl_secs: u64,
        rotate: bool,
    ) -> Result<(TokenView, Option<String>, usize)> {
        let (_, secret) = self.tokens.renew(id, ttl_secs, rotate)?;
        let kicked = if rotate {
            self.fleet.cancel_tasks_of_token(id);
            self.fleet.close_tunnels_of_token(id);
            self.registry.kick_token(id)
        } else {
            0
        };
        self.registry.notify_token_changed(id, "active");
        let view = self
            .list_tokens()
            .into_iter()
            .find(|v| v.id == id)
            .ok_or_else(|| anyhow::anyhow!("token `{id}` not found after renew"))?;
        Ok((view, secret, kicked))
    }

    /// Freezes a token, immediately kicks all live connections using it, cancels running
    /// tasks it started (G12), and returns `(view, kicked)`.
    pub fn freeze_token(&self, id: &str) -> Result<(TokenView, usize)> {
        self.tokens.set_status(id, TokenStatus::Frozen)?;
        self.fleet.cancel_tasks_of_token(id);
        self.fleet.close_tunnels_of_token(id);
        let kicked = self.registry.kick_token(id);
        self.registry.notify_token_changed(id, "frozen");
        let view = self
            .list_tokens()
            .into_iter()
            .find(|v| v.id == id)
            .ok_or_else(|| anyhow::anyhow!("token `{id}` not found after freeze"))?;
        Ok((view, kicked))
    }

    /// Unfreezes a token, allowing new connections to authenticate with it.
    pub fn unfreeze_token(&self, id: &str) -> Result<TokenView> {
        self.tokens.set_status(id, TokenStatus::Active)?;
        self.registry.notify_token_changed(id, "active");
        self.list_tokens()
            .into_iter()
            .find(|v| v.id == id)
            .ok_or_else(|| anyhow::anyhow!("token `{id}` not found after unfreeze"))
    }

    /// Permanently revokes a managed token, kicks all live connections using it, cancels
    /// running tasks it started (G12), and returns `(view, kicked)`.
    pub fn revoke_token(&self, id: &str) -> Result<(TokenView, usize)> {
        self.tokens.set_status(id, TokenStatus::Revoked)?;
        self.fleet.cancel_tasks_of_token(id);
        self.fleet.close_tunnels_of_token(id);
        let kicked = self.registry.kick_token(id);
        self.registry.notify_token_changed(id, "revoked");
        let view = self
            .list_tokens()
            .into_iter()
            .find(|v| v.id == id)
            .ok_or_else(|| anyhow::anyhow!("token `{id}` not found after revoke"))?;
        Ok((view, kicked))
    }

    /// Lists all active connections, enriching worker entries with live `WorkerHandle` metrics.
    pub fn list_connections(&self) -> Vec<ConnView> {
        let conns = self.registry.list();
        let worker_by_conn: HashMap<u64, Arc<WorkerHandle>> = {
            let workers = self.fleet.workers.lock().expect("workers lock poisoned");
            workers
                .values()
                .map(|w| (w.conn_id, Arc::clone(w)))
                .collect()
        };

        conns
            .into_iter()
            .map(|snap| {
                let mut view = snap.to_base_view();
                if matches!(snap.kind, ConnKind::Worker { .. })
                    && let Some(w) = worker_by_conn.get(&snap.conn_id)
                {
                    let (status, rtt_ms, active_tasks, inflight) = worker_metrics(w);
                    view.status = status;
                    view.rtt_ms = rtt_ms;
                    view.active_tasks = active_tasks;
                    view.inflight = inflight;
                    view.tags = w.effective_tags();
                    view.os = Some(w.info.os.clone());
                    view.arch = Some(w.info.arch.clone());
                    view.permission = Some(w.info.permission.clone());
                    view.cwd = Some(w.info.cwd.clone());
                }
                view
            })
            .collect()
    }

    /// Immediately terminates a live connection by `conn_id`.
    pub fn disconnect_connection(&self, conn_id: u64) -> bool {
        self.registry.kick(conn_id)
    }

    /// Returns a summary JSON snapshot of active connections, tokens, and ACP capacity.
    pub fn overview(&self) -> Value {
        let conns = self.registry.list();
        let mut workers = 0usize;
        let mut clients = 0usize;
        let mut controllers = 0usize;
        for c in conns {
            match c.kind {
                ConnKind::Worker { .. } => workers += 1,
                ConnKind::Client { .. } => clients += 1,
                ConnKind::Ctl { .. } => controllers += 1,
                ConnKind::FleetSidecar { .. } | ConnKind::AdminAgent => {}
            }
        }

        let tokens = self.tokens.list();
        let mut tokens_active = 0usize;
        let mut tokens_frozen = 0usize;
        let mut tokens_revoked = 0usize;
        for tok in tokens {
            match tok.status {
                TokenStatus::Active => tokens_active += 1,
                TokenStatus::Frozen => tokens_frozen += 1,
                TokenStatus::Revoked => tokens_revoked += 1,
            }
        }

        let (active_acp, max_acp) = self.fleet.acp_counts();
        let known = self.list_workers();
        let workers_known = known.len();
        let workers_pending = known.iter().filter(|w| !w.approved).count();
        let workers_offline = known.iter().filter(|w| w.approved && !w.online).count();
        // TODO(F8 follow-up): self-update with signed binaries (checksum + ed25519 + rollback);
        // for now a version mismatch is only reported, never fixed.
        let workers_version_mismatch = known.iter().filter(|w| w.version_mismatch).count();
        json!({
            "workers": workers,
            "workers_known": workers_known,
            "workers_offline": workers_offline,
            "workers_pending": workers_pending,
            "workers_version_mismatch": workers_version_mismatch,
            "server_version": env!("CARGO_PKG_VERSION"),
            "clients": clients,
            "controllers": controllers,
            "tokens_active": tokens_active,
            "tokens_frozen": tokens_frozen,
            "tokens_revoked": tokens_revoked,
            "acp": {
                "active": active_acp,
                "max": max_acp,
            }
        })
    }

    /// Known workers (online and offline) merged with live metrics.
    pub fn list_workers(&self) -> Vec<WorkerInventoryView> {
        let now = now_unix_secs();
        let live: HashMap<String, Arc<WorkerHandle>> = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .clone();
        self.fleet
            .inventory
            .list()
            .into_iter()
            .map(|rec| {
                let mut view = build_inventory_view(&rec, live.get(&rec.id), now);
                view.health_history = self.fleet.rmm.health.get(&rec.id);
                view
            })
            .collect()
    }

    /// Updates admin tag overrides / notes and refreshes the live worker's effective tags.
    /// Returns `Ok(None)` for an unknown worker id.
    pub fn patch_worker(
        &self,
        id: &str,
        extra_tags: Option<&[String]>,
        removed_tags: Option<&[String]>,
        notes: Option<&str>,
    ) -> Result<Option<WorkerInventoryView>> {
        let Some(rec) = self
            .fleet
            .inventory
            .patch(id, extra_tags, removed_tags, notes)?
        else {
            return Ok(None);
        };
        let live = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned();
        if let Some(h) = live.as_ref() {
            h.set_tags(rec.effective_tags());
        }
        Ok(Some(self.worker_inventory_view(&rec)))
    }

    /// Forgets an offline worker. `Err` carries `(http_status, message)`.
    pub fn forget_worker(&self, id: &str) -> std::result::Result<(), (u16, String)> {
        if self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .contains_key(id)
        {
            return Err((
                409,
                "worker is online; only offline workers can be forgotten".into(),
            ));
        }
        if self.fleet.inventory.forget(id) {
            self.fleet.rmm.health.forget(id);
            self.fleet.rmm.details.forget(id);
            Ok(())
        } else {
            Err((404, format!("worker `{id}` not found")))
        }
    }

    /// Approves a pending worker record. `Err` carries `(http_status, message)`.
    pub fn approve_worker(
        &self,
        id: &str,
    ) -> std::result::Result<WorkerInventoryView, (u16, String)> {
        let Some(rec) = self.fleet.inventory.approve(id) else {
            return Err((404, format!("worker `{id}` not found")));
        };
        let live = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned();
        Ok(build_inventory_view(&rec, live.as_ref(), now_unix_secs()))
    }

    /// Rejects a pending worker by removing its pending inventory record. `Err` carries `(http_status, message)`.
    pub fn reject_worker(&self, id: &str) -> std::result::Result<(), (u16, String)> {
        if self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .contains_key(id)
        {
            return Err((
                409,
                "worker is online; cannot reject an active worker".into(),
            ));
        }
        let Some(rec) = self.fleet.inventory.get(id) else {
            return Err((404, format!("worker `{id}` not found")));
        };
        if rec.approved {
            return Err((409, format!("worker `{id}` is already approved")));
        }
        self.fleet.inventory.forget(id);
        Ok(())
    }

    /// Builds a `WorkerInventoryView` for `rec`, enriched with live connection metrics if online.
    pub fn worker_inventory_view(&self, rec: &WorkerRecord) -> WorkerInventoryView {
        let live = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(&rec.id)
            .cloned();
        let mut view = build_inventory_view(rec, live.as_ref(), now_unix_secs());
        view.health_history = self.fleet.rmm.health.get(&rec.id);
        view
    }

    fn kick_worker_connections(&self, id: &str, reason: &str) -> usize {
        let handle = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned();
        if let Some(ref h) = handle {
            h.note_disconnect(reason);
        }
        // Trigger registry kick first so `handle_worker` sees `kicked_by_registry = true`
        // and aborts the live transport immediately.
        let reg_kicked = self.registry.kick_token(&format!("wid:{id}"));
        if reg_kicked > 0 {
            return reg_kicked;
        }
        if let Some(h) = handle {
            let _ = h.kill.send(true);
            1
        } else {
            0
        }
    }

    /// Freezes a worker's Ed25519 identity and immediately disconnects any live session for `id`.
    pub fn freeze_worker_identity(&self, id: &str) -> Result<Option<(WorkerRecord, usize)>> {
        let Some(rec) = self
            .fleet
            .inventory
            .set_identity_status(id, IdentityStatus::Frozen)?
        else {
            return Ok(None);
        };
        let kicked = self.kick_worker_connections(id, "worker identity frozen by admin");
        Ok(Some((rec, kicked)))
    }

    /// Unfreezes a worker's Ed25519 identity, allowing it to reconnect.
    pub fn unfreeze_worker_identity(&self, id: &str) -> Result<Option<WorkerRecord>> {
        self.fleet
            .inventory
            .set_identity_status(id, IdentityStatus::Active)
    }

    /// Permanently revokes a worker's Ed25519 identity (until reactivated) and kicks live connections.
    pub fn revoke_worker_identity(&self, id: &str) -> Result<Option<(WorkerRecord, usize)>> {
        let Some(rec) = self
            .fleet
            .inventory
            .set_identity_status(id, IdentityStatus::Revoked)?
        else {
            return Ok(None);
        };
        let kicked = self.kick_worker_connections(id, "worker identity revoked by admin");
        Ok(Some((rec, kicked)))
    }

    /// Issues a single-use finite-TTL reactivation token bound to an existing worker ID.
    pub fn create_reactivation_token(
        &self,
        worker_id: &str,
        ttl_secs: u64,
    ) -> Result<Option<CreatedToken>> {
        if self.fleet.inventory.get(worker_id).is_none() {
            return Ok(None);
        }
        let created = self.tokens.create_activation(
            &format!("reactivate-{worker_id}"),
            ActivationTokenOpts {
                ttl_secs: Some(ttl_secs.clamp(60, 86_400)),
                max_uses: Some(1),
                debug_unlimited: false,
                allowed_tags: Vec::new(),
                reactivate_worker_id: Some(worker_id.to_string()),
                require_approval: None,
                enroll_compat: false,
            },
        )?;
        self.registry
            .notify_token_changed(&created.view.id, "active");
        Ok(Some(created))
    }

    /// Updates `approved_tags` for `id` and refreshes any live worker handle's effective tags.
    pub fn patch_worker_approved_tags(
        &self,
        id: &str,
        approved_tags: Option<&[String]>,
    ) -> Result<Option<WorkerRecord>> {
        let Some(rec) = self.fleet.inventory.set_approved_tags(id, approved_tags)? else {
            return Ok(None);
        };
        let live = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned();
        if let Some(h) = live.as_ref() {
            h.set_tags(rec.effective_tags());
        }
        Ok(Some(rec))
    }

    /// Sends `worker/control` to a live worker. `Err` carries `(http_status, message)`.
    pub async fn worker_control(
        &self,
        id: &str,
        action: ControlAction,
    ) -> std::result::Result<Value, (u16, String)> {
        let handle = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned()
            .ok_or_else(|| (404, format!("worker `{id}` is not online")))?;
        if !handle.caps().control {
            return Err((
                409,
                "worker does not accept remote control (old version, or started without --allow-remote-control)"
                    .to_string(),
            ));
        }
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            handle
                .rpc
                .request("worker/control", json!({ "action": action.as_str() })),
        )
        .await
        .map_err(|_| (504, "worker did not answer in time".to_string()))?;
        match res {
            Ok(v) => {
                if let Some(d) = v.get("draining").and_then(Value::as_bool) {
                    handle.draining.store(d, Ordering::Relaxed);
                }
                Ok(v)
            }
            Err(err) => {
                let msg = format!("{err:#}");
                let status = if is_denied_message(&msg) || msg.contains("disabled") {
                    403
                } else {
                    502
                };
                Err((status, msg))
            }
        }
    }

    pub(super) fn live_worker(&self, id: &str) -> Option<Arc<WorkerHandle>> {
        self.fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned()
    }

    /// Sends worker/configure to a live managed worker (U3) and applies the returned tags to
    /// the server's selector view. Err carries (http_status, message).
    pub async fn configure_worker(
        &self,
        id: &str,
        params: Value,
    ) -> std::result::Result<Value, (u16, String)> {
        let handle = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned()
            .ok_or_else(|| (404, format!("worker `{id}` is not online")))?;
        if !handle.info.caps.configure {
            return Err((
                409,
                "worker does not accept panel configuration (start it with --managed and a newer worker)"
                    .to_string(),
            ));
        }
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            handle.rpc.request("worker/configure", params),
        )
        .await
        .map_err(|_| (504, "worker did not answer in time".to_string()))?;
        match res {
            Ok(value) => {
                if let Some(tags) = value.get("tags").and_then(Value::as_array) {
                    let tags: Vec<String> = tags
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect();
                    handle.set_tags(tags);
                }
                let mut caps = handle.caps();
                if let Some(v) = value.get("allow_remote_shell").and_then(Value::as_bool) {
                    caps.shell_pty = v;
                    caps.shell_reattach = v;
                }
                if let Some(v) = value.get("allow_remote_upload").and_then(Value::as_bool) {
                    caps.upload = v;
                }
                if let Some(v) = value.get("allow_remote_control").and_then(Value::as_bool) {
                    caps.control = v;
                }
                if let Some(v) = value.get("max_tasks").and_then(Value::as_u64) {
                    caps.max_tasks = usize::try_from(v).unwrap_or(caps.max_tasks);
                }
                handle.set_caps(caps);
                Ok(value)
            }
            Err(err) => {
                let msg = format!("{err:#}");
                let status = if is_denied_message(&msg) || msg.contains("not managed") {
                    403
                } else {
                    502
                };
                Err((status, msg))
            }
        }
    }

    async fn worker_cap_rpc<F>(
        &self,
        id: &str,
        method: &str,
        params: Value,
        cap_check: F,
        unsupported_msg: &str,
    ) -> std::result::Result<Value, (u16, String)>
    where
        F: FnOnce(&WorkerCaps) -> bool,
    {
        self.worker_cap_rpc_with_timeout(
            id,
            method,
            params,
            Duration::from_secs(10),
            cap_check,
            unsupported_msg,
        )
        .await
    }

    async fn worker_cap_rpc_with_timeout<F>(
        &self,
        id: &str,
        method: &str,
        params: Value,
        timeout: Duration,
        cap_check: F,
        unsupported_msg: &str,
    ) -> std::result::Result<Value, (u16, String)>
    where
        F: FnOnce(&WorkerCaps) -> bool,
    {
        let handle = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned()
            .ok_or_else(|| (404, format!("worker `{id}` is not online")))?;
        let caps = handle.caps();
        if !cap_check(&caps) {
            return Err((409, unsupported_msg.to_string()));
        }
        let res = tokio::time::timeout(timeout, handle.rpc.request(method, params))
            .await
            .map_err(|_| (504, "worker did not answer in time".to_string()))?;
        match res {
            Ok(v) => Ok(v),
            Err(err) => {
                let msg = format!("{err:#}");
                let status = if is_denied_message(&msg)
                    || msg.contains("disabled")
                    || msg.contains("RPC error -32006:")
                {
                    403
                } else if msg.contains("RPC error -32602:") {
                    400
                } else if msg.contains("RPC error -32003:") || msg.contains("RPC error -32009:") {
                    409
                } else {
                    502
                };
                Err((status, msg))
            }
        }
    }

    async fn worker_introspect_rpc(
        &self,
        id: &str,
        method: &str,
        params: Value,
    ) -> std::result::Result<Value, (u16, String)> {
        self.worker_cap_rpc(
            id,
            method,
            params,
            |c| c.introspect,
            "worker does not support process/log introspection (old worker version)",
        )
        .await
    }

    /// Lists saved and active ACP sessions on a live worker (`sessions/list`).
    pub async fn worker_sessions(
        &self,
        id: &str,
        limit: Option<usize>,
    ) -> std::result::Result<Value, (u16, String)> {
        let limit = limit
            .unwrap_or(SESSIONS_LIST_MAX)
            .clamp(1, SESSIONS_LIST_MAX);
        self.worker_cap_rpc(
            id,
            "sessions/list",
            json!({ "limit": limit }),
            |c| c.sessions,
            "worker does not support session management (needs --history enabled and a newer worker)",
        )
        .await
    }

    /// Fetches sanitized transcript entries for `session_id` on a live worker (`sessions/history`).
    pub async fn worker_session_history(
        &self,
        id: &str,
        session_id: &str,
        max_bytes: Option<usize>,
    ) -> std::result::Result<Value, (u16, String)> {
        if let Err(err) = validate_session_id(session_id) {
            return Err((400, format!("invalid session id: {err}")));
        }
        self.worker_cap_rpc(
            id,
            "sessions/history",
            json!({
                "session_id": session_id,
                "max_bytes": max_bytes,
            }),
            |c| c.sessions,
            "worker does not support session management (needs --history enabled and a newer worker)",
        )
        .await
    }

    /// Queries a live worker's log ring buffer (`worker/logs`) with a 10 s timeout.
    pub async fn worker_logs(
        &self,
        id: &str,
        since_ts_ms: Option<u64>,
        limit: Option<usize>,
    ) -> std::result::Result<Value, (u16, String)> {
        self.worker_introspect_rpc(
            id,
            "worker/logs",
            json!({
                "since_ts_ms": since_ts_ms,
                "limit": limit,
            }),
        )
        .await
    }

    /// Lists active tasks, streamed execs, and shells on a live worker (`worker/processes`).
    pub async fn worker_processes(&self, id: &str) -> std::result::Result<Value, (u16, String)> {
        self.worker_introspect_rpc(id, "worker/processes", json!({}))
            .await
    }

    /// Kills/cancels an active prompt task, exec, or shell on a live worker (`worker/kill`).
    pub async fn worker_kill_process(
        &self,
        id: &str,
        kind: &str,
        proc_id: &str,
    ) -> std::result::Result<Value, (u16, String)> {
        self.worker_introspect_rpc(
            id,
            "worker/kill",
            json!({
                "kind": kind,
                "id": proc_id,
            }),
        )
        .await
    }

    /// Lists a directory inside a live worker's workspace (`files/list`).
    pub async fn worker_file_list(
        &self,
        id: &str,
        path: &str,
    ) -> std::result::Result<Value, (u16, String)> {
        self.worker_cap_rpc_with_timeout(
            id,
            "files/list",
            json!({ "path": path }),
            Duration::from_secs(30),
            |c| c.files,
            "worker does not support file browsing (old worker version)",
        )
        .await
    }

    /// Stats a path inside a live worker's workspace (`files/stat`).
    pub async fn worker_file_stat(
        &self,
        id: &str,
        path: &str,
    ) -> std::result::Result<Value, (u16, String)> {
        self.worker_cap_rpc_with_timeout(
            id,
            "files/stat",
            json!({ "path": path }),
            Duration::from_secs(30),
            |c| c.files,
            "worker does not support file browsing (old worker version)",
        )
        .await
    }

    /// Reads one chunk from a regular file on a live worker (`files/read`).
    pub async fn worker_file_read(
        &self,
        id: &str,
        path: &str,
        offset: u64,
        len: usize,
    ) -> std::result::Result<Value, (u16, String)> {
        self.worker_cap_rpc_with_timeout(
            id,
            "files/read",
            json!({ "path": path, "offset": offset, "len": len }),
            Duration::from_secs(30),
            |c| c.files,
            "worker does not support file browsing (old worker version)",
        )
        .await
    }

    /// Uploads one chunk to a file on a live worker (`files/write`).
    pub async fn worker_file_write(
        &self,
        id: &str,
        params: FileWriteParams,
    ) -> std::result::Result<Value, (u16, String)> {
        let payload = serde_json::to_value(params)
            .map_err(|e| (400, format!("invalid upload params: {e}")))?;
        self.worker_cap_rpc_with_timeout(
            id,
            "files/write",
            payload,
            Duration::from_secs(30),
            |c| c.upload,
            "worker does not allow remote file uploads (start worker with --allow-remote-upload)",
        )
        .await
    }

    /// F26: streams a file from one worker to another in 128 KiB chunks. The bytes only
    /// live in one chunk buffer in server memory; nothing is written to the server disk.
    #[allow(clippy::too_many_arguments)]
    pub async fn copy_worker_file(
        &self,
        src_worker: &str,
        src_path: &str,
        dst_worker: &str,
        dst_path: &str,
        overwrite: bool,
        mkdir: bool,
    ) -> std::result::Result<Value, (u16, String)> {
        if src_worker.trim().is_empty() || dst_worker.trim().is_empty() {
            return Err((
                400,
                "source and destination worker are required".to_string(),
            ));
        }
        if src_path.len() > 4096 || dst_path.len() > 4096 {
            return Err((400, "path exceeds maximum length (4096 bytes)".to_string()));
        }
        if src_worker == dst_worker && src_path == dst_path {
            return Err((400, "source and destination are identical".to_string()));
        }
        let stat = self.worker_file_stat(src_worker, src_path).await?;
        let kind = stat.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind != "file" {
            return Err((400, "source path is not a regular file".to_string()));
        }
        let size = stat.get("size").and_then(Value::as_u64).unwrap_or(0);
        if size > FILE_UPLOAD_MAX_BYTES {
            return Err((
                413,
                format!("file exceeds maximum copy size of {FILE_UPLOAD_MAX_BYTES} bytes"),
            ));
        }
        let expected_sha = stat
            .get("sha256")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        let upload_id = format!("cp-{}", random_hex(8));
        let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
        let mut offset: u64 = 0;
        loop {
            let chunk = self
                .worker_file_read(src_worker, src_path, offset, FILE_CHUNK_BYTES)
                .await?;
            let b64 = chunk
                .get("b64")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    (
                        502,
                        "source worker returned an invalid chunk (missing b64)".to_string(),
                    )
                })?
                .to_string();
            let bytes = b64_decode(&b64)
                .ok_or_else(|| (502, "source worker returned invalid base64".to_string()))?;
            if bytes.len() > FILE_CHUNK_BYTES {
                return Err((502, "source worker returned an oversized chunk".to_string()));
            }
            let eof = chunk.get("eof").and_then(Value::as_bool).unwrap_or(false);
            let chunk_offset = offset;
            offset = offset.saturating_add(bytes.len() as u64);
            if offset > FILE_UPLOAD_MAX_BYTES {
                return Err((
                    413,
                    format!("file exceeds maximum copy size of {FILE_UPLOAD_MAX_BYTES} bytes"),
                ));
            }
            hasher.update(&bytes);
            let actual_sha = if eof {
                Some(digest_hex(&hasher.clone().finish()))
            } else {
                None
            };
            // The destination worker verifies the hash we compute over the relayed bytes
            // and only publishes the .part file after fsync + rename.
            self.worker_file_write(
                dst_worker,
                FileWriteParams {
                    upload_id: upload_id.clone(),
                    path: dst_path.to_string(),
                    offset: chunk_offset,
                    b64,
                    final_chunk: eof,
                    sha256: actual_sha,
                    total_size: eof.then_some(offset),
                    overwrite,
                    mkdir,
                    mode: None,
                },
            )
            .await?;
            if eof {
                break;
            }
            if bytes.is_empty() {
                return Err((
                    502,
                    "source worker returned an empty non-eof chunk".to_string(),
                ));
            }
        }
        if offset != size {
            return Err((
                409,
                format!("source file changed during copy (read {offset} bytes, expected {size})"),
            ));
        }
        let sha256 = digest_hex(&hasher.finish());
        if let Some(expected) = expected_sha
            && !expected.eq_ignore_ascii_case(&sha256)
        {
            return Err((
                409,
                "source file changed during copy (SHA-256 mismatch)".to_string(),
            ));
        }
        Ok(json!({
            "src_worker": src_worker,
            "src_path": src_path,
            "dst_worker": dst_worker,
            "dst_path": dst_path,
            "bytes": offset,
            "sha256": sha256,
        }))
    }

    /// Downloads and sha256-verifies a regular file from a live worker chunk-by-chunk.
    pub async fn download_worker_file(
        &self,
        id: &str,
        path: &str,
    ) -> std::result::Result<(Vec<u8>, String, String), (u16, String)> {
        let stat = self.worker_file_stat(id, path).await?;
        let kind = stat.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "dir" {
            return Err((400, "path is a directory, not a regular file".to_string()));
        }
        if kind != "file" {
            return Err((400, "path is not a regular file".to_string()));
        }
        let stat_size = stat.get("size").and_then(Value::as_u64).ok_or_else(|| {
            (
                502,
                "worker returned invalid file stat (missing size)".to_string(),
            )
        })?;
        if stat_size > FILE_DOWNLOAD_MAX_BYTES {
            return Err((
                413,
                format!("file exceeds maximum download size of {FILE_DOWNLOAD_MAX_BYTES} bytes"),
            ));
        }
        let stat_sha = stat
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                (
                    502,
                    "worker returned invalid file stat (missing sha256)".to_string(),
                )
            })?
            .to_string();
        let stat_path = stat.get("path").and_then(Value::as_str).unwrap_or(path);
        let file_name = std::path::Path::new(stat_path)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("download")
            .to_string();

        let mut out = Vec::with_capacity(usize::try_from(stat_size).unwrap_or(0).min(1024 * 1024));
        let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
        let mut offset: u64 = 0;
        loop {
            let chunk_val = self
                .worker_file_read(id, path, offset, FILE_CHUNK_BYTES)
                .await?;
            let b64 = chunk_val
                .get("b64")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    (
                        502,
                        "worker returned invalid file chunk (missing b64)".to_string(),
                    )
                })?;
            let bytes = b64_decode(b64)
                .ok_or_else(|| (502, "worker returned invalid base64 chunk".to_string()))?;
            if bytes.len() > FILE_CHUNK_BYTES {
                return Err((502, "worker returned oversized file chunk".to_string()));
            }
            if (out.len() as u64).saturating_add(bytes.len() as u64) > FILE_DOWNLOAD_MAX_BYTES {
                return Err((
                    413,
                    format!(
                        "file exceeds maximum download size of {FILE_DOWNLOAD_MAX_BYTES} bytes"
                    ),
                ));
            }
            hasher.update(&bytes);
            out.extend_from_slice(&bytes);
            offset = offset.saturating_add(bytes.len() as u64);
            let eof = chunk_val
                .get("eof")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if eof {
                break;
            }
            if bytes.is_empty() {
                return Err((502, "worker returned empty non-eof chunk".to_string()));
            }
        }

        let actual_sha = digest_hex(&hasher.finish());
        if out.len() as u64 != stat_size || actual_sha != stat_sha {
            return Err((409, "file changed during download".to_string()));
        }
        Ok((out, stat_sha, file_name))
    }

    /// Subscribes to real-time connection and token lifecycle events.
    pub fn subscribe_events(&self) -> broadcast::Receiver<ConnEvent> {
        self.registry.subscribe()
    }
}

fn build_inventory_view(
    rec: &crate::fleet::inventory::WorkerRecord,
    live: Option<&Arc<WorkerHandle>>,
    now: u64,
) -> WorkerInventoryView {
    let server_version = env!("CARGO_PKG_VERSION");
    let mut view = WorkerInventoryView {
        id: rec.id.clone(),
        status: if rec.approved {
            "offline".to_string()
        } else {
            "pending".to_string()
        },
        online: false,
        hostname: rec.hostname.clone(),
        os: rec.os.clone(),
        arch: rec.arch.clone(),
        version: rec.version.clone(),
        version_mismatch: !rec.version.is_empty() && rec.version != server_version,
        tags: rec.effective_tags(),
        hello_tags: rec.tags.clone(),
        extra_tags: rec.extra_tags.clone(),
        removed_tags: rec.removed_tags.clone(),
        notes: rec.notes.clone(),
        last_peer: rec.last_peer.clone(),
        first_seen: rec.first_seen,
        last_seen: rec.last_seen,
        offline_secs: if rec.approved {
            Some(now.saturating_sub(rec.last_seen))
        } else {
            None
        },
        total_connected_secs: WorkerInventory::live_total_secs(rec, now),
        last_disconnect_reason: rec.last_disconnect_reason.clone(),
        connected_secs: None,
        rtt_ms: None,
        active_tasks: 0,
        inflight: 0,
        draining: false,
        control: false,
        prompt: false,
        shell_pty: false,
        introspect: false,
        shell_reattach: false,
        remote_approval: false,
        sessions: false,
        files: false,
        upload: false,
        permission: None,
        cwd: None,
        token_name: None,
        approved: rec.approved,
        pending_since: rec.pending_since,
        health: None,
        health_level: None,
        health_age_secs: None,
        health_history: Vec::new(),
        has_identity: rec.identity_pubkey.is_some(),
        identity_status: rec.identity_status,
        activated_by_token_id: rec.activated_by_token_id.clone(),
        activated_by_token_name: rec.activated_by_token_name.clone(),
        approved_tags: rec.approved_tags.clone(),
    };
    if let Some(w) = live {
        let (status, rtt_ms, active_tasks, inflight) = worker_metrics(w);
        view.status = status;
        view.online = true;
        view.version = w.info.version.clone();
        view.version_mismatch = w.info.version != server_version;
        view.tags = w.effective_tags();
        view.offline_secs = None;
        view.connected_secs = Some(w.connected_at.elapsed().as_secs());
        view.rtt_ms = rtt_ms;
        view.active_tasks = active_tasks;
        view.inflight = inflight;
        view.draining = w.is_draining();
        let caps = w.caps();
        view.control = caps.control;
        view.prompt = caps.prompt;
        view.shell_pty = caps.shell_pty;
        view.introspect = caps.introspect;
        view.shell_reattach = caps.shell_reattach;
        view.remote_approval = caps.remote_approval;
        view.sessions = caps.sessions;
        view.files = caps.files;
        view.upload = caps.upload;
        view.permission = Some(w.info.permission.clone());
        view.cwd = Some(w.info.cwd.clone());
        view.token_name = Some(w.token_name.clone());
        view.last_peer = w.info.peer.clone();
        if let Some((h, received_ms)) = w.health_snapshot() {
            view.health_level = Some(health_level(&h).to_string());
            view.health_age_secs = Some(now.saturating_sub(received_ms / 1000));
            view.health = Some(h);
        }
    }
    view
}

fn worker_metrics(w: &WorkerHandle) -> (String, Option<u64>, usize, usize) {
    let rtt = w.rtt_ms.load(Ordering::Relaxed);
    let rtt_ms = if rtt == RTT_UNSET {
        None
    } else {
        Some(rtt as u64)
    };
    let missed = w.missed_pings.load(Ordering::Relaxed);
    let active_tasks = w.active_tasks.load(Ordering::Relaxed);
    let max_inf = w.info.caps.max_inflight.clamp(1, 16);
    let inflight = max_inf.saturating_sub(w.inflight.available_permits());
    let status = if missed > 0 {
        "degraded".to_string()
    } else if active_tasks > 0 {
        "busy".to_string()
    } else {
        "online".to_string()
    };
    (status, rtt_ms, active_tasks, inflight)
}

struct AbortHandle {
    aborted: AtomicBool,
    read_waker: AtomicWaker,
    write_waker: AtomicWaker,
}

impl AbortHandle {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            aborted: AtomicBool::new(false),
            read_waker: AtomicWaker::new(),
            write_waker: AtomicWaker::new(),
        })
    }

    fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
        self.read_waker.wake();
        self.write_waker.wake();
    }

    fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
}

struct KillableRead<R> {
    inner: R,
    abort: Arc<AbortHandle>,
}

impl<R: AsyncRead + Unpin> AsyncRead for KillableRead<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.abort.is_aborted() {
            return Poll::Ready(Ok(()));
        }
        self.abort.read_waker.register(cx.waker());
        if self.abort.is_aborted() {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

struct KillableWrite<W> {
    inner: W,
    abort: Arc<AbortHandle>,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for KillableWrite<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.abort.is_aborted() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "connection kicked",
            )));
        }
        self.abort.write_waker.register(cx.waker());
        if self.abort.is_aborted() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "connection kicked",
            )));
        }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.abort.is_aborted() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "connection kicked",
            )));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn map_activation_error(err: ActivationError) -> (&'static str, &'static str, &'static str) {
    match err {
        ActivationError::Frozen => ("token_frozen", "token_frozen", "activation token is frozen"),
        ActivationError::Expired => (
            "token_expired",
            "token_expired",
            "activation token has expired",
        ),
        ActivationError::Exhausted => (
            "token_exhausted",
            "token_exhausted",
            "activation token has reached max uses",
        ),
        ActivationError::Unauthorized
        | ActivationError::NotActivationToken
        | ActivationError::PersistenceFailed(_) => (
            "unauthorized",
            "unauthorized",
            "worker activation authentication failed",
        ),
    }
}

async fn write_welcome_err<W: AsyncWrite + Unpin>(
    writer: &mut W,
    worker_id: Option<String>,
    error: &str,
    message: &str,
) {
    let _ = write_welcome(
        writer,
        Welcome {
            msg_type: "welcome".to_string(),
            ok: false,
            proto: Some(FLEET_PROTO_VERSION),
            role: None,
            worker_id,
            heartbeat_secs: None,
            server: None,
            error: Some(error.to_string()),
            message: Some(with_hint(message)),
        },
    )
    .await;
}

/// Handles a fleet worker connection after its `worker_hello` handshake line has been parsed.
pub async fn handle_worker<R, W>(
    reader: R,
    mut writer: W,
    peer: SocketAddr,
    state: Arc<FleetState>,
    mut hello: WorkerHello,
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut buf_reader = BufReader::new(reader);

    if hello.proto != FLEET_PROTO_VERSION {
        write_welcome_err(
            &mut writer,
            None,
            "proto_unsupported",
            &format!("unsupported protocol version {}", hello.proto),
        )
        .await;
        return Ok(());
    }

    let (principal_token_id, principal_token_name) = match hello.auth_mode.as_deref() {
        Some(WORKER_AUTH_ACTIVATE) => {
            // G10: per-IP rate limit on activation attempts. Already-approved workers
            // reconnecting must not burn or hit the enrollment budget (neon review).
            if !state.inventory.is_approved(&hello.id) && !state.check_enroll_rate(peer.ip()) {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "activate" }),
                    "enroll_rate_limited",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "rate_limited",
                    "too many activation attempts from this address; retry later",
                )
                .await;
                return Ok(());
            }
            let Some(secret) = hello
                .token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "activate", "token_presented": false }),
                    "missing_token",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "activation token is required",
                )
                .await;
                return Ok(());
            };
            let Some(pubkey) = hello
                .pubkey
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "activate" }),
                    "missing_pubkey",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker Ed25519 public key is required",
                )
                .await;
                return Ok(());
            };
            if identity::validate_pubkey_b64(pubkey).is_err() {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "activate" }),
                    "invalid_pubkey",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "invalid worker Ed25519 public key",
                )
                .await;
                return Ok(());
            }

            let act_info = match state.tokens.verify_activation_token(secret) {
                Ok(info) => info,
                Err(err) => {
                    let (err_code, audit_reason, msg) = map_activation_error(err);
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker").peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": "activate", "token_presented": true }),
                        audit_reason,
                    );
                    write_welcome_err(&mut writer, None, err_code, msg).await;
                    return Ok(());
                }
            };

            let challenge = random_hex_secure(32)?;
            write_json_line(
                &mut writer,
                &AuthChallenge {
                    msg_type: "auth_challenge".to_string(),
                    challenge: challenge.clone(),
                },
            )
            .await?;

            let resp_line = match tokio::time::timeout(
                Duration::from_secs(10),
                read_line_capped(&mut buf_reader, 16 * 1024),
            )
            .await
            {
                Ok(Ok(Some(line))) => line,
                _ => {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(act_info.token_id.clone(), act_info.token_name.clone())
                            .peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": "activate" }),
                        "invalid_signature",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "worker authentication challenge failed",
                    )
                    .await;
                    return Ok(());
                }
            };

            let sig_ok = serde_json::from_str::<AuthResponse>(resp_line.trim())
                .ok()
                .filter(|r| r.msg_type == "auth_response")
                .is_some_and(|r| {
                    identity::verify_auth_signature(
                        pubkey,
                        "__activate__",
                        &challenge,
                        &hello.nonce,
                        None,
                        &r.signature,
                    )
                    .is_ok()
                });
            if !sig_ok {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker")
                        .token(act_info.token_id.clone(), act_info.token_name.clone())
                        .peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "activate" }),
                    "invalid_signature",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker authentication failed",
                )
                .await;
                return Ok(());
            }

            // G10 (neon review): refuse *before* redeeming the single-use activation
            // token when the inventory/pending queue is full, so a capacity error does
            // not burn a token use. The authoritative check re-runs under the lock.
            let needs_approval_guess = state
                .settings
                .worker_approval_required(act_info.require_approval);
            if let Err(err) = state
                .inventory
                .ensure_activation_capacity(needs_approval_guess)
            {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker")
                        .token(act_info.token_id.clone(), act_info.token_name.clone())
                        .peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "activate", "error": format!("{err:#}") }),
                    "inventory_full",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "capacity",
                    &format!("worker registration refused: {err:#}"),
                )
                .await;
                return Ok(());
            }

            let redeemed = match state.tokens.redeem_activation(&act_info.token_id, peer) {
                Ok(info) => info,
                Err(err) => {
                    let (err_code, audit_reason, msg) = map_activation_error(err);
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(act_info.token_id.clone(), act_info.token_name.clone())
                            .peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": "activate" }),
                        audit_reason,
                    );
                    write_welcome_err(&mut writer, None, err_code, msg).await;
                    return Ok(());
                }
            };

            let (assigned_id, approved) = if let Some(ref target_id) = redeemed.reactivate_worker_id
            {
                let Some(rec) = state.inventory.reactivate_worker_identity(
                    target_id,
                    pubkey,
                    &redeemed.token_id,
                    &redeemed.token_name,
                    now_unix_secs(),
                )?
                else {
                    write_welcome_err(&mut writer, None, "unauthorized", "target worker not found")
                        .await;
                    return Ok(());
                };
                state.audit.ok(
                    "worker.reactivated",
                    AuditActor::new("worker")
                        .token(redeemed.token_id.clone(), redeemed.token_name.clone())
                        .peer(peer),
                    Some(target_id.clone()),
                    json!({
                        "worker": target_id,
                        "token_id": redeemed.token_id,
                        "token_name": redeemed.token_name,
                    }),
                );
                state
                    .registry
                    .notify_token_changed(&redeemed.token_id, "reactivated");
                (target_id.clone(), rec.approved)
            } else {
                let requested_name = hello
                    .worker_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or(Some(redeemed.token_name.as_str()));
                let needs_approval = state
                    .settings
                    .worker_approval_required(redeemed.require_approval);
                let approved_tags = if !redeemed.allowed_tags.is_empty() {
                    redeemed.allowed_tags.clone()
                } else if needs_approval {
                    Vec::new()
                } else {
                    normalize_tags(&hello.tags).unwrap_or_default()
                };
                let rec = match state.inventory.register_activated_worker(
                    requested_name,
                    &hello.hostname,
                    &hello.os,
                    &hello.arch,
                    &hello.version,
                    &peer.to_string(),
                    pubkey,
                    &redeemed.token_id,
                    &redeemed.token_name,
                    approved_tags,
                    hello.tags.clone(),
                    !needs_approval,
                    now_unix_secs(),
                ) {
                    Ok(rec) => rec,
                    // G10: enrollment refused when the inventory / pending queue is full.
                    Err(err) => {
                        state.audit.denied_coalesced(
                            "auth.worker",
                            AuditActor::new("worker")
                                .token(redeemed.token_id.clone(), redeemed.token_name.clone())
                                .peer(peer),
                            peer.ip(),
                            json!({ "auth_mode": "activate", "error": format!("{err:#}") }),
                            "inventory_full",
                        );
                        write_welcome_err(
                            &mut writer,
                            None,
                            "capacity",
                            &format!("worker registration refused: {err:#}"),
                        )
                        .await;
                        return Ok(());
                    }
                };
                let assigned_id = rec.id.clone();
                state.audit.ok(
                    "worker.activated",
                    AuditActor::new("worker")
                        .token(redeemed.token_id.clone(), redeemed.token_name.clone())
                        .peer(peer),
                    Some(assigned_id.clone()),
                    json!({
                        "worker": assigned_id,
                        "token_id": redeemed.token_id,
                        "token_name": redeemed.token_name,
                        "remaining_uses": redeemed.remaining_uses,
                        "debug_unlimited": redeemed.debug_unlimited,
                        "pending_approval": needs_approval,
                    }),
                );
                state
                    .registry
                    .notify_token_changed(&redeemed.token_id, "activated");
                (assigned_id, rec.approved)
            };

            if !approved {
                write_welcome_err(
                    &mut writer,
                    Some(assigned_id),
                    "pending_approval",
                    "worker activated; waiting for admin approval",
                )
                .await;
                return Ok(());
            }

            hello.id = assigned_id.clone();
            (
                format!("wid:{assigned_id}"),
                format!("Ed25519 ({assigned_id})"),
            )
        }
        Some(mode @ (WORKER_AUTH_ED25519 | WORKER_AUTH_ROTATE)) => {
            let is_rotate = mode == WORKER_AUTH_ROTATE;
            if let Err(err) = validate_worker_id(&hello.id) {
                write_welcome_err(&mut writer, None, "invalid hello", &err.to_string()).await;
                return Ok(());
            }
            let Some(hello_pk) = hello
                .pubkey
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": mode, "worker": hello.id }),
                    "invalid_pubkey",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker Ed25519 public key is required",
                )
                .await;
                return Ok(());
            };
            if identity::validate_pubkey_b64(hello_pk).is_err() {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": mode, "worker": hello.id }),
                    "invalid_pubkey",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "invalid worker Ed25519 public key",
                )
                .await;
                return Ok(());
            }

            let new_pk_opt = if is_rotate {
                let Some(npk) = hello
                    .new_pubkey
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker").peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": mode, "worker": hello.id }),
                        "invalid_new_pubkey",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "new_pubkey is required for key rotation",
                    )
                    .await;
                    return Ok(());
                };
                if identity::validate_pubkey_b64(npk).is_err() {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker").peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": mode, "worker": hello.id }),
                        "invalid_new_pubkey",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "invalid new_pubkey for key rotation",
                    )
                    .await;
                    return Ok(());
                }
                Some(npk.to_string())
            } else {
                None
            };

            let rec = state.inventory.get(&hello.id);
            let stored_pk = rec
                .as_ref()
                .and_then(|r| r.identity_pubkey.as_deref())
                .map(ToString::to_string);
            let Some((rec, stored_pk)) = rec.zip(stored_pk) else {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": mode, "worker": hello.id }),
                    "unknown_identity",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker authentication failed",
                )
                .await;
                return Ok(());
            };
            if !constant_time_eq(stored_pk.as_bytes(), hello_pk.as_bytes()) {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": mode, "worker": hello.id }),
                    "unknown_identity",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker authentication failed",
                )
                .await;
                return Ok(());
            }

            let principal_id = format!("wid:{}", hello.id);
            let principal_name = format!("Ed25519 ({})", hello.id);

            match rec.identity_status {
                IdentityStatus::Active => {}
                IdentityStatus::Frozen => {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(principal_id, principal_name)
                            .peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": mode, "worker": hello.id }),
                        "worker_frozen",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "worker_frozen",
                        "worker identity is frozen",
                    )
                    .await;
                    return Ok(());
                }
                IdentityStatus::Revoked => {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(principal_id, principal_name)
                            .peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": mode, "worker": hello.id }),
                        "worker_revoked",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "worker identity is revoked",
                    )
                    .await;
                    return Ok(());
                }
            }

            let challenge = random_hex_secure(32)?;
            write_json_line(
                &mut writer,
                &AuthChallenge {
                    msg_type: "auth_challenge".to_string(),
                    challenge: challenge.clone(),
                },
            )
            .await?;

            let resp_line = match tokio::time::timeout(
                Duration::from_secs(10),
                read_line_capped(&mut buf_reader, 16 * 1024),
            )
            .await
            {
                Ok(Ok(Some(line))) => line,
                _ => {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(principal_id, principal_name)
                            .peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": mode, "worker": hello.id }),
                        "invalid_signature",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "worker authentication failed",
                    )
                    .await;
                    return Ok(());
                }
            };

            let sig_ok = serde_json::from_str::<AuthResponse>(resp_line.trim())
                .ok()
                .filter(|r| r.msg_type == "auth_response")
                .is_some_and(|r| {
                    identity::verify_auth_signature(
                        &stored_pk,
                        &hello.id,
                        &challenge,
                        &hello.nonce,
                        new_pk_opt.as_deref(),
                        &r.signature,
                    )
                    .is_ok()
                });
            if !sig_ok {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker")
                        .token(principal_id, principal_name)
                        .peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": mode, "worker": hello.id }),
                    "invalid_signature",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker authentication failed",
                )
                .await;
                return Ok(());
            }

            // Pending workers must not rotate: the worker only persists the new key on `ok`,
            // so rotating here would lock it out.
            if !rec.approved {
                write_welcome_err(
                    &mut writer,
                    Some(hello.id.clone()),
                    "pending_approval",
                    "worker is waiting for admin approval",
                )
                .await;
                return Ok(());
            }

            if let Some(ref new_pk) = new_pk_opt {
                if let Err(err) = state
                    .inventory
                    .rotate_worker_pubkey(&hello.id, &stored_pk, new_pk)
                {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(principal_id, principal_name)
                            .peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": mode, "worker": hello.id }),
                        "rotate_failed",
                    );
                    write_welcome_err(&mut writer, None, "unauthorized", &err.to_string()).await;
                    return Ok(());
                }
                state.audit.ok(
                    "worker.key_rotated",
                    AuditActor::new("worker")
                        .token(principal_id.clone(), principal_name.clone())
                        .peer(peer),
                    Some(hello.id.clone()),
                    json!({ "worker": hello.id }),
                );
            }

            (principal_id, principal_name)
        }
        None => {
            // G10: per-IP rate limit on legacy/enrollment attempts. Already-approved
            // workers reconnecting (e.g. after a server restart or NAT blip) must not
            // burn or hit the enrollment budget (neon review).
            if !state.inventory.is_approved(&hello.id) && !state.check_enroll_rate(peer.ip()) {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "legacy" }),
                    "enroll_rate_limited",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "rate_limited",
                    "too many enrollment attempts from this address; retry later",
                )
                .await;
                return Ok(());
            }
            if state.settings.get().disable_legacy_worker_token {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({
                        "auth_mode": "legacy",
                        "token_presented": hello.token.as_deref().is_some_and(|t| !t.is_empty()),
                    }),
                    "legacy_disabled",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "legacy worker token auth is disabled; use an activation token",
                )
                .await;
                return Ok(());
            }

            let auth = match state.authenticate_audited(Role::Worker, hello.token.as_deref(), peer)
            {
                Ok(auth) => auth,
                Err(err_code) => {
                    let msg = if err_code == "token_frozen" {
                        "worker token is frozen"
                    } else if err_code == "token_expired" {
                        "worker token has expired"
                    } else {
                        "worker authentication failed"
                    };
                    write_welcome_err(&mut writer, None, err_code, msg).await;
                    return Ok(());
                }
            };

            if let Err(err) = validate_worker_id(&hello.id) {
                write_welcome_err(&mut writer, None, "invalid hello", &err.to_string()).await;
                return Ok(());
            }

            // G4 Anti-Hijack Check: a worker ID bound to an Ed25519 identity can never
            // be claimed via a legacy static token or legacy enrollment token.
            if state.inventory.has_identity(&hello.id) {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker")
                        .token(auth.token_id.clone(), auth.token_name.clone())
                        .peer(peer),
                    peer.ip(),
                    json!({ "token_id": auth.token_id, "worker": hello.id }),
                    "identity_required",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker id is bound to an Ed25519 identity",
                )
                .await;
                return Ok(());
            }

            let mut enrolled_first_bind = false;
            if auth.enroll {
                let bound_worker = state
                    .tokens
                    .list()
                    .into_iter()
                    .find(|t| t.id == auth.token_id)
                    .and_then(|t| t.bound_worker);
                if bound_worker.as_deref() != Some(hello.id.as_str())
                    && state.inventory.get(&hello.id).is_some_and(|r| r.approved)
                {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(auth.token_id.clone(), auth.token_name.clone())
                            .peer(peer),
                        peer.ip(),
                        json!({ "token_id": auth.token_id, "worker": hello.id }),
                        "enroll_existing_worker",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "enrollment token cannot claim an already-approved worker id",
                    )
                    .await;
                    return Ok(());
                }

                match state
                    .tokens
                    .bind_enrollment_checked(&auth.token_id, &hello.id)
                {
                    Ok(BindOutcome::NewlyBound) => {
                        enrolled_first_bind = true;
                        state.audit.ok(
                            "worker.enrolled",
                            AuditActor::new("worker")
                                .token(auth.token_id.clone(), auth.token_name.clone())
                                .peer(peer),
                            Some(hello.id.clone()),
                            json!({ "token_id": auth.token_id, "worker": hello.id }),
                        );
                        state
                            .registry
                            .notify_token_changed(&auth.token_id, "enrolled");
                    }
                    Ok(BindOutcome::AlreadyBound) => {}
                    Err(bind_err) => {
                        let (err_code, audit_reason, message) = match bind_err {
                            BindError::AlreadyBound { .. } => (
                                "unauthorized",
                                "enroll_token_bound",
                                "enrollment token is already bound to another worker",
                            ),
                            BindError::Expired => {
                                ("token_expired", "token_expired", "worker token has expired")
                            }
                            _ => (
                                "unauthorized",
                                "unauthorized",
                                "worker authentication failed",
                            ),
                        };
                        state.audit.denied_coalesced(
                            "auth.worker",
                            AuditActor::new("worker")
                                .token(auth.token_id.clone(), auth.token_name.clone())
                                .peer(peer),
                            peer.ip(),
                            json!({ "token_id": auth.token_id, "worker": hello.id }),
                            audit_reason,
                        );
                        write_welcome_err(&mut writer, None, err_code, message).await;
                        return Ok(());
                    }
                }
            }

            if state.settings.get().require_worker_approval
                && !enrolled_first_bind
                && !state.inventory.is_approved(&hello.id)
            {
                let pending_info = WorkerInfo::from_hello(&hello, peer.to_string());
                let rec = match state
                    .inventory
                    .record_pending(&pending_info, now_unix_secs())
                {
                    Ok(rec) => rec,
                    // G10: the pending queue / inventory is full.
                    Err(err) => {
                        state.audit.denied_coalesced(
                            "auth.worker",
                            AuditActor::new("worker")
                                .token(auth.token_id.clone(), auth.token_name.clone())
                                .peer(peer),
                            peer.ip(),
                            json!({ "worker": hello.id, "error": format!("{err:#}") }),
                            "inventory_full",
                        );
                        write_welcome_err(
                            &mut writer,
                            None,
                            "capacity",
                            &format!("worker registration refused: {err:#}"),
                        )
                        .await;
                        return Ok(());
                    }
                };
                if !rec.approved {
                    if state.should_audit_pending(&hello.id, Instant::now()) {
                        state.audit.ok(
                            "worker.pending",
                            AuditActor::new("worker")
                                .token(auth.token_id.clone(), auth.token_name.clone())
                                .peer(peer),
                            Some(hello.id.clone()),
                            json!({
                                "worker": hello.id,
                                "hostname": hello.hostname,
                                "version": hello.version,
                                "tags": hello.tags,
                            }),
                        );
                    }
                    write_welcome_err(
                        &mut writer,
                        None,
                        "pending_approval",
                        "worker is waiting for admin approval",
                    )
                    .await;
                    return Ok(());
                }
            }

            (auth.token_id, auth.token_name)
        }
        Some(other) => {
            write_welcome_err(
                &mut writer,
                None,
                "invalid hello",
                &format!("unsupported auth_mode `{other}`"),
            )
            .await;
            return Ok(());
        }
    };

    // Conflict resolution: newest wins only with same nonce or proof old worker is unreachable.
    let existing = {
        let workers = state.workers.lock().expect("workers lock poisoned");
        workers.get(&hello.id).cloned()
    };

    if let Some(old) = existing {
        if old.nonce == hello.nonce {
            old.note_disconnect("replaced by a new connection (same nonce)");
            let _ = old.kill.send(true);
        } else {
            let alive = tokio::time::timeout(
                Duration::from_secs(3),
                old.rpc.request("ping", json!({ "ts": now_ms() })),
            )
            .await
            .is_ok_and(|res| res.is_ok());

            if alive {
                let _ = write_welcome(
                    &mut writer,
                    Welcome {
                        msg_type: "welcome".to_string(),
                        ok: false,
                        proto: Some(FLEET_PROTO_VERSION),
                        role: None,
                        worker_id: None,
                        heartbeat_secs: None,
                        server: None,
                        error: Some("id_conflict".to_string()),
                        message: Some(format!(
                            "worker id `{}` is already connected and responsive",
                            hello.id
                        )),
                    },
                )
                .await;
                return Ok(());
            }
            old.note_disconnect("replaced by a new connection (old one unresponsive)");
            let _ = old.kill.send(true);
        }

        // Check if another connection raced in during the ping probe.
        let raced = {
            let workers = state.workers.lock().expect("workers lock poisoned");
            workers
                .get(&hello.id)
                .filter(|cur| cur.conn_id != old.conn_id)
                .cloned()
        };
        if let Some(other) = raced {
            if other.nonce == hello.nonce {
                other.note_disconnect("replaced by a new connection (same nonce)");
                let _ = other.kill.send(true);
            } else {
                let _ = write_welcome(
                    &mut writer,
                    Welcome {
                        msg_type: "welcome".to_string(),
                        ok: false,
                        proto: Some(FLEET_PROTO_VERSION),
                        role: None,
                        worker_id: None,
                        heartbeat_secs: None,
                        server: None,
                        error: Some("id_conflict".to_string()),
                        message: Some(format!("worker id `{}` was claimed concurrently", hello.id)),
                    },
                )
                .await;
                return Ok(());
            }
        }
    }

    write_welcome(
        &mut writer,
        Welcome {
            msg_type: "welcome".to_string(),
            ok: true,
            proto: Some(FLEET_PROTO_VERSION),
            role: Some("worker".to_string()),
            worker_id: Some(hello.id.clone()),
            heartbeat_secs: Some(state.cfg.heartbeat.as_secs()),
            server: None,
            error: None,
            message: None,
        },
    )
    .await?;

    let conn_id = state.next_conn_id();
    let (kill_tx, mut kill_rx) = watch::channel(false);
    let (reg_kill_tx, mut reg_kill_rx) = watch::channel(false);
    let _conn_guard = state.registry.register(ConnEntry {
        conn_id,
        kind: ConnKind::Worker {
            worker_id: hello.id.clone(),
        },
        peer,
        token_id: principal_token_id.clone(),
        token_name: principal_token_name.clone(),
        connected_at: Instant::now(),
        kill: reg_kill_tx,
    });

    let active = if principal_token_id.starts_with("wid:") {
        state.inventory.is_identity_active(&hello.id)
    } else {
        state.tokens.is_token_active(&principal_token_id)
    };
    if !active {
        return Ok(());
    }

    let abort = AbortHandle::new();
    let killable_reader = KillableRead {
        inner: buf_reader,
        abort: Arc::clone(&abort),
    };
    let killable_writer = KillableWrite {
        inner: writer,
        abort: Arc::clone(&abort),
    };
    let (rpc, mut req_rx, mut notif_rx) =
        RpcClient::spawn_with_limit(killable_reader, killable_writer, state.cfg.max_frame_bytes);
    let max_inflight = hello.caps.max_inflight.clamp(1, 16);

    let worker_info = WorkerInfo::from_hello(&hello, peer.to_string());
    let effective_tags = match state
        .inventory
        .record_connect(&worker_info, now_unix_secs())
    {
        Ok(tags) => tags,
        // G10: the inventory is full — reject the connection rather than growing forever.
        Err(err) => {
            eprintln!("[fleet] worker `{}` rejected: {err:#}", hello.id);
            // Tell the worker why it is being dropped instead of a silent kill
            // (neon review). Best effort: the RPC channel may already be gone.
            let _ = rpc
                .notify(
                    "worker/kicked",
                    serde_json::json!({
                        "code": "capacity",
                        "message": format!("worker registration refused: {err:#}"),
                    }),
                )
                .await;
            let _ = kill_tx.send(true);
            return Ok(());
        }
    };
    let initial_caps = worker_info.caps.clone();
    let handle = Arc::new(WorkerHandle {
        info: worker_info,
        nonce: hello.nonce.clone(),
        conn_id,
        token_id: principal_token_id,
        token_name: principal_token_name,
        rpc: rpc.clone(),
        inflight: Arc::new(Semaphore::new(max_inflight)),
        active_tasks: AtomicUsize::new(0),
        missed_pings: AtomicU32::new(0),
        rtt_ms: AtomicU32::new(RTT_UNSET),
        connected_at: Instant::now(),
        kill: kill_tx.clone(),
        tags: std::sync::RwLock::new(effective_tags),
        caps: std::sync::RwLock::new(initial_caps),
        draining: AtomicBool::new(false),
        disc_reason: std::sync::Mutex::new(None),
        health: std::sync::Mutex::new(None),
    });

    {
        let mut workers = state.workers.lock().expect("workers lock poisoned");
        workers.insert(hello.id.clone(), Arc::clone(&handle));
    }

    // 1. Request guard: allow only `fleet/permission_request` from workers; reject everything else.
    let guard_state = Arc::clone(&state);
    let guard_worker = Arc::clone(&handle);
    let req_guard_task = tokio::spawn(async move {
        while let Some(req) = req_rx.recv().await {
            if req.method == "fleet/permission_request" {
                let st = Arc::clone(&guard_state);
                let wk = Arc::clone(&guard_worker);
                tokio::spawn(async move {
                    let val = st.handle_permission_request(&wk, req.params).await;
                    let _ = req.responder.ok(val).await;
                });
            } else {
                let _ = req
                    .responder
                    .err(
                        ERR_METHOD_NOT_FOUND,
                        format!("workers cannot invoke method `{}`", req.method),
                    )
                    .await;
            }
        }
    });

    // 2. Notification handler: forwards task events, completions, and goodbye.
    let notif_state = Arc::clone(&state);
    let notif_worker_id = hello.id.clone();
    let notif_kill = kill_tx.clone();
    let notif_handle = Arc::clone(&handle);
    let notif_task = tokio::spawn(async move {
        while let Some(notif) = notif_rx.recv().await {
            match notif.method.as_str() {
                "fleet/event" => {
                    let Some(task_id) = notif.params.get("task_id").and_then(Value::as_str) else {
                        continue;
                    };
                    let event = notif.params.get("event").cloned().unwrap_or(Value::Null);
                    let tasks = notif_state.tasks.lock().expect("tasks lock poisoned");
                    if let Some(entry) = tasks.get(task_id)
                        && entry.worker_id == notif_worker_id
                        && entry.worker_conn_id == conn_id
                        && entry.events.try_send(event).is_err()
                    {
                        entry.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
                "fleet/exec_out" => {
                    notif_state.route_exec_out(&notif_worker_id, conn_id, &notif.params);
                }
                "shell/output" => {
                    notif_state.route_shell_output(&notif_worker_id, conn_id, &notif.params);
                }
                method @ ("tunnel/data" | "tunnel/credit" | "tunnel/close") => {
                    notif_state.route_worker_tunnel(conn_id, method, notif.params.clone());
                }
                "shell/exit" => {
                    notif_state.route_shell_exit(&notif_worker_id, conn_id, &notif.params);
                }
                "fleet/task_done" => {
                    let Some(task_id) = notif.params.get("task_id").and_then(Value::as_str) else {
                        continue;
                    };
                    let mut tasks = notif_state.tasks.lock().expect("tasks lock poisoned");
                    if let Some(entry) = tasks.get_mut(task_id)
                        && entry.worker_id == notif_worker_id
                        && entry.worker_conn_id == conn_id
                        && let Some(done_tx) = entry.done.take()
                    {
                        if let Some(usage) = notif.params.get("usage") {
                            notif_state.rmm.record_prompt_usage(
                                &notif_worker_id,
                                &entry.token_id,
                                usage,
                            );
                        }
                        let _ = done_tx.send(notif.params);
                    }
                }
                "worker/interrupted_tasks" => {
                    let count = notif_state.mark_interrupted_tasks(
                        &notif_worker_id,
                        conn_id,
                        &notif.params,
                    );
                    if count > 0 {
                        eprintln!(
                            "[server] worker {} reported {count} interrupted task(s)",
                            notif_worker_id
                        );
                    }
                }
                "worker/goodbye" => {
                    let why = notif
                        .params
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("unspecified");
                    notif_handle.note_disconnect(&format!("goodbye ({why})"));
                    let _ = notif_kill.send(true);
                    break;
                }
                _ => {}
            }
        }
        notif_handle.note_disconnect("connection closed");
        let _ = notif_kill.send(true);
    });

    // 3. Heartbeat monitor.
    let hb_interval = state.cfg.heartbeat.max(Duration::from_millis(10));
    let ping_timeout = state.cfg.ping_timeout.max(Duration::from_millis(10));
    let max_missed = state.cfg.max_missed.max(1);
    let hb_handle = Arc::clone(&handle);
    let hb_kill = kill_tx.clone();
    let hb_inventory = Arc::clone(&state.inventory);
    let hb_rmm = Arc::clone(&state.rmm);
    let hb_worker_id = hello.id.clone();
    let hb_task = tokio::spawn(async move {
        let start = tokio::time::Instant::now() + hb_interval;
        let mut ticker = tokio::time::interval_at(start, hb_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let sent_at = Instant::now();
            let res = tokio::time::timeout(
                ping_timeout,
                hb_handle.rpc.request("ping", json!({ "ts": now_ms() })),
            )
            .await;

            match res {
                Ok(Ok(pong)) => {
                    hb_handle.missed_pings.store(0, Ordering::Relaxed);
                    if let Some(d) = pong.get("draining").and_then(Value::as_bool) {
                        hb_handle.draining.store(d, Ordering::Relaxed);
                    }
                    hb_handle.update_health_from_pong(&pong, now_ms());
                    hb_rmm.record_health(&hb_worker_id, &pong);
                    hb_inventory.touch(&hb_worker_id, now_unix_secs());
                    let rtt = sent_at.elapsed().as_millis().min((RTT_UNSET - 1) as u128) as u32;
                    hb_handle.rtt_ms.store(rtt, Ordering::Relaxed);
                }
                Ok(Err(_)) | Err(_) => {
                    let missed = hb_handle.missed_pings.fetch_add(1, Ordering::Relaxed) + 1;
                    if missed >= max_missed {
                        hb_handle.note_disconnect("heartbeat timeout");
                        let _ = hb_kill.send(true);
                        break;
                    }
                }
            }
        }
    });

    // Wait until goodbye, EOF, heartbeat failure, eviction, or registry kick sets kill = true.
    let mut kicked_by_registry = false;
    loop {
        if *kill_rx.borrow() {
            break;
        }
        if *reg_kill_rx.borrow() {
            kicked_by_registry = true;
            break;
        }
        tokio::select! {
            res = kill_rx.changed() => {
                if res.is_err() {
                    break;
                }
            }
            res = reg_kill_rx.changed() => {
                if res.is_err() || *reg_kill_rx.borrow() {
                    kicked_by_registry = true;
                    break;
                }
            }
        }
    }

    req_guard_task.abort();
    notif_task.abort();
    hb_task.abort();
    if kicked_by_registry {
        handle.note_disconnect("kicked by admin");
        abort.abort();
    }
    let disc_reason = handle
        .disc_reason
        .lock()
        .expect("disc lock poisoned")
        .clone()
        .unwrap_or_else(|| "connection closed".to_string());
    state
        .inventory
        .record_disconnect(&hello.id, &disc_reason, now_unix_secs());

    // Conditional cleanup: only remove this worker ID if our conn_id is still current.
    {
        let mut workers = state.workers.lock().expect("workers lock poisoned");
        if workers
            .get(&hello.id)
            .is_some_and(|cur| cur.conn_id == conn_id)
        {
            workers.remove(&hello.id);
        }
    }

    // Fail any tasks bound to this disconnected worker connection and drop their approvals.
    {
        let mut tasks = state.tasks.lock().expect("tasks lock poisoned");
        for (task_id, entry) in tasks.iter_mut() {
            if entry.worker_id == hello.id && entry.worker_conn_id == conn_id {
                for kill_tx in &entry.acp_kills {
                    let _ = kill_tx.send(true);
                }
                let _ = entry.first_slot.take();
                if let Some(done_tx) = entry.done.take() {
                    let _ = done_tx.send(json!({
                        "task_id": task_id,
                        "disconnected": true,
                        "stop_reason": "error",
                        "error": "worker disconnected",
                    }));
                }
            }
        }
        state
            .approvals
            .lock()
            .expect("approvals lock poisoned")
            .retain(|_, a| !(a.worker_id == hello.id && a.worker_conn_id == conn_id));
    }

    state.close_tunnels_of_worker_conn(conn_id);

    // Close any interactive shells bound to this disconnected worker connection.
    let dead_shells: Vec<ShellEntry> = {
        let mut shells = state.shells.lock().expect("shells lock poisoned");
        let ids: Vec<String> = shells
            .iter()
            .filter(|(_, e)| e.worker_id == hello.id && e.worker_conn_id == conn_id)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| shells.remove(&id))
            .collect()
    };
    for entry in dead_shells {
        let ev = ShellEvent::Exit {
            code: None,
            reason: "worker disconnected".to_string(),
        };
        if let Some(tx) = entry.tx {
            let _ = tx.try_send(ev.clone());
        }
        for (_, vtx) in entry.viewers {
            let _ = vtx.try_send(ev.clone());
        }
    }

    Ok(())
}

/// Handles a fleet controller connection after its `ctl_hello` handshake line has been parsed.
pub async fn handle_ctl<R, W>(
    reader: R,
    mut writer: W,
    peer: SocketAddr,
    state: Arc<FleetState>,
    hello: CtlHello,
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    if hello.proto != FLEET_PROTO_VERSION {
        let _ = write_welcome(
            &mut writer,
            Welcome {
                msg_type: "welcome".to_string(),
                ok: false,
                proto: Some(FLEET_PROTO_VERSION),
                role: None,
                worker_id: None,
                heartbeat_secs: None,
                server: None,
                error: Some("proto_unsupported".to_string()),
                message: Some(format!("unsupported protocol version {}", hello.proto)),
            },
        )
        .await;
        return Ok(());
    }

    let auth = match state.authenticate_audited(Role::Ctl, hello.token.as_deref(), peer) {
        Ok(auth) => auth,
        Err(err_code) => {
            let _ = write_welcome(
                &mut writer,
                Welcome {
                    msg_type: "welcome".to_string(),
                    ok: false,
                    proto: Some(FLEET_PROTO_VERSION),
                    role: None,
                    worker_id: None,
                    heartbeat_secs: None,
                    server: None,
                    error: Some(err_code.to_string()),
                    message: Some(if err_code == "token_frozen" {
                        "controller token is frozen".to_string()
                    } else if err_code == "token_expired" {
                        "controller token has expired".to_string()
                    } else {
                        "controller authentication failed".to_string()
                    }),
                },
            )
            .await;
            return Ok(());
        }
    };

    let worker_count = {
        let workers = state.workers.lock().expect("workers lock poisoned");
        workers.len()
    };
    let (active_acp, max_acp) = state.acp_counts();

    write_welcome(
        &mut writer,
        Welcome {
            msg_type: "welcome".to_string(),
            ok: true,
            proto: Some(FLEET_PROTO_VERSION),
            role: Some("ctl".to_string()),
            worker_id: None,
            heartbeat_secs: None,
            server: Some(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "workers": worker_count,
                "acp": {
                    "active": active_acp,
                    "max": max_acp,
                }
            })),
            error: None,
            message: None,
        },
    )
    .await?;

    let ctl_conn_id = state.next_conn_id();
    let (kill_tx, mut kill_rx) = watch::channel(false);
    let _conn_guard = state.registry.register(ConnEntry {
        conn_id: ctl_conn_id,
        kind: ConnKind::Ctl {
            client: hello.client.clone(),
        },
        peer,
        token_id: auth.token_id.clone(),
        token_name: auth.token_name.clone(),
        connected_at: Instant::now(),
        kill: kill_tx,
    });

    if !state.tokens.is_token_active(&auth.token_id) {
        return Ok(());
    }

    let abort = AbortHandle::new();
    let killable_reader = KillableRead {
        inner: reader,
        abort: Arc::clone(&abort),
    };
    let killable_writer = KillableWrite {
        inner: writer,
        abort: Arc::clone(&abort),
    };
    let (ctl_rpc, mut req_rx, mut notif_rx) =
        RpcClient::spawn_with_limit(killable_reader, killable_writer, state.cfg.max_frame_bytes);

    let tunnel_state = Arc::clone(&state);
    let notif_drain = tokio::spawn(async move {
        while let Some(notif) = notif_rx.recv().await {
            if notif.method.starts_with("tunnel/") {
                tunnel_state.route_ctl_tunnel(ctl_conn_id, &notif.method, notif.params);
            }
        }
    });

    let mut req_tasks = JoinSet::new();
    loop {
        tokio::select! {
            _ = wait_for_kill_signal(&mut kill_rx) => {
                break;
            }
            maybe_req = req_rx.recv() => {
                let Some(req) = maybe_req else {
                    break;
                };
                let req_state = Arc::clone(&state);
                let req_ctl_rpc = ctl_rpc.clone();
                let req_scope = auth.scope.clone();
                let req_actor = AuditActor::new("ctl")
                    .token(auth.token_id.clone(), auth.token_name.clone())
                    .peer(peer);
                req_tasks.spawn(async move {
                    if req.method == TUNNEL_OPEN {
                        handle_ctl_tunnel_open(
                            req, req_state, req_ctl_rpc, ctl_conn_id, req_actor, req_scope,
                        )
                        .await;
                        return;
                    }
                    handle_ctl_request(req, req_state, req_ctl_rpc, ctl_conn_id, req_actor, req_scope)
                        .await;
                });
            }
        }
        while req_tasks.try_join_next().is_some() {}
    }

    req_tasks.abort_all();
    notif_drain.abort();
    state.close_tunnels_of_ctl(ctl_conn_id);
    abort.abort();

    // Controller disconnected: cancel all active tasks owned by this controller connection.
    let to_cancel: Vec<(String, String)> = {
        let mut tasks = state.tasks.lock().expect("tasks lock poisoned");
        let mut out = Vec::new();
        for (task_id, entry) in tasks.iter_mut() {
            if entry.owner == TaskOwner::Ctl(ctl_conn_id) {
                for kill_tx in &entry.acp_kills {
                    let _ = kill_tx.send(true);
                }
                let _ = entry.first_slot.take();
                if let Some(done_tx) = entry.done.take() {
                    let _ = done_tx.send(json!({
                        "task_id": task_id,
                        "disconnected": true,
                        "stop_reason": "cancelled",
                        "error": "controller disconnected",
                    }));
                }
                out.push((task_id.clone(), entry.worker_id.clone()));
            }
        }
        state
            .approvals
            .lock()
            .expect("approvals lock poisoned")
            .retain(|_, a| a.owner != TaskOwner::Ctl(ctl_conn_id));
        out
    };

    for (task_id, worker_id) in to_cancel {
        let worker = {
            let workers = state.workers.lock().expect("workers lock poisoned");
            workers.get(&worker_id).cloned()
        };
        if let Some(w) = worker {
            tokio::spawn(async move {
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    w.rpc.request("fleet/cancel", json!({ "task_id": task_id })),
                )
                .await;
            });
        }
    }

    Ok(())
}

/// `tunnel/open` from a controller: opens the tunnel, replies, then forwards worker events.
async fn handle_ctl_tunnel_open(
    req: IncomingRequest,
    state: Arc<FleetState>,
    ctl_rpc: RpcClient,
    ctl_conn_id: u64,
    actor: AuditActor,
    scope: Option<TokenScope>,
) {
    let worker_id = req.params.get("worker").and_then(Value::as_str);
    let port = req
        .params
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0);
    let (Some(worker_id), Some(port)) = (worker_id, port) else {
        let _ = req
            .responder
            .err(ERR_INVALID_PARAMS, "tunnel/open needs `worker` and `port`")
            .await;
        return;
    };
    let result = async {
        let denied = |reason: String| {
            state.audit.denied(
                "tunnel.open",
                actor.clone(),
                Some(worker_id.to_string()),
                json!({ "port": port }),
                reason.clone(),
            );
            (ERR_DENIED, reason)
        };
        if scope.as_ref().is_some_and(|s| !s.allows_action("tunnel")) {
            return Err(denied(
                "token scope does not permit action `tunnel`".to_string(),
            ));
        }
        let worker = state.worker(worker_id).ok_or_else(|| {
            (
                ERR_NO_WORKERS,
                format!("worker `{worker_id}` is not connected"),
            )
        })?;
        scope_check_workers(scope.as_ref(), std::slice::from_ref(&worker))
            .map_err(|(_, reason)| denied(reason))?;
        state
            .open_tunnel(
                &worker,
                TunnelRequest {
                    port,
                    actor: actor.clone(),
                    record: false,
                    ctl_conn: Some(ctl_conn_id),
                },
            )
            .await
    }
    .await;
    let mut tunnel = match result {
        Ok(tunnel) => tunnel,
        Err((code, msg)) => {
            let _ = req.responder.err(code, msg).await;
            return;
        }
    };
    if req
        .responder
        .ok(json!({ "tunnel_id": tunnel.id }))
        .await
        .is_err()
    {
        return;
    }
    // Detached so it outlives this request task; ends when the registry closes the tunnel.
    tokio::spawn(async move {
        while let Some(event) = tunnel.events.recv().await {
            let id = &tunnel.id;
            let (method, params) = match &event {
                TunnelEvent::Data(data) => (
                    "tunnel/data",
                    json!({ "tunnel_id": id, "b64": b64_encode(data) }),
                ),
                TunnelEvent::Credit(n) => ("tunnel/credit", json!({ "tunnel_id": id, "bytes": n })),
                TunnelEvent::Closed(reason) => {
                    ("tunnel/close", json!({ "tunnel_id": id, "reason": reason }))
                }
            };
            let closed = matches!(event, TunnelEvent::Closed(_));
            if ctl_rpc.notify(method, params).await.is_err() || closed {
                break;
            }
        }
    });
}

/// Builds the audit `detail` object for a ctl request (never includes secrets).
fn ctl_audit_detail(method: &str, params: &Value) -> Value {
    let text = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(|s| Value::String(truncate_detail(s)))
            .unwrap_or(Value::Null)
    };
    match method {
        "fleet/exec" => json!({
            "command": text("command"),
            "cwd": text("cwd"),
            "timeout_ms": params.get("timeout_ms").cloned().unwrap_or(Value::Null),
        }),
        "fleet/tool" => json!({
            "tool": text("name"),
            "arguments": params
                .get("arguments")
                .map(|a| Value::String(truncate_detail(&a.to_string())))
                .unwrap_or(Value::Null),
        }),
        "fleet/prompt" => json!({
            "prompt": text("prompt"),
            "backend": text("backend"),
            "model": text("model"),
            "reasoning": text("reasoning"),
        }),
        "fleet/cancel" => json!({ "task_id": text("task_id") }),
        _ => Value::Null,
    }
}

async fn handle_ctl_request(
    req: IncomingRequest,
    state: Arc<FleetState>,
    ctl_rpc: RpcClient,
    ctl_conn_id: u64,
    actor: AuditActor,
    scope: Option<TokenScope>,
) {
    let action_denied = scope_check_action(scope.as_ref(), &req.method, &req.params);
    let is_files = req.method.starts_with("fleet/files_");
    let audited = matches!(
        req.method.as_str(),
        "fleet/exec" | "fleet/tool" | "fleet/prompt" | "fleet/cancel"
    );
    let action = req.method.replace('/', ".");
    let target = req
        .params
        .get("selector")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let detail = if audited {
        ctl_audit_detail(&req.method, &req.params)
    } else {
        Value::Null
    };
    let started = Instant::now();
    let result = if let (Some(denied), false) = (action_denied.clone(), is_files) {
        Err(denied)
    } else {
        match req.method.as_str() {
            "fleet/files_list" | "fleet/files_stat" | "fleet/files_read" | "fleet/files_write" => {
                handle_ctl_files(&req, &state, scope.as_ref(), &actor, action_denied).await
            }
            "fleet/files_copy" => {
                handle_ctl_files_copy(&req.params, &state, scope.as_ref(), &actor).await
            }
            "fleet/list" => handle_ctl_list(&req.params, &state, scope.as_ref()),
            "fleet/exec" | "fleet/tool" => {
                handle_ctl_tool_fanout(
                    &req,
                    Arc::clone(&state),
                    ctl_rpc.clone(),
                    scope.as_ref(),
                    &actor,
                )
                .await
            }
            "fleet/prompt" => {
                handle_ctl_prompt(
                    &req.params,
                    Arc::clone(&state),
                    ctl_rpc.clone(),
                    ctl_conn_id,
                    scope.as_ref(),
                    PromptStartAudit {
                        actor: actor.clone(),
                        target: target.clone(),
                        detail: detail.clone(),
                    },
                )
                .await
            }
            "fleet/cancel" => handle_ctl_cancel(
                &req.params,
                &state,
                scope.as_ref(),
                actor.token_id.as_deref(),
            ),
            "fleet/approve" => handle_ctl_approve(&req.params, &state, ctl_conn_id, actor.clone()),
            other => Err((
                ERR_METHOD_NOT_FOUND,
                format!("unknown fleet method `{other}`"),
            )),
        }
    };

    if audited {
        let mut detail = detail;
        if let Some(obj) = detail.as_object_mut() {
            obj.insert(
                "duration_ms".to_string(),
                json!(started.elapsed().as_millis() as u64),
            );
            if let Ok(val) = &result {
                // The matched worker ids are hoisted to `detail.workers` so they are
                // easy to query; the rest of the summary stays under `detail.result`.
                let mut summary = val.clone();
                if let Some(workers) = summary.as_object_mut().and_then(|o| o.remove("workers")) {
                    obj.insert("workers".to_string(), workers);
                }
                obj.insert("result".to_string(), summary);
            }
        }
        match &result {
            Ok(_) => state.audit.ok(&action, actor, target, detail),
            Err((code, msg)) if *code == ERR_DENIED => {
                state
                    .audit
                    .denied(&action, actor, target, detail, msg.clone())
            }
            Err((_, msg)) => state
                .audit
                .error(&action, actor, target, detail, msg.clone()),
        }
    }

    match result {
        Ok(val) => {
            let _ = req.responder.ok(val).await;
        }
        Err((code, msg)) => {
            let _ = req.responder.err(code, msg).await;
        }
    }
}

/// Context for the `fleet.prompt.start` audit record, written once the target worker is
/// known and in scope.
pub struct PromptStartAudit {
    pub actor: AuditActor,
    pub target: Option<String>,
    pub detail: Value,
}

/// Denies `method` when the token scope does not list its action. `fleet/tool` is also
/// checked against the tool allowlist, and each harness tool maps to its own action (G6):
/// `shell` requires `exec`, `edit` requires `edit`, `subagent` requires `subagent`, and only
/// the read-only tools (`ls`/`read`/`search`) are covered by the `tool` action, so a
/// `tool`-scoped token can no longer write files or spawn subagents.
fn scope_check_action(
    scope: Option<&TokenScope>,
    method: &str,
    params: &Value,
) -> Option<(i64, String)> {
    let scope = scope?;
    let raw_action = method.strip_prefix("fleet/")?;
    if method == "fleet/tool" {
        // G6: the required action is derived from the harness tool itself — `shell` needs
        // `exec`, `edit` needs `edit`, `subagent` needs `subagent`, and only the read-only
        // tools (`ls`/`read`/`search`) are covered by the `tool` action.
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        if !scope.allows_tool(name) {
            return Some((
                ERR_DENIED,
                format!("token scope does not permit tool `{}`", name.trim()),
            ));
        }
        let required = crate::fleet::tokens::action_for_tool(name);
        if !scope.allows_action(required) {
            return Some((
                ERR_DENIED,
                format!(
                    "token scope does not permit tool `{}` (requires action `{required}`)",
                    name.trim()
                ),
            ));
        }
        return None;
    }
    let action = match raw_action {
        "approve" => "prompt",
        "files_list" | "files_stat" | "files_read" => "files",
        "files_write" => "files.write",
        other => other,
    };
    if !scope.allows_action(action) {
        return Some((
            ERR_DENIED,
            format!("token scope does not permit action `{action}`"),
        ));
    }
    None
}

/// Denies the request if any of `matched` is outside the token's worker scope.
fn scope_check_workers(
    scope: Option<&TokenScope>,
    matched: &[Arc<WorkerHandle>],
) -> std::result::Result<(), (i64, String)> {
    let Some(scope) = scope else {
        return Ok(());
    };
    let mut outside: Vec<&str> = matched
        .iter()
        .filter(|w| !scope.allows_worker(&w.eff_info()))
        .map(|w| w.info.id.as_str())
        .collect();
    if outside.is_empty() {
        return Ok(());
    }
    outside.sort_unstable();
    Err((
        ERR_DENIED,
        format!(
            "token scope does not cover worker(s): {}",
            outside.join(", ")
        ),
    ))
}

/// Largest accepted remote path length for ctl file methods.
const CTL_FILE_PATH_MAX_BYTES: usize = 4096;
const ERR_CTL_INTERNAL: i64 = -32603;

/// Maps the HTTP-style status the shared worker file helpers return onto a ctl RPC code.
fn ctl_file_err_code(status: u16) -> i64 {
    match status {
        404 => ERR_NO_WORKERS,
        403 => ERR_DENIED,
        // 409: worker lacks the capability (old worker / uploads not allowed) or conflict.
        409 => ERR_WORKER_BUSY,
        504 => ERR_TIMEOUT,
        400 | 413 => ERR_INVALID_PARAMS,
        _ => ERR_CTL_INTERNAL,
    }
}

/// Decoded byte length of a standard padded base64 string (no decoding performed).
fn b64_decoded_len(b64: &str) -> u64 {
    let n = b64.len() as u64;
    let pad = b64.bytes().rev().take(2).filter(|b| *b == b'=').count() as u64;
    (n / 4 * 3).saturating_sub(pad)
}

/// `fleet/files_list|stat|read|write`: single-worker file access reusing the admin file
/// helpers. Audits list/stat/read/write (path + worker + sizes, never contents).
async fn handle_ctl_files(
    req: &IncomingRequest,
    state: &Arc<FleetState>,
    scope: Option<&TokenScope>,
    actor: &AuditActor,
    action_denied: Option<(i64, String)>,
) -> std::result::Result<Value, (i64, String)> {
    let params = &req.params;
    let op = req.method.trim_start_matches("fleet/files_").to_string();
    let audit_action = format!("fleet.files.{}", if op == "write" { "write" } else { &op });
    let worker_id = params
        .get("worker")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0);
    let mut detail = json!({ "worker": worker_id, "path": path });
    let target = (!worker_id.is_empty()).then(|| worker_id.clone());

    let (result, bytes, record_ok): (std::result::Result<Value, (i64, String)>, u64, bool) =
        async {
            if let Some(denied) = action_denied {
                return (Err(denied), 0, false);
            }
            if worker_id.is_empty() {
                return (
                    Err((ERR_INVALID_PARAMS, "`worker` is required".to_string())),
                    0,
                    false,
                );
            }
            if path.len() > CTL_FILE_PATH_MAX_BYTES {
                return (
                    Err((
                        ERR_INVALID_PARAMS,
                        "path exceeds maximum length".to_string(),
                    )),
                    0,
                    false,
                );
            }
            let handle = state
                .workers
                .lock()
                .expect("workers lock poisoned")
                .get(&worker_id)
                .cloned();
            let Some(handle) = handle else {
                return (
                    Err((
                        ERR_NO_WORKERS,
                        format!("worker `{worker_id}` is not online"),
                    )),
                    0,
                    false,
                );
            };
            if let Err(e) = scope_check_workers(scope, std::slice::from_ref(&handle)) {
                return (Err(e), 0, false);
            }
            let core = state.admin_core();
            let to_rpc = |e: (u16, String)| {
                let code = if e.1.contains("RPC error -32009:") {
                    ERR_TARGET_EXISTS
                } else {
                    ctl_file_err_code(e.0)
                };
                (code, e.1)
            };
            match op.as_str() {
                "list" => {
                    let r = core
                        .worker_file_list(&worker_id, &path)
                        .await
                        .map_err(to_rpc);
                    (r, 0, true)
                }
                "stat" => {
                    let r = core
                        .worker_file_stat(&worker_id, &path)
                        .await
                        .map_err(to_rpc);
                    (r, 0, true)
                }
                "read" => {
                    let len = params
                        .get("len")
                        .and_then(Value::as_u64)
                        .map_or(FILE_CHUNK_BYTES, |l| {
                            usize::try_from(l).unwrap_or(FILE_CHUNK_BYTES)
                        })
                        .clamp(1, FILE_CHUNK_BYTES);
                    let r = core
                        .worker_file_read(&worker_id, &path, offset, len)
                        .await
                        .map_err(to_rpc);
                    let (bytes, size) = match &r {
                        Ok(v) => (
                            v.get("len").and_then(Value::as_u64).unwrap_or(0),
                            v.get("size").and_then(Value::as_u64),
                        ),
                        Err(_) => (0, None),
                    };
                    if let Some(obj) = detail.as_object_mut() {
                        obj.insert("offset".into(), json!(offset));
                        if let Some(size) = size {
                            obj.insert("size".into(), json!(size));
                        }
                    }
                    // One audit record per file: the first chunk (offset 0) or any failure.
                    (r, bytes, offset == 0)
                }
                _ => {
                    let fw: FileWriteParams = match serde_json::from_value(params.clone()) {
                        Ok(p) => p,
                        Err(e) => {
                            return (
                                Err((ERR_INVALID_PARAMS, format!("invalid write params: {e}"))),
                                0,
                                false,
                            );
                        }
                    };
                    if let Err(e) = validate_upload_id(&fw.upload_id) {
                        return (Err((ERR_INVALID_PARAMS, e.to_string())), 0, false);
                    }
                    let chunk_bytes = b64_decoded_len(&fw.b64);
                    let total = fw.offset.saturating_add(chunk_bytes);
                    if let Some(obj) = detail.as_object_mut() {
                        obj.insert("upload_id".into(), json!(fw.upload_id));
                        obj.insert("offset".into(), json!(fw.offset));
                        obj.insert("overwrite".into(), json!(fw.overwrite));
                        obj.insert("final".into(), json!(fw.final_chunk));
                    }
                    let fin = fw.final_chunk;
                    let r = core.worker_file_write(&worker_id, fw).await.map_err(to_rpc);
                    (r, total, fin)
                }
            }
        }
        .await;

    // Reads: first chunk or any failure; writes: final chunk or any failure; list/stat: always.
    let is_err = result.is_err();
    if record_ok || is_err {
        if let Some(obj) = detail.as_object_mut() {
            if op == "read" || op == "write" {
                obj.insert("bytes".into(), json!(bytes));
            }
            if let Ok(v) = &result
                && op == "list"
                && let Some(n) = v.get("entries").and_then(Value::as_array).map(Vec::len)
            {
                obj.insert("entries".into(), json!(n));
            }
            if let Ok(v) = &result
                && op == "write"
                && let Some(sz) = v.get("size").and_then(Value::as_u64)
            {
                obj.insert("size".into(), json!(sz));
            }
        }
        match &result {
            Ok(_) => state.audit.ok(&audit_action, actor.clone(), target, detail),
            Err((code, msg)) if *code == ERR_DENIED => {
                state
                    .audit
                    .denied(&audit_action, actor.clone(), target, detail, msg.clone())
            }
            Err((_, msg)) => {
                state
                    .audit
                    .error(&audit_action, actor.clone(), target, detail, msg.clone())
            }
        }
    }
    result
}

/// G11: worker-reported metadata fields are truncated before they reach an LLM (the admin
/// agent consumes `fleet list` / `fleet tool` output as tool results).
const CTL_LIST_FIELD_MAX_BYTES: usize = 128;
/// G11: maximum number of tags surfaced per worker in `fleet list`.
const CTL_LIST_MAX_TAGS: usize = 32;
// Note (G11, neon review): the 32 KiB worker-output cap + `[untrusted worker output]`
// banner moved to the LLM boundary (`admin/agent.rs`,
// `ADMIN_AGENT_WORKER_OUTPUT_MAX_BYTES` / `format_untrusted_worker_report`) so raw
// `fleet/tool` ctl results stay faithful for programmatic callers and exec output is
// covered as well.

/// Byte-bounded truncation that never splits a UTF-8 character.
/// F26: worker-to-worker copy. Enforces read authorization on the source and write
/// authorization on the destination separately, then relays one 128 KiB chunk at a time.
async fn handle_ctl_files_copy(
    params: &Value,
    state: &Arc<FleetState>,
    scope: Option<&TokenScope>,
    actor: &AuditActor,
) -> std::result::Result<Value, (i64, String)> {
    let text = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let src_worker = text("src_worker");
    let src_path = text("src_path");
    let dst_worker = text("dst_worker");
    let dst_path = text("dst_path");
    let overwrite = params
        .get("overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mkdir = params
        .get("mkdir")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut detail = json!({
        "src_worker": src_worker,
        "src_path": src_path,
        "dst_worker": dst_worker,
        "dst_path": dst_path,
        "overwrite": overwrite,
    });
    let audit_action = "fleet.files.copy";
    let target = Some(format!("{src_worker}->{dst_worker}"));

    let result: std::result::Result<Value, (i64, String)> = async {
        if src_worker.is_empty()
            || src_path.is_empty()
            || dst_worker.is_empty()
            || dst_path.is_empty()
        {
            return Err((
                ERR_INVALID_PARAMS,
                "src_worker, src_path, dst_worker and dst_path are required".to_string(),
            ));
        }
        // Authorization is deliberately split: reading the source and writing the
        // destination are different permissions and may target different workers.
        let src_params = json!({ "worker": src_worker, "path": src_path });
        if let Some(denied) = scope_check_action(scope, "fleet/files_read", &src_params) {
            return Err(denied);
        }
        let dst_params = json!({ "worker": dst_worker, "path": dst_path });
        if let Some(denied) = scope_check_action(scope, "fleet/files_write", &dst_params) {
            return Err(denied);
        }
        let (src_handle, dst_handle) = {
            let workers = state.workers.lock().expect("workers lock poisoned");
            (
                workers.get(&src_worker).cloned(),
                workers.get(&dst_worker).cloned(),
            )
        };
        let (Some(src_handle), Some(dst_handle)) = (src_handle, dst_handle) else {
            return Err((
                ERR_NO_WORKERS,
                "source and destination workers must both be online".to_string(),
            ));
        };
        if let Err(e) = scope_check_workers(scope, std::slice::from_ref(&src_handle)) {
            return Err(e);
        }
        if let Err(e) = scope_check_workers(scope, std::slice::from_ref(&dst_handle)) {
            return Err(e);
        }
        if !src_handle.caps().files {
            return Err((
                ERR_WORKER_BUSY,
                "source worker does not support file browsing".to_string(),
            ));
        }
        if !dst_handle.caps().upload {
            return Err((
                ERR_DENIED,
                "destination worker does not allow remote uploads                  (start it with --allow-remote-upload)"
                    .to_string(),
            ));
        }
        state
            .admin_core()
            .copy_worker_file(
                &src_worker,
                &src_path,
                &dst_worker,
                &dst_path,
                overwrite,
                mkdir,
            )
            .await
            .map_err(|(status, msg)| (ctl_file_err_code(status), msg))
    }
    .await;

    if let Some(obj) = detail.as_object_mut() {
        if let Ok(v) = &result {
            obj.insert(
                "bytes".into(),
                v.get("bytes").cloned().unwrap_or(Value::Null),
            );
            obj.insert(
                "sha256".into(),
                v.get("sha256").cloned().unwrap_or(Value::Null),
            );
        }
    }
    match &result {
        Ok(_) => state.audit.ok(audit_action, actor.clone(), target, detail),
        Err((code, msg)) if *code == ERR_DENIED => {
            state
                .audit
                .denied(audit_action, actor.clone(), target, detail, msg.clone())
        }
        Err((_, msg)) => {
            state
                .audit
                .error(audit_action, actor.clone(), target, detail, msg.clone())
        }
    }
    result
}

fn truncate_utf8_bounded(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

fn handle_ctl_list(
    params: &Value,
    state: &FleetState,
    scope: Option<&TokenScope>,
) -> std::result::Result<Value, (i64, String)> {
    let raw_sel = params
        .get("selector")
        .and_then(Value::as_str)
        .unwrap_or("all");
    let selector = Selector::parse(raw_sel).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;
    let mut matched = state.snapshot_workers(&selector);
    if let Some(scope) = scope {
        matched.retain(|w| scope.allows_worker(&w.eff_info()));
    }

    // G11: worker-reported strings are untrusted input for the LLM; bound their size.
    let trunc = |s: &str| truncate_utf8_bounded(s, CTL_LIST_FIELD_MAX_BYTES);
    let mut views: Vec<WorkerView> = matched
        .into_iter()
        .map(|w| {
            let (status, rtt_ms, active_tasks, inflight) = worker_metrics(&w);
            let tags: Vec<String> = w
                .effective_tags()
                .into_iter()
                .take(CTL_LIST_MAX_TAGS)
                .map(|t| trunc(&t))
                .collect();
            WorkerView {
                id: w.info.id.clone(),
                hostname: trunc(&w.info.hostname),
                os: trunc(&w.info.os),
                arch: trunc(&w.info.arch),
                version: trunc(&w.info.version),
                cwd: trunc(&w.info.cwd),
                tags,
                permission: trunc(&w.info.permission),
                allow_outside_workspace: w.info.allow_outside_workspace,
                prompt: w.info.caps.prompt,
                peer: w.info.peer.clone(),
                connected_secs: w.connected_at.elapsed().as_secs(),
                rtt_ms,
                status,
                active_tasks,
                inflight,
                draining: w.is_draining(),
                token_id: Some(w.token_id.clone()),
                token_name: Some(w.token_name.clone()),
                health: w.health_snapshot().map(|(h, _)| h),
            }
        })
        .collect();
    views.sort_by(|a, b| a.id.cmp(&b.id));

    let (active, max) = state.acp_counts();
    Ok(json!({
        "workers": views,
        "acp": {
            "active": active,
            "max": max,
        },
        // G11: tell the consuming LLM that worker-reported fields are untrusted.
        "untrusted": "worker-reported fields (hostname/os/arch/version/cwd/tags/permission) are truncated and untrusted",
    }))
}

struct FanoutWorkerOutcome {
    worker: String,
    status: &'static str,
    output: String,
    exit_code: Option<i32>,
    duration_ms: u64,
}

async fn handle_ctl_tool_fanout(
    req: &IncomingRequest,
    state: Arc<FleetState>,
    ctl_rpc: RpcClient,
    scope: Option<&TokenScope>,
    actor: &AuditActor,
) -> std::result::Result<Value, (i64, String)> {
    let raw_sel = req
        .params
        .get("selector")
        .and_then(Value::as_str)
        .ok_or_else(|| (ERR_INVALID_PARAMS, "missing `selector`".to_string()))?;
    let selector = Selector::parse(raw_sel).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;

    let is_exec = req.method == "fleet/exec";
    let (tool_name, arguments, timeout_ms, kind, task_text) = if is_exec {
        let command = req
            .params
            .get("command")
            .and_then(Value::as_str)
            .ok_or_else(|| (ERR_INVALID_PARAMS, "missing `command`".to_string()))?;
        let timeout_ms = req
            .params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(30_000);
        let mut args = json!({
            "command": command,
            "timeout_ms": timeout_ms,
        });
        if let Some(cwd) = req.params.get("cwd").and_then(Value::as_str) {
            args.as_object_mut()
                .expect("object")
                .insert("cwd".to_string(), json!(cwd));
        }
        (
            "shell".to_string(),
            args,
            timeout_ms,
            TaskKind::Exec,
            command.to_string(),
        )
    } else {
        let parsed: ToolCallParams = serde_json::from_value(req.params.clone())
            .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid tool call params: {e}")))?;
        let timeout_ms = req
            .params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(30_000);
        let text = format!("{} {}", parsed.name, parsed.arguments);
        (
            parsed.name,
            parsed.arguments,
            timeout_ms,
            TaskKind::Tool,
            text,
        )
    };

    let parallel = req
        .params
        .get("parallel")
        .and_then(Value::as_u64)
        .unwrap_or(state.cfg.max_parallel as u64)
        .clamp(1, state.cfg.max_parallel.max(1) as u64) as usize;

    let matched = state.snapshot_workers(&selector);
    if matched.is_empty() {
        return Err((
            ERR_NO_WORKERS,
            format!("no connected workers matched `{raw_sel}`"),
        ));
    }
    scope_check_workers(scope, &matched)?;

    let total = matched.len();
    let mut worker_ids: Vec<String> = matched.iter().map(|w| w.info.id.clone()).collect();
    worker_ids.sort();

    let fan_id = format!("f-{}", state.task_seq.fetch_add(1, Ordering::Relaxed));
    let task_params = if is_exec {
        json!({
            "cwd": req.params.get("cwd").and_then(Value::as_str),
            "timeout_ms": timeout_ms,
            "parallel": parallel,
        })
    } else {
        json!({
            "name": tool_name,
            "arguments": arguments,
        })
    };
    let mut rec = TaskRecord::start(
        fan_id.clone(),
        kind,
        TaskActor::from_audit("ctl", actor),
        raw_sel,
        &task_text,
        task_params,
    );
    rec.workers = worker_ids.clone();
    state.history.insert(rec);

    let req_id_json = serde_json::to_value(&req.id).unwrap_or(Value::Null);
    let fan_sem = Arc::new(Semaphore::new(parallel));
    let mut join_set = JoinSet::new();

    for worker in matched {
        let fan_permit = fan_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| (-32000, "fanout semaphore closed".to_string()))?;
        let ctl_rpc_clone = ctl_rpc.clone();
        let req_id_clone = req_id_json.clone();
        let tool_name_clone = tool_name.clone();
        let args_clone = arguments.clone();

        join_set.spawn(async move {
            let _fan_permit = fan_permit;
            let started = Instant::now();
            let Ok(_inflight_permit) = worker.inflight.clone().try_acquire_owned() else {
                let msg = "worker busy (max_inflight reached)".to_string();
                let _ = ctl_rpc_clone
                    .notify(
                        "fleet/result",
                        json!({
                            "req": req_id_clone,
                            "worker": worker.info.id,
                            "status": "busy",
                            "output": msg,
                            "isError": true,
                            "exitCode": Value::Null,
                            "duration_ms": 0,
                        }),
                    )
                    .await;
                return FanoutWorkerOutcome {
                    worker: worker.info.id.clone(),
                    status: "busy",
                    output: msg,
                    exit_code: None,
                    duration_ms: 0,
                };
            };

            let call_timeout = Duration::from_millis(timeout_ms.saturating_add(5_000));
            let rpc_res = tokio::time::timeout(
                call_timeout,
                worker.rpc.request(
                    "harness/tool_call",
                    json!({
                        "name": tool_name_clone,
                        "arguments": args_clone,
                    }),
                ),
            )
            .await;

            let (status, output, is_error, exit_code) = match rpc_res {
                Ok(Ok(val)) => {
                    let output = val
                        .get("output")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .unwrap_or_else(|| val.to_string());
                    let mut is_error = val.get("isError").and_then(Value::as_bool).unwrap_or(false);
                    let exit_code = if tool_name_clone == "shell" {
                        val.get("exitCode")
                            .and_then(Value::as_i64)
                            .and_then(|c| i32::try_from(c).ok())
                            .or_else(|| parse_shell_exit_code(&output))
                    } else {
                        None
                    };
                    if exit_code.is_some_and(|c| c != 0) {
                        is_error = true;
                    }
                    let status = if !is_error {
                        "ok"
                    } else if exit_code.is_none() && is_denied_message(&output) {
                        "denied"
                    } else {
                        "failed"
                    };
                    (status, output, is_error, exit_code)
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    let status = if msg.contains("EOF") || msg.contains("closed") {
                        "offline"
                    } else if is_denied_message(&msg) {
                        "denied"
                    } else {
                        "failed"
                    };
                    (status, msg, true, None)
                }
                Err(_) => ("timeout", "tool call timed out".to_string(), true, None),
            };

            // G11 (neon review): the raw `fleet/tool` output stays unmodified here so
            // programmatic ctl callers get faithful data (transport caps still apply);
            // the untrusted banner + size cap are applied at the LLM boundary in
            // admin/agent.rs, covering both tool and exec output.

            let duration_ms = started.elapsed().as_millis() as u64;
            let _ = ctl_rpc_clone
                .notify(
                    "fleet/result",
                    json!({
                        "req": req_id_clone,
                        "worker": worker.info.id,
                        "status": status,
                        "output": output,
                        "isError": is_error,
                        "exitCode": exit_code,
                        "duration_ms": duration_ms,
                    }),
                )
                .await;

            FanoutWorkerOutcome {
                worker: worker.info.id.clone(),
                status,
                output,
                exit_code,
                duration_ms,
            }
        });
    }

    let mut ok_count = 0usize;
    let mut failed_count = 0usize;
    let mut denied_count = 0usize;
    let mut busy_count = 0usize;
    let mut timeout_count = 0usize;
    let mut offline_count = 0usize;
    let mut worker_results: Vec<WorkerTaskResult> = Vec::with_capacity(total);

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(outcome) => {
                match outcome.status {
                    "ok" => ok_count += 1,
                    "timeout" => timeout_count += 1,
                    "offline" => offline_count += 1,
                    "denied" => denied_count += 1,
                    "busy" => busy_count += 1,
                    _ => failed_count += 1,
                }
                let code_str = outcome
                    .exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".to_string());
                let formatted = format!(
                    "=== {} ({}, exit {}) ===\n{}\n",
                    outcome.worker, outcome.status, code_str, outcome.output
                );
                state.history.append_output(&fan_id, formatted.as_bytes());
                worker_results.push(WorkerTaskResult {
                    worker: outcome.worker,
                    status: outcome.status.to_string(),
                    exit_code: outcome.exit_code,
                    duration_ms: outcome.duration_ms,
                    summary: summarize_output(&outcome.output),
                });
            }
            Err(_) => failed_count += 1,
        }
    }

    worker_results.sort_by(|a, b| a.worker.cmp(&b.worker));
    let final_status = if ok_count == total {
        "ok"
    } else if ok_count == 0 {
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
        worker_results
            .iter()
            .map(|r| format!("[{}: {}] {}", r.worker, r.status, r.summary))
            .collect::<Vec<_>>()
            .join("\n")
    };
    state.history.finish(&fan_id, final_status, |rec| {
        rec.exit_code = shared_exit_code;
        rec.summary = overall_summary;
        rec.results = worker_results;
    });

    Ok(json!({
        "workers": worker_ids,
        "total": total,
        "ok": ok_count,
        "failed": failed_count,
        "denied": denied_count,
        "busy": busy_count,
        "timeout": timeout_count,
        "offline": offline_count,
    }))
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
    pub async fn wait(mut self) -> std::result::Result<Value, (i64, String)> {
        let done_rx = self.done_rx.take().expect("wait called once");
        let deadline = Duration::from_secs(self.timeout_secs.saturating_add(15));
        let res = tokio::time::timeout(deadline, done_rx).await;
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

fn send_worker_cancel(worker: &Arc<WorkerHandle>, task_id: &str) {
    let w = Arc::clone(worker);
    let task_id = task_id.to_string();
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(async move {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                w.rpc.request("fleet/cancel", json!({ "task_id": task_id })),
            )
            .await;
        });
    }
}

impl FleetState {
    /// Removes a task entry and kills its ACP sessions. Returns whether it was still present.
    fn finish_task(&self, task_id: &str) -> bool {
        match self.remove_task(task_id) {
            Some(entry) => {
                for kill_tx in &entry.acp_kills {
                    let _ = kill_tx.send(true);
                }
                true
            }
            None => false,
        }
    }

    /// Validates and starts a prompt task on exactly one worker matched by `req.selector`.
    ///
    /// Returns once the worker acknowledged `fleet/run_task`. `start_audit` (if any) is written
    /// as `fleet.prompt.start` once the target is known and within `scope`.
    pub async fn start_prompt(
        self: &Arc<Self>,
        req: &PromptRequest,
        owner: TaskOwner,
        scope: Option<&TokenScope>,
        start_audit: Option<PromptStartAudit>,
    ) -> std::result::Result<TaskHandle, (i64, String)> {
        if let Some(ref sid) = req.resume_session {
            validate_session_id(sid)
                .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid `resume_session`: {e}")))?;
        }
        let raw_sel = req.selector.as_str();
        let selector = Selector::parse(raw_sel).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;
        let matched = self.snapshot_workers(&selector);
        if matched.is_empty() {
            return Err((
                ERR_NO_WORKERS,
                format!("no connected workers matched `{raw_sel}`"),
            ));
        }
        scope_check_workers(scope, &matched)?;
        if matched.len() > 1 {
            return Err((
                ERR_INVALID_PARAMS,
                format!(
                    "fleet/prompt requires a selector matching exactly 1 worker (matched {})",
                    matched.len()
                ),
            ));
        }
        let worker = matched.into_iter().next().expect("checked len == 1");

        // Only now is the target known and in scope: record the start.
        if let Some(start_audit) = start_audit {
            let mut start_detail = start_audit.detail;
            if let Some(obj) = start_detail.as_object_mut() {
                obj.insert("workers".to_string(), json!([worker.info.id.clone()]));
            }
            self.audit.ok(
                "fleet.prompt.start",
                start_audit.actor,
                start_audit.target,
                start_detail,
            );
        }

        if !worker.info.caps.prompt {
            return Err((
                ERR_DENIED,
                format!("worker `{}` does not allow remote prompts", worker.info.id),
            ));
        }
        if req.resume_session.is_some() && !worker.info.caps.sessions {
            return Err((
                ERR_WORKER_BUSY,
                "worker does not support session resume".to_string(),
            ));
        }

        let max_tasks = worker.caps().max_tasks.max(1);
        if worker
            .active_tasks
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                if cur < max_tasks { Some(cur + 1) } else { None }
            })
            .is_err()
        {
            return Err((
                ERR_WORKER_BUSY,
                format!("worker `{}` is at max concurrent tasks", worker.info.id),
            ));
        }
        let active_guard = ActiveTaskGuard {
            worker: Arc::clone(&worker),
        };

        let permit = tokio::time::timeout(
            Duration::from_secs(req.queue_secs),
            self.acp_slots.clone().acquire_owned(),
        )
        .await
        .map_err(|_| {
            (
                ERR_ACP_CAPACITY,
                "server ACP capacity exhausted (queue timeout)".to_string(),
            )
        })?
        .map_err(|_| (-32000, "ACP semaphore closed".to_string()))?;

        let task_id = format!("t-{}", self.task_seq.fetch_add(1, Ordering::Relaxed));
        let ticket = random_hex(16);
        let (events_tx, events_rx) = mpsc::channel::<Value>(EVENT_CHANNEL_BOUND);
        let (done_tx, done_rx) = oneshot::channel::<Value>();
        let dropped = Arc::new(AtomicU64::new(0));

        self.tasks.lock().expect("tasks lock poisoned").insert(
            task_id.clone(),
            TaskEntry {
                worker_id: worker.info.id.clone(),
                worker_conn_id: worker.conn_id,
                token_id: worker.token_id.clone(),
                token_name: worker.token_name.clone(),
                ticket: ticket.clone(),
                owner,
                first_slot: Some(permit),
                acp_count: 0,
                acp_kills: Vec::new(),
                events: events_tx,
                done: Some(done_tx),
                dropped: Arc::clone(&dropped),
            },
        );

        // From here on the handle owns the entry: early returns drop it, which cleans up.
        let mut handle = TaskHandle {
            task_id: task_id.clone(),
            worker_id: worker.info.id.clone(),
            events: Some(events_rx),
            state: Arc::clone(self),
            worker: Arc::clone(&worker),
            done_rx: Some(done_rx),
            dropped,
            timeout_secs: req.timeout_secs,
            finished: false,
            _active_guard: active_guard,
        };

        let run_params = RunTaskParams {
            task_id: task_id.clone(),
            ticket,
            prompt: req.prompt.clone(),
            backend: req.backend.clone(),
            model: req.model.clone(),
            reasoning: req.reasoning.clone(),
            timeout_secs: Some(req.timeout_secs),
            show_thoughts: req.show_thoughts,
            advisor: req.advisor.clone(),
            resume_session: req.resume_session.clone(),
        };
        let run_payload = serde_json::to_value(&run_params)
            .map_err(|e| (-32000, format!("failed to serialize run_task params: {e}")))?;

        let ack_res = tokio::time::timeout(
            Duration::from_secs(15),
            worker.rpc.request("fleet/run_task", run_payload),
        )
        .await;
        match ack_res {
            Ok(Ok(_)) => Ok(handle),
            Ok(Err(err)) => {
                // The worker never started it: no cancel RPC needed.
                handle.finished = true;
                self.finish_task(&task_id);
                Err((
                    ERR_WORKER_DISCONNECTED,
                    format!("worker rejected or failed run_task: {err}"),
                ))
            }
            Err(_) => {
                handle.finished = true;
                self.finish_task(&task_id);
                Err((
                    ERR_TIMEOUT,
                    "timed out waiting for worker run_task acknowledgement".to_string(),
                ))
            }
        }
    }

    /// Cancels a running prompt task after checking `scope` and ownership.
    ///
    /// `expected_worker` (admin API) additionally requires the task to run on that worker.
    /// `caller_token_id` (G12, ctl authority) must match the token that started the task, so
    /// one authorized ctl connection cannot cancel another controller's task by guessing the
    /// sequential `t-N` ids. Returns `Ok(false)` when the task is unknown or already finished.
    pub fn cancel_task(
        &self,
        task_id: &str,
        authority: CancelAuthority,
        scope: Option<&TokenScope>,
        expected_worker: Option<&str>,
        caller_token_id: Option<&str>,
    ) -> std::result::Result<bool, (i64, String)> {
        let (worker_id, owner, task_token_id) = {
            let tasks = self.tasks.lock().expect("tasks lock poisoned");
            let Some(entry) = tasks.get(task_id) else {
                return Ok(false);
            };
            (
                entry.worker_id.clone(),
                entry.owner,
                Some(entry.token_id.clone()),
            )
        };
        if expected_worker.is_some_and(|w| w != worker_id) {
            return Ok(false);
        }
        if let Some(scope) = scope.filter(|sc| !sc.workers.is_empty()) {
            let in_scope = self
                .workers
                .lock()
                .expect("workers lock poisoned")
                .get(&worker_id)
                .is_some_and(|w| scope.allows_worker(&w.eff_info()));
            if !in_scope {
                return Err((
                    ERR_DENIED,
                    format!("token scope does not cover worker(s): {worker_id}"),
                ));
            }
        }
        // G12 (neon review): fail closed — when the task was started by a specific ctl
        // token, the caller must present that same token (a tokenless/unauthenticated ctl
        // connection must not cancel another controller's task).
        if authority == CancelAuthority::Ctl
            && let Some(task_token) = task_token_id.as_deref()
            && !task_token.is_empty()
            && caller_token_id != Some(task_token)
        {
            return Err((
                ERR_DENIED,
                format!("task `{task_id}` belongs to another controller token"),
            ));
        }
        match (authority, owner) {
            (CancelAuthority::AdminFull, _)
            | (CancelAuthority::Ctl, TaskOwner::Ctl(_))
            | (CancelAuthority::AdminOperator, TaskOwner::Admin(_)) => {}
            (CancelAuthority::Ctl, TaskOwner::Admin(_)) => {
                return Err((
                    ERR_DENIED,
                    format!("task `{task_id}` was started from the admin panel"),
                ));
            }
            (CancelAuthority::AdminOperator, TaskOwner::Ctl(_)) => {
                return Err((
                    ERR_DENIED,
                    format!("task `{task_id}` belongs to a fleet controller (requires admin)"),
                ));
            }
        }

        {
            let tasks = self.tasks.lock().expect("tasks lock poisoned");
            let Some(entry) = tasks.get(task_id) else {
                return Ok(false);
            };
            for kill_tx in &entry.acp_kills {
                let _ = kill_tx.send(true);
            }
        }
        let worker = self
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(&worker_id)
            .cloned();
        if let Some(w) = worker {
            send_worker_cancel(&w, task_id);
        }
        Ok(true)
    }

    /// G12: cancels every running task started by `token_id` (token freeze/revoke must stop
    /// work it already started, not just future connections). Returns the number cancelled.
    pub fn cancel_tasks_of_token(&self, token_id: &str) -> usize {
        let ids: Vec<String> = {
            let tasks = self.tasks.lock().expect("tasks lock poisoned");
            tasks
                .iter()
                .filter(|(_, e)| e.token_id == token_id)
                .map(|(id, _)| id.clone())
                .collect()
        };
        let mut cancelled = 0usize;
        for id in ids {
            if self
                .cancel_task(&id, CancelAuthority::AdminFull, None, None, None)
                .unwrap_or(false)
            {
                cancelled += 1;
            }
        }
        cancelled
    }

    /// Owner of a running task (`None` if unknown / finished).
    pub fn task_owner(&self, task_id: &str) -> Option<(TaskOwner, String)> {
        self.tasks
            .lock()
            .expect("tasks lock poisoned")
            .get(task_id)
            .map(|e| (e.owner, e.worker_id.clone()))
    }

    fn emit_task_event(&self, task_id: &str, event: Value) {
        let tasks = self.tasks.lock().expect("tasks lock poisoned");
        if let Some(entry) = tasks.get(task_id)
            && entry.events.try_send(event).is_err()
        {
            entry.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Handles a worker `fleet/permission_request` RPC, queuing a pending approval and awaiting
    /// an operator/controller decision or timeout.
    pub async fn handle_permission_request(
        self: &Arc<Self>,
        worker: &Arc<WorkerHandle>,
        params: Value,
    ) -> Value {
        let Ok(req) = serde_json::from_value::<PermissionRequestParams>(params) else {
            return json!({
                "decision": "deny",
                "approval_id": Value::Null,
                "reason": "invalid params",
            });
        };
        let title = truncate_chars_plain(&req.title, APPROVAL_TITLE_MAX_CHARS);
        let summary = truncate_chars_plain(&req.summary, APPROVAL_SUMMARY_MAX_CHARS);
        let timeout_secs = req
            .timeout_secs
            .unwrap_or(APPROVAL_DEFAULT_TIMEOUT_SECS)
            .clamp(APPROVAL_MIN_TIMEOUT_SECS, APPROVAL_MAX_TIMEOUT_SECS);
        let worker_actor = AuditActor::new("worker")
            .token(worker.token_id.clone(), worker.token_name.clone())
            .peer_str(worker.info.peer.clone());

        // Prompt tasks look up their existing TaskEntry; exec approvals use the task id
        // "exec:<exec_id>" and resolve against the live exec registry. Exec approvals have no
        // task event stream, so they are surfaced only through GET /api/approvals.
        let (owner, event_stream) = {
            let tasks = self.tasks.lock().expect("tasks lock poisoned");
            match tasks.get(&req.task_id) {
                Some(entry) => {
                    if entry.worker_id != worker.info.id || entry.worker_conn_id != worker.conn_id {
                        return json!({
                            "decision": "deny",
                            "approval_id": Value::Null,
                            "reason": "unknown task",
                        });
                    }
                    (
                        entry.owner,
                        Some((entry.events.clone(), Arc::clone(&entry.dropped))),
                    )
                }
                None => {
                    drop(tasks);
                    let Some(exec_id) = req.task_id.strip_prefix("exec:").filter(|s| !s.is_empty())
                    else {
                        return json!({
                            "decision": "deny",
                            "approval_id": Value::Null,
                            "reason": "unknown task",
                        });
                    };
                    let execs = self.execs.lock().expect("execs lock poisoned");
                    if let Some(exec) = execs.get(exec_id)
                        && (exec.worker_id != worker.info.id
                            || exec.worker_conn_id != worker.conn_id)
                    {
                        return json!({
                            "decision": "deny",
                            "approval_id": Value::Null,
                            "reason": "unknown exec",
                        });
                    }
                    // Streamed execs are registered in execs; controller exec fan-out uses
                    // harness/tool_call and has no entry. In both cases the worker's
                    // authenticated connection is the only authority needed to queue it.
                    (TaskOwner::Admin(0), None)
                }
            }
        };

        let (approval_id, expires_ms, rx) = {
            let mut approvals = self.approvals.lock().expect("approvals lock poisoned");
            let per_task = approvals
                .values()
                .filter(|a| a.task_id == req.task_id)
                .count();
            if approvals.len() >= APPROVAL_MAX_PENDING || per_task >= APPROVAL_MAX_PENDING_PER_TASK
            {
                drop(approvals);
                self.audit.denied(
                    "fleet.approval.request",
                    worker_actor,
                    Some(worker.info.id.clone()),
                    json!({
                        "task_id": req.task_id,
                        "title": title,
                        "kind": req.kind,
                        "timeout_secs": timeout_secs,
                    }),
                    "approval queue full",
                );
                return json!({
                    "decision": "deny",
                    "approval_id": Value::Null,
                    "reason": "approval queue full",
                });
            }

            let approval_id = format!("ap-{}", random_hex(16));
            let created_ms = now_ms();
            let expires_ms = created_ms.saturating_add(timeout_secs.saturating_mul(1000));
            let (tx, rx) = oneshot::channel();
            approvals.insert(
                approval_id.clone(),
                ApprovalEntry {
                    approval_id: approval_id.clone(),
                    task_id: req.task_id.clone(),
                    worker_id: worker.info.id.clone(),
                    worker_conn_id: worker.conn_id,
                    owner,
                    title: title.clone(),
                    kind: req.kind.clone(),
                    summary: summary.clone(),
                    created_ms,
                    expires_ms,
                    reply: tx,
                },
            );
            (approval_id, expires_ms, rx)
        };

        let event = json!({
            "type": "permission_request",
            "approval_id": approval_id,
            "title": title,
            // Not `kind`: the admin hub renames the event `type` to `kind`.
            "tool_kind": req.kind,
            "summary": summary,
            "timeout_secs": timeout_secs,
            "expires_ms": expires_ms,
        });
        if let Some((events_tx, dropped)) = event_stream
            && events_tx.try_send(event).is_err()
        {
            dropped.fetch_add(1, Ordering::Relaxed);
        }

        self.audit.ok(
            "fleet.approval.request",
            worker_actor,
            Some(worker.info.id.clone()),
            json!({
                "approval_id": approval_id,
                "task_id": req.task_id,
                "title": title,
                "kind": req.kind,
                "timeout_secs": timeout_secs,
            }),
        );

        match tokio::time::timeout(Duration::from_secs(timeout_secs), rx).await {
            Ok(Ok(true)) => json!({
                "decision": "allow",
                "approval_id": approval_id,
                "reason": Value::Null,
            }),
            Ok(Ok(false)) => json!({
                "decision": "deny",
                "approval_id": approval_id,
                "reason": "denied",
            }),
            Ok(Err(_)) => json!({
                "decision": "deny",
                "approval_id": approval_id,
                "reason": "task finished",
            }),
            Err(_) => {
                let removed = self
                    .approvals
                    .lock()
                    .expect("approvals lock poisoned")
                    .remove(&approval_id);
                if removed.is_some() {
                    self.audit.ok(
                        "fleet.approval.timeout",
                        AuditActor::system(),
                        Some(worker.info.id.clone()),
                        json!({
                            "approval_id": approval_id,
                            "task_id": req.task_id,
                            "decision": "deny",
                        }),
                    );
                    self.emit_task_event(
                        &req.task_id,
                        json!({
                            "type": "permission_resolved",
                            "approval_id": approval_id,
                            "decision": "deny",
                            "by": Value::Null,
                            "reason": "timeout",
                        }),
                    );
                }
                json!({
                    "decision": "deny",
                    "approval_id": approval_id,
                    "reason": "timeout",
                })
            }
        }
    }

    /// Resolves a pending remote approval request.
    ///
    /// Returns `Ok(false)` when `approval_id` is unknown/already resolved or the target worker
    /// connection is gone. Returns `Err((ERR_DENIED, ...))` on authority mismatch without removing
    /// the pending entry.
    pub fn resolve_approval(
        &self,
        approval_id: &str,
        allow: bool,
        authority: ApprovalAuthority,
        actor: AuditActor,
    ) -> std::result::Result<bool, (i64, String)> {
        let entry = {
            let mut approvals = self.approvals.lock().expect("approvals lock poisoned");
            let Some(existing) = approvals.get(approval_id) else {
                return Ok(false);
            };
            let denied_reason = match (authority, existing.owner) {
                (ApprovalAuthority::AdminFull, _) => None,
                (ApprovalAuthority::Ctl(c), TaskOwner::Ctl(o)) if c == o => None,
                (ApprovalAuthority::Ctl(_), TaskOwner::Ctl(_)) => {
                    Some("approval belongs to another fleet controller".to_string())
                }
                (ApprovalAuthority::Ctl(_), TaskOwner::Admin(_)) => Some(format!(
                    "task `{}` was started from the admin panel",
                    existing.task_id
                )),
                (ApprovalAuthority::AdminOperator, TaskOwner::Admin(_)) => None,
                (ApprovalAuthority::AdminOperator, TaskOwner::Ctl(_)) => Some(format!(
                    "task `{}` belongs to a fleet controller (requires admin)",
                    existing.task_id
                )),
            };
            if let Some(reason) = denied_reason {
                let detail = json!({
                    "approval_id": existing.approval_id,
                    "task_id": existing.task_id,
                    "decision": if allow { "allow" } else { "deny" },
                    "title": existing.title,
                    "owner": existing.owner,
                });
                let target = Some(existing.worker_id.clone());
                drop(approvals);
                self.audit.denied(
                    "fleet.approval.resolve",
                    actor,
                    target,
                    detail,
                    reason.clone(),
                );
                return Err((ERR_DENIED, reason));
            }
            approvals
                .remove(approval_id)
                .expect("checked present under lock")
        };

        let still_connected = self
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(&entry.worker_id)
            .is_some_and(|w| w.conn_id == entry.worker_conn_id);
        if !still_connected {
            return Ok(false);
        }

        let _ = entry.reply.send(allow);
        let decision_str = if allow { "allow" } else { "deny" };
        let by = actor.token_name.clone().or_else(|| actor.role.clone());
        self.emit_task_event(
            &entry.task_id,
            json!({
                "type": "permission_resolved",
                "approval_id": entry.approval_id,
                "decision": decision_str,
                "by": by,
                "reason": Value::Null,
            }),
        );
        self.audit.ok(
            "fleet.approval.resolve",
            actor,
            Some(entry.worker_id),
            json!({
                "approval_id": entry.approval_id,
                "task_id": entry.task_id,
                "decision": decision_str,
                "title": entry.title,
                "owner": entry.owner,
            }),
        );
        Ok(true)
    }

    /// Lists all pending remote approvals, sorted by `created_ms`.
    pub fn list_approvals(&self) -> Vec<ApprovalView> {
        let mut views: Vec<ApprovalView> = self
            .approvals
            .lock()
            .expect("approvals lock poisoned")
            .values()
            .map(|a| ApprovalView {
                approval_id: a.approval_id.clone(),
                task_id: a.task_id.clone(),
                worker_id: a.worker_id.clone(),
                owner: a.owner,
                title: a.title.clone(),
                kind: a.kind.clone(),
                summary: a.summary.clone(),
                created_ms: a.created_ms,
                expires_ms: a.expires_ms,
            })
            .collect();
        views.sort_by(|a, b| {
            a.created_ms
                .cmp(&b.created_ms)
                .then_with(|| a.approval_id.cmp(&b.approval_id))
        });
        views
    }

    /// Returns the `worker_id` associated with a pending approval, if any.
    pub fn approval_worker(&self, approval_id: &str) -> Option<String> {
        self.approvals
            .lock()
            .expect("approvals lock poisoned")
            .get(approval_id)
            .map(|a| a.worker_id.clone())
    }
}

fn truncate_chars_plain(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Server-side routing entry for a running `fleet/exec_stream` command.
struct ExecEntry {
    worker_id: String,
    worker_conn_id: u64,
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

impl FleetState {
    /// Connected worker by id.
    pub fn worker(&self, id: &str) -> Option<Arc<WorkerHandle>> {
        self.workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned()
    }

    /// Starts `req.command` on `worker` and streams its output.
    ///
    /// Workers with `caps.exec_stream` get `fleet/exec_stream` (chunked `fleet/exec_out`
    /// notifications); older workers fall back to `harness/tool_call {name: "shell"}` and their
    /// whole output is delivered as a single chunk. Both paths keep the worker-side permission,
    /// allowlist, workspace and sandbox checks. Output is bounded: when the consumer lags,
    /// chunks are dropped and reported as [`ExecEvent::Gap`].
    pub fn start_exec(
        self: &Arc<Self>,
        worker: &Arc<WorkerHandle>,
        req: ExecRequest,
    ) -> ExecHandle {
        let exec_id = format!("x-{}", self.task_seq.fetch_add(1, Ordering::Relaxed));
        let (tx, events) = mpsc::channel(EXEC_EVENT_BOUND);
        let (done_tx, done) = oneshot::channel();
        let pending_gap = Arc::new(AtomicU64::new(0));
        let received = Arc::new(AtomicU64::new(0));
        let streamed = worker.info.caps.exec_stream;
        if streamed {
            self.execs.lock().expect("execs lock poisoned").insert(
                exec_id.clone(),
                ExecEntry {
                    worker_id: worker.info.id.clone(),
                    worker_conn_id: worker.conn_id,
                    tx: tx.clone(),
                    pending_gap: Arc::clone(&pending_gap),
                    received: Arc::clone(&received),
                },
            );
        }
        let state = Arc::clone(self);
        let worker_id = worker.info.id.clone();
        let worker = Arc::clone(worker);
        let id = exec_id.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let mut result = ExecResult {
                exec_id: id.clone(),
                worker: worker.info.id.clone(),
                status: "failed".to_string(),
                exit_code: None,
                duration_ms: 0,
                error: None,
                dropped_bytes: 0,
                streamed,
            };
            let call_timeout = Duration::from_millis(req.timeout_ms.saturating_add(10_000));
            match worker.inflight.clone().try_acquire_owned() {
                Err(_) => {
                    result.status = "busy".to_string();
                    result.error = Some("worker busy (max_inflight reached)".to_string());
                }
                Ok(_permit) if streamed => {
                    let mut params = json!({
                        "exec_id": id,
                        "command": req.command,
                        "timeout_ms": req.timeout_ms,
                        "max_bytes": req.max_bytes,
                    });
                    if let Some(cwd) = &req.cwd {
                        params["cwd"] = json!(cwd);
                    }
                    let res = tokio::time::timeout(
                        call_timeout,
                        worker.rpc.request("fleet/exec_stream", params),
                    )
                    .await;
                    match res {
                        Ok(Ok(val)) => {
                            result.status = val
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("failed")
                                .to_string();
                            result.exit_code = val
                                .get("exitCode")
                                .and_then(Value::as_i64)
                                .and_then(|c| i32::try_from(c).ok());
                            result.dropped_bytes = val
                                .get("dropped_bytes")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            // The response is resolved by the RPC reader directly while
                            // `fleet/exec_out` goes through the notification task, so output
                            // sent before the response may still be queued. Wait for it.
                            wait_exec_out_drained(
                                &received,
                                val.get("chunks").and_then(Value::as_u64),
                            )
                            .await;
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            result.status = if msg.contains("EOF") || msg.contains("closed") {
                                "offline"
                            } else if is_denied_message(&msg) || msg.contains("disabled") {
                                "denied"
                            } else if msg.contains("draining") || msg.contains("capacity") {
                                "busy"
                            } else {
                                "failed"
                            }
                            .to_string();
                            result.error = Some(msg);
                        }
                        Err(_) => {
                            result.status = "timeout".to_string();
                            result.error = Some("exec timed out".to_string());
                            let w = Arc::clone(&worker);
                            let cid = id.clone();
                            tokio::spawn(async move {
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(5),
                                    w.rpc
                                        .request("fleet/exec_cancel", json!({ "exec_id": cid })),
                                )
                                .await;
                            });
                        }
                    }
                }
                Ok(_permit) => {
                    let mut args = json!({ "command": req.command, "timeout_ms": req.timeout_ms });
                    if let Some(cwd) = &req.cwd {
                        args["cwd"] = json!(cwd);
                    }
                    let res = tokio::time::timeout(
                        call_timeout,
                        worker.rpc.request(
                            "harness/tool_call",
                            json!({ "name": "shell", "arguments": args }),
                        ),
                    )
                    .await;
                    match res {
                        Ok(Ok(val)) => {
                            let output = val
                                .get("output")
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                                .unwrap_or_else(|| val.to_string());
                            let is_error =
                                val.get("isError").and_then(Value::as_bool).unwrap_or(false);
                            result.exit_code = val
                                .get("exitCode")
                                .and_then(Value::as_i64)
                                .and_then(|c| i32::try_from(c).ok())
                                .or_else(|| parse_shell_exit_code(&output));
                            result.status = if result.exit_code == Some(0) && !is_error {
                                "ok"
                            } else if result.exit_code.is_none() && is_denied_message(&output) {
                                "denied"
                            } else {
                                "failed"
                            }
                            .to_string();
                            let mut data = output.into_bytes();
                            let cap = usize::try_from(req.max_bytes).unwrap_or(usize::MAX);
                            if data.len() > cap {
                                let extra = (data.len() - cap) as u64;
                                data.truncate(cap);
                                let _ = tx.try_send(ExecEvent::Out {
                                    stream: "stdout".to_string(),
                                    data,
                                });
                                let _ = tx.try_send(ExecEvent::Gap { bytes: extra });
                                result.dropped_bytes = extra;
                            } else {
                                let _ = tx.try_send(ExecEvent::Out {
                                    stream: "stdout".to_string(),
                                    data,
                                });
                            }
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            result.status = if msg.contains("EOF") || msg.contains("closed") {
                                "offline"
                            } else if is_denied_message(&msg) {
                                "denied"
                            } else {
                                "failed"
                            }
                            .to_string();
                            result.error = Some(msg);
                        }
                        Err(_) => {
                            result.status = "timeout".to_string();
                            result.error = Some("tool call timed out".to_string());
                        }
                    }
                }
            }
            state.execs.lock().expect("execs lock poisoned").remove(&id);
            let late_gap = pending_gap.swap(0, Ordering::Relaxed);
            if late_gap > 0 {
                result.dropped_bytes = result.dropped_bytes.saturating_add(late_gap);
                let _ = tx.try_send(ExecEvent::Gap { bytes: late_gap });
            }
            drop(tx);
            result.duration_ms = started.elapsed().as_millis() as u64;
            let _ = done_tx.send(result);
        });
        ExecHandle {
            exec_id,
            worker_id,
            events,
            done,
        }
    }

    /// Asks the worker running `exec_id` to kill it. `expected_worker` must match.
    pub fn cancel_exec(&self, exec_id: &str, expected_worker: &str) -> bool {
        let found = {
            let execs = self.execs.lock().expect("execs lock poisoned");
            execs
                .get(exec_id)
                .filter(|e| e.worker_id == expected_worker)
                .map(|e| e.worker_id.clone())
        };
        let Some(worker_id) = found else {
            return false;
        };
        let Some(w) = self.worker(&worker_id) else {
            return false;
        };
        let exec_id = exec_id.to_string();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                w.rpc
                    .request("fleet/exec_cancel", json!({ "exec_id": exec_id })),
            )
            .await;
        });
        true
    }

    /// Routes a worker `fleet/exec_out` notification to the exec's consumer.
    fn route_exec_out(&self, worker_id: &str, conn_id: u64, params: &Value) {
        let Some(exec_id) = params.get("exec_id").and_then(Value::as_str) else {
            return;
        };
        let execs = self.execs.lock().expect("execs lock poisoned");
        let Some(entry) = execs.get(exec_id) else {
            return;
        };
        if entry.worker_id != worker_id || entry.worker_conn_id != conn_id {
            return;
        }
        // Count every notification that belongs to this exec, even if it is malformed or
        // becomes a gap below, so the exec task's drain wait always terminates.
        let _guard = ReceivedGuard(&entry.received);
        let ev = if let Some(gap) = params.get("gap").and_then(Value::as_u64) {
            ExecEvent::Gap { bytes: gap }
        } else {
            let stream = match params.get("stream").and_then(Value::as_str) {
                Some("stderr") => "stderr",
                _ => "stdout",
            };
            let Some(data) = params
                .get("b64")
                .and_then(Value::as_str)
                .and_then(crate::fleet::proto::b64_decode)
            else {
                return;
            };
            ExecEvent::Out {
                stream: stream.to_string(),
                data,
            }
        };
        let size = match &ev {
            ExecEvent::Out { data, .. } => data.len() as u64,
            ExecEvent::Gap { bytes } => *bytes,
        };
        let pending = entry.pending_gap.swap(0, Ordering::Relaxed);
        if pending > 0
            && entry
                .tx
                .try_send(ExecEvent::Gap { bytes: pending })
                .is_err()
        {
            entry
                .pending_gap
                .fetch_add(pending + size, Ordering::Relaxed);
            return;
        }
        if entry.tx.try_send(ev).is_err() {
            entry.pending_gap.fetch_add(size, Ordering::Relaxed);
        }
    }
}

/// Increments the received counter on drop, i.e. after the event was handed to the consumer
/// (or turned into a gap), so a waiter that sees the count also sees the event.
struct ReceivedGuard<'a>(&'a AtomicU64);

impl Drop for ReceivedGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Release);
    }
}

/// Upper bound for waiting on in-flight `fleet/exec_out` notifications after the response.
const EXEC_DRAIN_DEADLINE: Duration = Duration::from_secs(2);
/// Grace cap for workers that do not report `chunks` (older builds).
const EXEC_DRAIN_LEGACY_CAP: Duration = Duration::from_millis(200);

/// Waits until every `fleet/exec_out` the worker sent before its response has been routed.
///
/// With `expected` (the worker's `chunks` count) this is exact: poll until `received >=
/// expected`, bounded by [`EXEC_DRAIN_DEADLINE`] so a lost notification cannot hang the exec.
/// Older workers omit `chunks`; then we can only approximate: wait until the counter has been
/// stable for two consecutive 10 ms polls (capped at [`EXEC_DRAIN_LEGACY_CAP`]). That is a
/// heuristic (a notification queued behind a >20 ms stall could still be lost) but is strictly
/// better than the previous behavior and costs ~20 ms per exec.
async fn wait_exec_out_drained(received: &AtomicU64, expected: Option<u64>) {
    let poll = Duration::from_millis(10);
    let start = Instant::now();
    match expected {
        Some(n) => {
            while received.load(Ordering::Acquire) < n && start.elapsed() < EXEC_DRAIN_DEADLINE {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        None => {
            let mut last = received.load(Ordering::Acquire);
            let mut stable = 0;
            while stable < 2 && start.elapsed() < EXEC_DRAIN_LEGACY_CAP {
                tokio::time::sleep(poll).await;
                let now = received.load(Ordering::Acquire);
                if now == last {
                    stable += 1;
                } else {
                    stable = 0;
                    last = now;
                }
            }
        }
    }
}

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

impl FleetState {
    fn shell_worker(&self, shell_id: &str) -> Option<(Arc<WorkerHandle>, u64)> {
        let (worker_id, conn_id) = {
            let shells = self.shells.lock().expect("shells lock poisoned");
            let entry = shells.get(shell_id)?;
            (entry.worker_id.clone(), entry.worker_conn_id)
        };
        let worker = self.worker(&worker_id)?;
        if worker.conn_id != conn_id {
            return None;
        }
        Some((worker, conn_id))
    }

    /// Opens an interactive PTY shell on `worker`.
    pub async fn open_shell(
        self: &Arc<Self>,
        worker: &Arc<WorkerHandle>,
        cols: u16,
        rows: u16,
        owner_token_id: &str,
        owner_name: &str,
    ) -> Result<ShellHandle, (i64, String)> {
        if !worker.caps().shell_pty {
            return Err((
                ERR_DENIED,
                "remote shell is disabled on this worker (start it with --allow-remote-shell)"
                    .to_string(),
            ));
        }
        let shell_id = format!("s-{}", self.task_seq.fetch_add(1, Ordering::Relaxed));
        let (tx, events) = mpsc::channel(SHELL_EVENT_BOUND);
        {
            let mut shells = self.shells.lock().expect("shells lock poisoned");
            if shells.len() >= MAX_SERVER_SHELLS {
                return Err((
                    ERR_WORKER_BUSY,
                    format!("server max open shells ({MAX_SERVER_SHELLS}) reached"),
                ));
            }
            shells.insert(
                shell_id.clone(),
                ShellEntry {
                    worker_id: worker.info.id.clone(),
                    worker_conn_id: worker.conn_id,
                    tx: Some(tx),
                    owner_token_id: owner_token_id.to_string(),
                    owner_name: owner_name.to_string(),
                    sandbox: String::new(),
                    pid: None,
                    started_ms: now_ms(),
                    detached_since_ms: None,
                    generation: 1,
                    viewers: Vec::new(),
                },
            );
        }

        let res = tokio::time::timeout(
            SHELL_OPEN_TIMEOUT,
            worker.rpc.request(
                "shell/open",
                json!({
                    "shell_id": shell_id,
                    "cols": cols,
                    "rows": rows,
                }),
            ),
        )
        .await;

        match res {
            Ok(Ok(val)) => {
                let sandbox = val
                    .get("sandbox")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let pid = val.get("pid").and_then(Value::as_i64);
                {
                    let mut shells = self.shells.lock().expect("shells lock poisoned");
                    if let Some(entry) = shells.get_mut(&shell_id) {
                        entry.sandbox = sandbox.clone();
                        entry.pid = pid;
                    }
                }
                Ok(ShellHandle {
                    shell_id,
                    worker_id: worker.info.id.clone(),
                    sandbox,
                    pid,
                    events,
                })
            }
            Ok(Err(err)) => {
                self.shells
                    .lock()
                    .expect("shells lock poisoned")
                    .remove(&shell_id);
                Err(parse_rpc_error(&err))
            }
            Err(_) => {
                self.shells
                    .lock()
                    .expect("shells lock poisoned")
                    .remove(&shell_id);
                let w = Arc::clone(worker);
                let sid = shell_id.clone();
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(
                        SHELL_CLOSE_TIMEOUT,
                        w.rpc.request("shell/close", json!({ "shell_id": sid })),
                    )
                    .await;
                });
                Err((ERR_TIMEOUT, "shell/open timed out".to_string()))
            }
        }
    }

    /// Sends raw keyboard input bytes to an open shell.
    pub async fn shell_input(&self, shell_id: &str, data: &[u8]) -> bool {
        let Some((worker, _)) = self.shell_worker(shell_id) else {
            return false;
        };
        if data.is_empty() {
            return true;
        }
        for chunk in data.chunks(crate::fleet::proto::SHELL_INPUT_MAX_BYTES) {
            if worker
                .rpc
                .notify(
                    "shell/input",
                    json!({
                        "shell_id": shell_id,
                        "b64": b64_encode(chunk),
                    }),
                )
                .await
                .is_err()
            {
                return false;
            }
        }
        true
    }

    /// Sends a terminal resize notification to an open shell.
    pub async fn shell_resize(&self, shell_id: &str, cols: u16, rows: u16) -> bool {
        let Some((worker, _)) = self.shell_worker(shell_id) else {
            return false;
        };
        worker
            .rpc
            .notify(
                "shell/resize",
                json!({
                    "shell_id": shell_id,
                    "cols": cols,
                    "rows": rows,
                }),
            )
            .await
            .is_ok()
    }

    /// Acknowledges `bytes` of shell output consumed, advancing the worker's credit window.
    pub async fn shell_ack(&self, shell_id: &str, bytes: u64) -> bool {
        let Some((worker, _)) = self.shell_worker(shell_id) else {
            return false;
        };
        if bytes == 0 {
            return true;
        }
        worker
            .rpc
            .notify(
                "shell/ack",
                json!({
                    "shell_id": shell_id,
                    "bytes": bytes,
                }),
            )
            .await
            .is_ok()
    }

    /// Requests the worker to close `shell_id` (5s timeout), then unregisters it.
    pub async fn close_shell(&self, shell_id: &str) {
        if let Some((worker, _)) = self.shell_worker(shell_id) {
            let _ = tokio::time::timeout(
                SHELL_CLOSE_TIMEOUT,
                worker
                    .rpc
                    .request("shell/close", json!({ "shell_id": shell_id })),
            )
            .await;
        }
        self.shells
            .lock()
            .expect("shells lock poisoned")
            .remove(shell_id);
    }

    async fn close_shell_on_conn(&self, shell_id: &str, worker_id: &str, conn_id: u64) {
        if let Some(worker) = self.worker(worker_id)
            && worker.conn_id == conn_id
        {
            let _ = tokio::time::timeout(
                SHELL_CLOSE_TIMEOUT,
                worker
                    .rpc
                    .request("shell/close", json!({ "shell_id": shell_id })),
            )
            .await;
        }
        self.shells
            .lock()
            .expect("shells lock poisoned")
            .remove(shell_id);
    }

    /// Routes a worker `shell/output` notification to the shell consumer.
    fn route_shell_output(self: &Arc<Self>, worker_id: &str, conn_id: u64, params: &Value) {
        let Some(shell_id) = params.get("shell_id").and_then(Value::as_str) else {
            return;
        };
        let Some(data) = params
            .get("b64")
            .and_then(Value::as_str)
            .and_then(crate::fleet::proto::b64_decode)
        else {
            return;
        };
        let overflow_entry = {
            let mut shells = self.shells.lock().expect("shells lock poisoned");
            let Some(entry) = shells.get_mut(shell_id) else {
                return;
            };
            if entry.worker_id != worker_id || entry.worker_conn_id != conn_id {
                return;
            }
            entry
                .viewers
                .retain(|(_, vtx)| vtx.try_send(ShellEvent::Output(data.clone())).is_ok());
            match entry.tx.as_ref() {
                None => return,
                Some(tx) => match tx.try_send(ShellEvent::Output(data)) {
                    Ok(()) => return,
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        let removed = shells.remove(shell_id);
                        (removed, false)
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        let removed = shells.remove(shell_id);
                        (removed, true)
                    }
                },
            }
        };
        if let (Some(entry), overflow) = overflow_entry {
            let reason = if overflow {
                "server buffer overflow"
            } else {
                "client closed"
            };
            let ev = ShellEvent::Exit {
                code: None,
                reason: reason.to_string(),
            };
            if overflow && let Some(tx) = entry.tx {
                let _ = tx.try_send(ev.clone());
            }
            for (_, vtx) in entry.viewers {
                let _ = vtx.try_send(ev.clone());
            }
        }
        let state = Arc::clone(self);
        let sid = shell_id.to_string();
        let wid = worker_id.to_string();
        tokio::spawn(async move {
            state.close_shell_on_conn(&sid, &wid, conn_id).await;
        });
    }

    /// Routes a worker `shell/exit` notification and removes the shell entry.
    fn route_shell_exit(&self, worker_id: &str, conn_id: u64, params: &Value) {
        let Some(shell_id) = params.get("shell_id").and_then(Value::as_str) else {
            return;
        };
        let entry = {
            let mut shells = self.shells.lock().expect("shells lock poisoned");
            let Some(existing) = shells.get(shell_id) else {
                return;
            };
            if existing.worker_id != worker_id || existing.worker_conn_id != conn_id {
                return;
            }
            shells.remove(shell_id)
        };
        let Some(entry) = entry else {
            return;
        };
        let code = params
            .get("code")
            .and_then(Value::as_i64)
            .and_then(|c| i32::try_from(c).ok());
        let reason = params
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("exited")
            .to_string();
        let ev = ShellEvent::Exit { code, reason };
        if let Some(tx) = entry.tx {
            let _ = tx.try_send(ev.clone());
        }
        for (_, vtx) in entry.viewers {
            let _ = vtx.try_send(ev.clone());
        }
    }

    fn spawn_detached_ttl(self: &Arc<Self>, shell_id: String, conn_id: u64, generation: u64) {
        let state = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(SHELL_DETACHED_TTL).await;
            let should_close = {
                let shells = state.shells.lock().expect("shells lock poisoned");
                shells.get(&shell_id).is_some_and(|e| {
                    e.tx.is_none() && e.generation == generation && e.worker_conn_id == conn_id
                })
            };
            if should_close {
                state.close_shell(&shell_id).await;
            }
        });
    }

    /// Detaches an open shell instead of killing it if the worker supports `shell_reattach`.
    ///
    /// Returns `false` if reattach is unsupported or the shell is unknown (caller should close).
    pub fn detach_shell(self: &Arc<Self>, shell_id: &str) -> bool {
        let Some((worker, conn_id)) = self.shell_worker(shell_id) else {
            return false;
        };
        if !worker.caps().shell_reattach {
            return false;
        }
        let generation = {
            let mut shells = self.shells.lock().expect("shells lock poisoned");
            let Some(entry) = shells.get_mut(shell_id) else {
                return false;
            };
            if entry.worker_id != worker.info.id || entry.worker_conn_id != conn_id {
                return false;
            }
            entry.tx = None;
            entry.detached_since_ms = Some(now_ms());
            entry.generation = entry.generation.wrapping_add(1);
            entry.generation
        };
        if worker
            .rpc
            .notify_sync("shell/detach", json!({ "shell_id": shell_id }))
            .is_err()
        {
            return false;
        }
        self.spawn_detached_ttl(shell_id.to_string(), conn_id, generation);
        true
    }

    /// Reattaches the owning admin to a detached shell on `worker` and requests replay from the ring.
    pub async fn attach_shell(
        self: &Arc<Self>,
        worker: &Arc<WorkerHandle>,
        shell_id: &str,
        token_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<ShellHandle, (i64, String)> {
        let (tx, events) = mpsc::channel(SHELL_EVENT_BOUND);
        let (prev_detached_since, attach_gen, sandbox, pid) = {
            let mut shells = self.shells.lock().expect("shells lock poisoned");
            let Some(entry) = shells.get_mut(shell_id) else {
                return Err((ERR_INVALID_PARAMS, "unknown shell".to_string()));
            };
            if entry.worker_id != worker.info.id || entry.worker_conn_id != worker.conn_id {
                return Err((ERR_INVALID_PARAMS, "unknown shell".to_string()));
            }
            if entry.tx.is_some() {
                return Err((ERR_WORKER_BUSY, "shell is attached elsewhere".to_string()));
            }
            if entry.owner_token_id != token_id {
                return Err((ERR_DENIED, "shell belongs to another admin".to_string()));
            }
            let prev = entry.detached_since_ms;
            entry.tx = Some(tx);
            entry.detached_since_ms = None;
            entry.generation = entry.generation.wrapping_add(1);
            (prev, entry.generation, entry.sandbox.clone(), entry.pid)
        };

        let res = tokio::time::timeout(
            SHELL_OPEN_TIMEOUT,
            worker.rpc.request(
                "shell/attach",
                json!({
                    "shell_id": shell_id,
                    "cols": cols,
                    "rows": rows,
                }),
            ),
        )
        .await;

        match res {
            Ok(Ok(_val)) => Ok(ShellHandle {
                shell_id: shell_id.to_string(),
                worker_id: worker.info.id.clone(),
                sandbox,
                pid,
                events,
            }),
            Ok(Err(err)) => {
                let reverted_gen = {
                    let mut shells = self.shells.lock().expect("shells lock poisoned");
                    if let Some(entry) = shells.get_mut(shell_id)
                        && entry.worker_id == worker.info.id
                        && entry.worker_conn_id == worker.conn_id
                        && entry.generation == attach_gen
                    {
                        entry.tx = None;
                        entry.detached_since_ms = prev_detached_since.or_else(|| Some(now_ms()));
                        entry.generation = entry.generation.wrapping_add(1);
                        Some(entry.generation)
                    } else {
                        None
                    }
                };
                if let Some(generation) = reverted_gen {
                    self.spawn_detached_ttl(shell_id.to_string(), worker.conn_id, generation);
                }
                Err(parse_rpc_error(&err))
            }
            Err(_) => {
                let reverted_gen = {
                    let mut shells = self.shells.lock().expect("shells lock poisoned");
                    if let Some(entry) = shells.get_mut(shell_id)
                        && entry.worker_id == worker.info.id
                        && entry.worker_conn_id == worker.conn_id
                        && entry.generation == attach_gen
                    {
                        entry.tx = None;
                        entry.detached_since_ms = prev_detached_since.or_else(|| Some(now_ms()));
                        entry.generation = entry.generation.wrapping_add(1);
                        Some(entry.generation)
                    } else {
                        None
                    }
                };
                if let Some(generation) = reverted_gen {
                    self.spawn_detached_ttl(shell_id.to_string(), worker.conn_id, generation);
                }
                Err((ERR_TIMEOUT, "shell/attach timed out".to_string()))
            }
        }
    }

    /// Registers a read-only shadow viewer on an existing shell on `worker_id`.
    pub fn shadow_shell(
        &self,
        worker_id: &str,
        shell_id: &str,
    ) -> Result<(u64, mpsc::Receiver<ShellEvent>), (i64, String)> {
        let mut shells = self.shells.lock().expect("shells lock poisoned");
        let Some(entry) = shells.get_mut(shell_id) else {
            return Err((ERR_INVALID_PARAMS, "unknown shell".to_string()));
        };
        if entry.worker_id != worker_id {
            return Err((ERR_INVALID_PARAMS, "unknown shell".to_string()));
        }
        if entry.viewers.len() >= MAX_SHELL_VIEWERS {
            return Err((
                ERR_WORKER_BUSY,
                format!("max shadow viewers ({MAX_SHELL_VIEWERS}) reached"),
            ));
        }
        let viewer_id = self.task_seq.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(SHELL_VIEWER_BOUND);
        entry.viewers.push((viewer_id, tx));
        Ok((viewer_id, rx))
    }

    /// Unregisters a shadow viewer from `shell_id`.
    pub fn remove_shell_viewer(&self, shell_id: &str, viewer_id: u64) {
        let mut shells = self.shells.lock().expect("shells lock poisoned");
        if let Some(entry) = shells.get_mut(shell_id) {
            entry.viewers.retain(|(id, _)| *id != viewer_id);
        }
    }

    /// Lists active (attached and detached) shells currently tracked for `worker_id`.
    pub fn list_shells(&self, worker_id: &str) -> Vec<ShellView> {
        let shells = self.shells.lock().expect("shells lock poisoned");
        let mut out: Vec<ShellView> = shells
            .iter()
            .filter(|(_, e)| e.worker_id == worker_id)
            .map(|(id, e)| ShellView {
                shell_id: id.clone(),
                worker_id: e.worker_id.clone(),
                owner_name: e.owner_name.clone(),
                attached: e.tx.is_some(),
                detached_since_ms: e.detached_since_ms,
                started_ms: e.started_ms,
                sandbox: e.sandbox.clone(),
                viewers: e.viewers.len(),
            })
            .collect();
        out.sort_by(|a, b| {
            a.started_ms
                .cmp(&b.started_ms)
                .then_with(|| a.shell_id.cmp(&b.shell_id))
        });
        out
    }
}

async fn handle_ctl_prompt(
    params: &Value,
    state: Arc<FleetState>,
    ctl_rpc: RpcClient,
    ctl_conn_id: u64,
    scope: Option<&TokenScope>,
    start_audit: PromptStartAudit,
) -> std::result::Result<Value, (i64, String)> {
    let actor = start_audit.actor.clone();
    let req = PromptRequest::from_params(params)?;
    let mut handle = state
        .start_prompt(&req, TaskOwner::Ctl(ctl_conn_id), scope, Some(start_audit))
        .await?;
    let task_id = handle.task_id.clone();
    let mut rec = TaskRecord::start(
        &task_id,
        TaskKind::Prompt,
        TaskActor::from_audit("ctl", &actor),
        &req.selector,
        &req.prompt,
        prompt_params_json(
            req.backend.as_deref(),
            req.model.as_deref(),
            req.reasoning.as_deref(),
            req.timeout_secs,
            req.show_thoughts,
            req.resume_session.as_deref(),
        ),
    );
    rec.workers = vec![handle.worker_id.clone()];
    state.history.insert(rec);

    let mut events_rx = handle.take_events();
    let fwd_task_id = task_id.clone();
    let fwd_worker_id = handle.worker_id.clone();
    let fwd_history = Arc::clone(&state.history);
    let agent_tail = Arc::new(std::sync::Mutex::new(String::new()));
    let fwd_tail = Arc::clone(&agent_tail);
    let mut fwd_handle = tokio::spawn(async move {
        let mut seq: u64 = 1;
        while let Some(ev) = events_rx.recv().await {
            if let Some(text) = extract_agent_text(&ev) {
                fwd_history.append_output(&fwd_task_id, text.as_bytes());
                let mut g = fwd_tail.lock().expect("agent tail lock poisoned");
                push_tail_chars(&mut g, text, TASK_SUMMARY_MAX_CHARS);
            }
            let _ = ctl_rpc
                .notify(
                    "fleet/event",
                    json!({
                        "task_id": fwd_task_id,
                        "worker": fwd_worker_id,
                        "seq": seq,
                        "event": ev,
                    }),
                )
                .await;
            seq += 1;
        }
    });
    let res = handle.wait().await;
    let grace = if res.is_ok() {
        Duration::from_secs(2)
    } else {
        Duration::from_millis(200)
    };
    if tokio::time::timeout(grace, &mut fwd_handle).await.is_err() {
        fwd_handle.abort();
    }
    let summary = agent_tail.lock().expect("agent tail lock poisoned").clone();
    let (status, stop_reason, error) = match &res {
        Ok(val) => {
            let sr = val
                .get("stop_reason")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let err = val
                .get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            (prompt_task_status(sr.as_deref(), err.as_deref()), sr, err)
        }
        Err((code, msg)) => {
            if *code == ERR_TIMEOUT {
                ("timeout", Some("timeout".to_string()), Some(msg.clone()))
            } else {
                ("error", Some("error".to_string()), Some(msg.clone()))
            }
        }
    };
    state.history.finish(&task_id, status, |rec| {
        rec.stop_reason = stop_reason;
        rec.error = error;
        rec.summary = summary;
    });
    res
}

fn handle_ctl_cancel(
    params: &Value,
    state: &FleetState,
    scope: Option<&TokenScope>,
    caller_token_id: Option<&str>,
) -> std::result::Result<Value, (i64, String)> {
    let parsed: CancelTaskParams = serde_json::from_value(params.clone())
        .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid cancel params: {e}")))?;
    // G12: a ctl token may only cancel tasks it (its token) started.
    let cancelled = state.cancel_task(
        &parsed.task_id,
        CancelAuthority::Ctl,
        scope,
        None,
        caller_token_id,
    )?;
    Ok(json!({ "cancelled": cancelled }))
}

#[derive(serde::Deserialize)]
struct CtlApproveParams {
    approval_id: String,
    allow: bool,
}

fn handle_ctl_approve(
    params: &Value,
    state: &FleetState,
    ctl_conn_id: u64,
    actor: AuditActor,
) -> std::result::Result<Value, (i64, String)> {
    let parsed: CtlApproveParams = serde_json::from_value(params.clone())
        .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid approve params: {e}")))?;
    if parsed.approval_id.trim().is_empty() {
        return Err((ERR_INVALID_PARAMS, "missing `approval_id`".to_string()));
    }
    let resolved = state.resolve_approval(
        &parsed.approval_id,
        parsed.allow,
        ApprovalAuthority::Ctl(ctl_conn_id),
        actor,
    )?;
    Ok(json!({ "resolved": resolved }))
}

async fn wait_for_kill_signal(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

fn is_denied_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("permission denied") || lower.contains("refused")
}

async fn write_welcome<W: AsyncWrite + Unpin>(writer: &mut W, welcome: Welcome) -> Result<()> {
    write_json_line(writer, &welcome).await
}

async fn write_json_line<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<()> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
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
mod tests {
    use super::*;
    use crate::fleet::proto::WorkerCaps;
    use tokio::io::{AsyncBufReadExt, BufReader, duplex};

    #[test]
    fn revoking_a_token_cancels_its_running_tasks_g12() {
        let state = FleetState::new(FleetServerConfig::default(), None);
        let insert_task = |id: &str, worker: &str, token_id: &str| {
            let (events_tx, _events_rx) = mpsc::channel(4);
            let (done_tx, _done_rx) = oneshot::channel();
            let (kill_tx, kill_rx) = watch::channel(false);
            state.tasks.lock().unwrap().insert(
                id.to_string(),
                TaskEntry {
                    worker_id: worker.to_string(),
                    worker_conn_id: 1,
                    token_id: token_id.to_string(),
                    token_name: token_id.to_string(),
                    ticket: "t".to_string(),
                    owner: TaskOwner::Ctl(1),
                    first_slot: None,
                    acp_count: 0,
                    acp_kills: vec![kill_tx],
                    events: events_tx,
                    done: Some(done_tx),
                    dropped: Arc::new(AtomicU64::new(0)),
                },
            );
            kill_rx
        };

        let mine = insert_task("t-mine", "w1", "tok-a");
        let other = insert_task("t-other", "w1", "tok-b");

        let cancelled = state.cancel_tasks_of_token("tok-a");
        assert_eq!(cancelled, 1);
        assert!(*mine.borrow(), "own task must be killed");
        assert!(!*other.borrow(), "other token's task must be untouched");

        // Unknown token cancels nothing.
        assert_eq!(state.cancel_tasks_of_token("tok-none"), 0);
    }

    #[test]
    fn enroll_attempts_are_rate_limited_per_ip_g10() {
        let state = FleetState::new(FleetServerConfig::default(), None);
        let ip: IpAddr = "192.0.2.7".parse().unwrap();
        let other: IpAddr = "192.0.2.8".parse().unwrap();

        for _ in 0..FleetState::MAX_ENROLL_ATTEMPTS_PER_MIN {
            assert!(state.check_enroll_rate(ip));
        }
        assert!(!state.check_enroll_rate(ip), "budget must be exhausted");
        // Another IP is unaffected.
        assert!(state.check_enroll_rate(other));
    }

    #[test]
    fn truncate_utf8_bounded_limits_bytes_and_keeps_chars_g11() {
        assert_eq!(truncate_utf8_bounded("hello", 100), "hello");
        assert_eq!(truncate_utf8_bounded("hello", 4), "hell…");
        // Multi-byte characters are never split.
        let s = "ääää";
        let out = truncate_utf8_bounded(s, 3);
        assert!(out.chars().count() <= 2);
        assert!(out.ends_with('…'));
        assert_eq!(truncate_utf8_bounded("", 10), "");
    }

    #[test]
    fn scope_files_actions_are_separate_and_empty_is_allow_all() {
        let scope = |actions: &[&str]| TokenScope {
            actions: actions.iter().map(ToString::to_string).collect(),
            ..TokenScope::default()
        };
        let p = json!({});
        let read = ["fleet/files_list", "fleet/files_stat", "fleet/files_read"];
        let files = scope(&["files"]);
        for m in read {
            assert!(scope_check_action(Some(&files), m, &p).is_none(), "{m}");
        }
        let denied = scope_check_action(Some(&files), "fleet/files_write", &p).unwrap();
        assert_eq!(denied.0, ERR_DENIED);
        assert!(denied.1.contains("files.write"));

        let write = scope(&["files.write"]);
        assert!(scope_check_action(Some(&write), "fleet/files_write", &p).is_none());
        for m in read {
            assert!(scope_check_action(Some(&write), m, &p).is_some(), "{m}");
        }
        // Existing scoped tokens (no file actions) gain nothing.
        let legacy = scope(&["list", "exec", "tool", "prompt", "cancel"]);
        assert!(scope_check_action(Some(&legacy), "fleet/files_read", &p).is_some());
        assert!(scope_check_action(Some(&legacy), "fleet/files_write", &p).is_some());
        // Unrestricted (empty actions / no scope) stays allow-all.
        assert!(scope_check_action(Some(&scope(&[])), "fleet/files_write", &p).is_none());
        assert!(scope_check_action(None, "fleet/files_write", &p).is_none());
    }

    #[test]
    fn scope_tool_action_is_read_only_and_mutating_tools_have_own_actions_g6() {
        let scope = |actions: &[&str]| TokenScope {
            actions: actions.iter().map(ToString::to_string).collect(),
            ..TokenScope::default()
        };
        let tool_req = |name: &str| json!({ "name": name });

        // A `tool`-scoped token may call only the read-only tools...
        let tool_only = scope(&["tool"]);
        for name in ["ls", "read", "search"] {
            assert!(
                scope_check_action(Some(&tool_only), "fleet/tool", &tool_req(name)).is_none(),
                "tool scope must allow read-only tool `{name}`"
            );
        }
        // ...and must NOT reach the mutating tools that previously rode on `tool`.
        for name in ["edit", "subagent", "shell"] {
            let denied = scope_check_action(Some(&tool_only), "fleet/tool", &tool_req(name))
                .unwrap_or_else(|| panic!("tool scope must deny `{name}`"));
            assert_eq!(denied.0, ERR_DENIED, "{name}");
        }

        // The dedicated actions unlock exactly their tool.
        let edit_only = scope(&["edit"]);
        assert!(scope_check_action(Some(&edit_only), "fleet/tool", &tool_req("edit")).is_none());
        assert!(scope_check_action(Some(&edit_only), "fleet/tool", &tool_req("shell")).is_some());
        assert!(scope_check_action(Some(&edit_only), "fleet/tool", &tool_req("ls")).is_some());

        let sub_only = scope(&["subagent"]);
        assert!(scope_check_action(Some(&sub_only), "fleet/tool", &tool_req("subagent")).is_none());
        assert!(scope_check_action(Some(&sub_only), "fleet/tool", &tool_req("edit")).is_some());

        // Empty actions (legacy allow-all tokens) keep working for every tool.
        for name in ["ls", "read", "search", "edit", "subagent", "shell"] {
            assert!(
                scope_check_action(Some(&scope(&[])), "fleet/tool", &tool_req(name)).is_none(),
                "allow-all scope must keep permitting `{name}`"
            );
            assert!(scope_check_action(None, "fleet/tool", &tool_req(name)).is_none());
        }
    }

    #[test]
    fn scope_files_actions_validate_in_tokens() {
        let ok = TokenScope {
            actions: vec!["Files".into(), "files.write".into()],
            ..TokenScope::default()
        }
        .normalized()
        .unwrap()
        .unwrap();
        assert_eq!(ok.actions, vec!["files", "files.write"]);
    }

    #[test]
    fn b64_decoded_len_matches_decoder() {
        for n in 0..40usize {
            let data = vec![7u8; n];
            assert_eq!(b64_decoded_len(&b64_encode(&data)), n as u64);
        }
    }

    fn test_worker_hello(id: &str, nonce: &str, token: Option<&str>) -> WorkerHello {
        WorkerHello {
            msg_type: "worker_hello".to_string(),
            proto: FLEET_PROTO_VERSION,
            token: token.map(ToString::to_string),
            id: id.to_string(),
            nonce: nonce.to_string(),
            version: "0.1.0".to_string(),
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            hostname: "node-a".to_string(),
            cwd: "/work".to_string(),
            tags: vec!["gpu".to_string()],
            permission: "auto-read".to_string(),
            allow_outside_workspace: false,
            caps: WorkerCaps {
                tools: vec!["ls".into(), "read".into(), "shell".into()],
                prompt: true,
                max_tasks: 2,
                max_inflight: 4,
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
            },
            auth_mode: None,
            pubkey: None,
            new_pubkey: None,
            worker_name: None,
        }
    }

    #[test]
    fn token_role_separation_and_loopback_rules() {
        let loopback: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        let remote: SocketAddr = "10.1.2.3:4000".parse().unwrap();

        // Worker-only token configured, no ctl_token, no fallback_token:
        // - worker auth requires worker_token
        // - ctl auth NEVER accepts worker_token; only loopback allowed when no ctl/fallback
        let worker_only = FleetState::new(
            FleetServerConfig {
                worker_token: Some("wk-secret".into()),
                ctl_token: None,
                ..Default::default()
            },
            None,
        );
        assert!(worker_only.verify_worker_token(Some("wk-secret")));
        assert!(!worker_only.verify_worker_token(Some("wrong")));
        assert!(!worker_only.verify_worker_token(None));
        // G5: roles are disjoint — the worker token never doubles as a legacy client token.
        assert!(!worker_only.verify_legacy_token(Some("wk-secret")));
        assert!(!worker_only.verify_legacy_token(None));
        assert!(!worker_only.verify_ctl_token(Some("wk-secret"), remote));
        assert!(!worker_only.verify_ctl_token(None, remote));
        assert!(worker_only.verify_ctl_token(None, loopback));

        // Separate worker_token and ctl_token:
        let split_tokens = FleetState::new(
            FleetServerConfig {
                worker_token: Some("wk-secret".into()),
                ctl_token: Some("ctl-secret".into()),
                ..Default::default()
            },
            Some("fallback-secret".into()),
        );
        assert!(split_tokens.verify_worker_token(Some("wk-secret")));
        assert!(!split_tokens.verify_worker_token(Some("ctl-secret")));
        assert!(!split_tokens.verify_ctl_token(Some("wk-secret"), loopback));
        assert!(!split_tokens.verify_ctl_token(Some("wk-secret"), remote));
        assert!(!split_tokens.verify_ctl_token(Some("fallback-secret"), loopback));
        assert!(split_tokens.verify_ctl_token(Some("ctl-secret"), remote));

        // Fallback token only:
        let fb_only = FleetState::new(FleetServerConfig::default(), Some("shared".into()));
        assert!(fb_only.verify_worker_token(Some("shared")));
        assert!(fb_only.verify_ctl_token(Some("shared"), remote));
        assert!(!fb_only.verify_ctl_token(None, loopback));
        assert!(fb_only.verify_legacy_token(Some("shared")));
        assert!(!fb_only.verify_legacy_token(None));
    }

    /// Regression: a worker writes `fleet/exec_out` notifications immediately followed by the
    /// exec_stream response. The response used to win the race against the notification task,
    /// the exec entry was removed, and the already-received output was silently dropped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn exec_stream_delivers_all_output_before_finalizing() {
        for with_chunks in [true, false] {
            let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
            let peer: SocketAddr = "127.0.0.1:50009".parse().unwrap();
            let (srv, cli) = duplex(1 << 20);
            let (r, w) = tokio::io::split(srv);
            let (cli_r, mut cli_w) = tokio::io::split(cli);
            let mut hello = test_worker_hello("wx", "nonce-x", None);
            hello.caps.exec_stream = true;
            hello.caps.max_inflight = 16;
            let h = tokio::spawn(handle_worker(r, w, peer, Arc::clone(&state), hello));

            const CHUNKS: u64 = 5;
            tokio::spawn(async move {
                let mut lines = BufReader::new(cli_r).lines();
                let _welcome = lines.next_line().await.unwrap().unwrap();
                while let Ok(Some(line)) = lines.next_line().await {
                    let msg: Value = serde_json::from_str(&line).unwrap();
                    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                    let mut out = String::new();
                    if method == "ping" {
                        out = json!({"jsonrpc":"2.0","id":msg["id"],"result":{"ok":true}})
                            .to_string();
                        out.push('\n');
                    } else if method == "fleet/exec_stream" {
                        let exec_id = msg["params"]["exec_id"].as_str().unwrap().to_string();
                        for i in 0..CHUNKS {
                            out.push_str(
                                &json!({"jsonrpc":"2.0","method":"fleet/exec_out","params":{
                                    "exec_id": exec_id, "stream": "stdout",
                                    "b64": crate::fleet::proto::b64_encode(format!("c{i};").as_bytes()),
                                }})
                                .to_string(),
                            );
                            out.push('\n');
                        }
                        let mut result = json!({"exec_id": exec_id, "status": "ok", "exitCode": 0});
                        if with_chunks {
                            result["chunks"] = json!(CHUNKS);
                        }
                        out.push_str(
                            &json!({"jsonrpc":"2.0","id":msg["id"],"result":result}).to_string(),
                        );
                        out.push('\n');
                    }
                    if !out.is_empty() {
                        // One write: notifications and response arrive back-to-back.
                        cli_w.write_all(out.as_bytes()).await.unwrap();
                        cli_w.flush().await.unwrap();
                    }
                }
            });

            tokio::time::sleep(Duration::from_millis(50)).await;
            let worker = state.worker("wx").expect("worker registered");
            for _round in 0..10 {
                let mut tasks = Vec::new();
                for _ in 0..16 {
                    let handle = state.start_exec(
                        &worker,
                        ExecRequest {
                            command: "x".into(),
                            cwd: None,
                            timeout_ms: 5_000,
                            max_bytes: 1 << 20,
                        },
                    );
                    tasks.push(tokio::spawn(async move {
                        let mut handle = handle;
                        let mut got = Vec::new();
                        while let Some(ev) = handle.events.recv().await {
                            if let ExecEvent::Out { data, .. } = ev {
                                got.extend(data);
                            }
                        }
                        let res = handle.done.await.unwrap();
                        (res, String::from_utf8(got).unwrap())
                    }));
                }
                let expected: String = (0..CHUNKS).map(|i| format!("c{i};")).collect();
                for t in tasks {
                    let (res, out) = t.await.unwrap();
                    assert_eq!(res.status, "ok");
                    assert_eq!(out, expected, "with_chunks={with_chunks}");
                }
            }
            h.abort();
        }
    }

    #[tokio::test]
    async fn worker_same_nonce_replaces_old_and_stale_cleanup_preserves_new() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let peer: SocketAddr = "127.0.0.1:50001".parse().unwrap();

        let (srv_a, cli_a) = duplex(8192);
        let (ra, wa) = tokio::io::split(srv_a);
        let (cli_ra, _cli_wa) = tokio::io::split(cli_a);
        let mut lines_a = BufReader::new(cli_ra).lines();

        let h1 = tokio::spawn(handle_worker(
            ra,
            wa,
            peer,
            Arc::clone(&state),
            test_worker_hello("w1", "nonce-1", None),
        ));
        let w1_welcome: Welcome =
            serde_json::from_str(&lines_a.next_line().await.unwrap().unwrap()).unwrap();
        assert!(w1_welcome.ok);
        let conn1 = state.workers.lock().unwrap().get("w1").unwrap().conn_id;

        // Reconnect with same nonce -> replaces conn1 cleanly.
        let (srv_b, cli_b) = duplex(8192);
        let (rb, wb) = tokio::io::split(srv_b);
        let (cli_rb, cli_wb) = tokio::io::split(cli_b);
        let mut lines_b = BufReader::new(cli_rb).lines();

        let h2 = tokio::spawn(handle_worker(
            rb,
            wb,
            peer,
            Arc::clone(&state),
            test_worker_hello("w1", "nonce-1", None),
        ));
        let w2_welcome: Welcome =
            serde_json::from_str(&lines_b.next_line().await.unwrap().unwrap()).unwrap();
        assert!(w2_welcome.ok);

        // Old connection exits; its stale conn_id cleanup must NOT remove conn2.
        h1.await.unwrap().unwrap();
        let cur_conn = state.workers.lock().unwrap().get("w1").unwrap().conn_id;
        assert_ne!(cur_conn, conn1);

        drop(cli_wb);
        drop(lines_b);
        h2.await.unwrap().unwrap();
        assert!(!state.workers.lock().unwrap().contains_key("w1"));
    }

    #[tokio::test]
    async fn worker_different_nonce_live_old_returns_id_conflict() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let peer: SocketAddr = "127.0.0.1:50002".parse().unwrap();

        let (srv_a, cli_a) = duplex(8192);
        let (ra, wa) = tokio::io::split(srv_a);
        let (cli_ra, mut cli_wa) = tokio::io::split(cli_a);

        let h1 = tokio::spawn(handle_worker(
            ra,
            wa,
            peer,
            Arc::clone(&state),
            test_worker_hello("w1", "nonce-old", None),
        ));

        // Responder task on client side: consume welcome, then answer ping.
        let ping_responder = tokio::spawn(async move {
            let mut lines = BufReader::new(cli_ra).lines();
            let welcome: Welcome =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(welcome.ok);
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg.get("method").and_then(Value::as_str) == Some("ping") {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": { "ok": true }
                    });
                    let mut s = serde_json::to_string(&resp).unwrap();
                    s.push('\n');
                    let _ = cli_wa.write_all(s.as_bytes()).await;
                    let _ = cli_wa.flush().await;
                }
            }
        });

        // Wait until w1 is registered.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let (srv_b, cli_b) = duplex(8192);
        let (rb, wb) = tokio::io::split(srv_b);
        let (cli_rb, _cli_wb) = tokio::io::split(cli_b);
        let mut lines_b = BufReader::new(cli_rb).lines();

        let h2 = tokio::spawn(handle_worker(
            rb,
            wb,
            peer,
            Arc::clone(&state),
            test_worker_hello("w1", "nonce-new", None),
        ));
        let w2_welcome: Welcome =
            serde_json::from_str(&lines_b.next_line().await.unwrap().unwrap()).unwrap();
        assert!(!w2_welcome.ok);
        assert_eq!(w2_welcome.error.as_deref(), Some("id_conflict"));
        h2.await.unwrap().unwrap();

        // Old worker must still be registered.
        assert_eq!(
            state.workers.lock().unwrap().get("w1").unwrap().nonce,
            "nonce-old"
        );

        ping_responder.abort();
        drop(h1);
    }

    #[tokio::test]
    async fn worker_different_nonce_dead_old_replaces() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let peer: SocketAddr = "127.0.0.1:50003".parse().unwrap();

        let (srv_a, cli_a) = duplex(8192);
        let (ra, wa) = tokio::io::split(srv_a);
        let (cli_ra, cli_wa) = tokio::io::split(cli_a);
        let mut lines_a = BufReader::new(cli_ra).lines();

        let h1 = tokio::spawn(handle_worker(
            ra,
            wa,
            peer,
            Arc::clone(&state),
            test_worker_hello("w1", "nonce-dead", None),
        ));
        let w1_welcome: Welcome =
            serde_json::from_str(&lines_a.next_line().await.unwrap().unwrap()).unwrap();
        assert!(w1_welcome.ok);
        let old_conn_id = state.workers.lock().unwrap().get("w1").unwrap().conn_id;

        // Close client writer so old worker's ping fails immediately.
        drop(cli_wa);
        drop(lines_a);
        h1.await.unwrap().unwrap();

        // Also test live-but-unresponsive old worker: insert dummy dead RPC or keep open without replying?
        // Above already tests EOF; let's test an open socket that immediately hits EOF on ping.
        let (srv_b, cli_b) = duplex(8192);
        let (rb, wb) = tokio::io::split(srv_b);
        let (cli_rb, cli_wb) = tokio::io::split(cli_b);
        let mut lines_b = BufReader::new(cli_rb).lines();

        let h2 = tokio::spawn(handle_worker(
            rb,
            wb,
            peer,
            Arc::clone(&state),
            test_worker_hello("w1", "nonce-fresh", None),
        ));
        let w2_welcome: Welcome =
            serde_json::from_str(&lines_b.next_line().await.unwrap().unwrap()).unwrap();
        assert!(w2_welcome.ok);
        let cur = state.workers.lock().unwrap().get("w1").unwrap().clone();
        assert_eq!(cur.nonce, "nonce-fresh");
        assert_ne!(cur.conn_id, old_conn_id);

        drop(cli_wb);
        drop(lines_b);
        h2.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn worker_sent_request_receives_method_not_found() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let peer: SocketAddr = "127.0.0.1:50004".parse().unwrap();

        let (srv, cli) = duplex(8192);
        let (r, w) = tokio::io::split(srv);
        let (cli_r, mut cli_w) = tokio::io::split(cli);
        let mut lines = BufReader::new(cli_r).lines();

        let h = tokio::spawn(handle_worker(
            r,
            w,
            peer,
            Arc::clone(&state),
            test_worker_hello("w1", "n1", None),
        ));
        let welcome: Welcome =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome.ok);

        let rogue_req = json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "fleet/list",
            "params": {}
        });
        let mut line = serde_json::to_string(&rogue_req).unwrap();
        line.push('\n');
        cli_w.write_all(line.as_bytes()).await.unwrap();
        cli_w.flush().await.unwrap();

        let resp_line = lines.next_line().await.unwrap().unwrap();
        let resp: Value = serde_json::from_str(&resp_line).unwrap();
        assert_eq!(resp["id"], 99);
        assert_eq!(resp["error"]["code"], ERR_METHOD_NOT_FOUND);

        drop(cli_w);
        drop(lines);
        h.await.unwrap().unwrap();
    }

    #[test]
    fn ticket_validation_limits_and_permit_release() {
        let state = FleetState::new(
            FleetServerConfig {
                max_acp: 2,
                max_acp_per_task: 2,
                ..Default::default()
            },
            None,
        );
        let first_permit = state.try_acquire_acp_slot().unwrap();
        let (events_tx, _events_rx) = mpsc::channel(8);
        let (done_tx, _done_rx) = oneshot::channel();
        state.tasks.lock().unwrap().insert(
            "t-1".to_string(),
            TaskEntry {
                worker_id: "w-alpha".to_string(),
                worker_conn_id: 1,
                token_id: "open:worker".to_string(),
                token_name: "Open (worker)".to_string(),
                ticket: "secret-ticket".to_string(),
                owner: TaskOwner::Ctl(2),
                first_slot: Some(first_permit),
                acp_count: 0,
                acp_kills: Vec::new(),
                events: events_tx,
                done: Some(done_tx),
                dropped: Arc::new(AtomicU64::new(0)),
            },
        );

        assert_eq!(
            state
                .claim_fleet_ticket("t-missing", "secret-ticket")
                .unwrap_err(),
            "invalid ticket"
        );
        assert_eq!(
            state.claim_fleet_ticket("t-1", "wrong-ticket").unwrap_err(),
            "invalid ticket"
        );

        let (scope1, p1, _k1, tid1, _tname1) =
            state.claim_fleet_ticket("t-1", "secret-ticket").unwrap();
        assert_eq!(scope1, "w-alpha");
        assert_eq!(tid1, "open:worker");
        assert_eq!(state.acp_counts(), (1, 2));

        let (scope2, p2, _k2, _tid2, _tname2) =
            state.claim_fleet_ticket("t-1", "secret-ticket").unwrap();
        assert_eq!(scope2, "w-alpha");
        assert_eq!(state.acp_counts(), (2, 2));

        // Third claim exceeds max_acp_per_task even if slots were available.
        assert_eq!(
            state
                .claim_fleet_ticket("t-1", "secret-ticket")
                .unwrap_err(),
            "busy"
        );

        drop(p2);
        assert_eq!(state.acp_counts(), (1, 2));
        drop(p1);
        assert_eq!(state.acp_counts(), (0, 2));
    }

    #[test]
    fn cancel_task_ownership_and_expected_worker_matrix() {
        let state = FleetState::new(FleetServerConfig::default(), None);
        let insert_task = |id: &str, worker: &str, owner: TaskOwner| {
            let (events_tx, _events_rx) = mpsc::channel(4);
            let (done_tx, _done_rx) = oneshot::channel();
            let (kill_tx, kill_rx) = watch::channel(false);
            state.tasks.lock().unwrap().insert(
                id.to_string(),
                TaskEntry {
                    worker_id: worker.to_string(),
                    worker_conn_id: 1,
                    token_id: "tok".to_string(),
                    token_name: "tok".to_string(),
                    ticket: "t".to_string(),
                    owner,
                    first_slot: None,
                    acp_count: 0,
                    acp_kills: vec![kill_tx],
                    events: events_tx,
                    done: Some(done_tx),
                    dropped: Arc::new(AtomicU64::new(0)),
                },
            );
            kill_rx
        };

        let ctl_kill = insert_task("t-ctl", "w1", TaskOwner::Ctl(10));
        let adm_kill = insert_task("t-adm", "w2", TaskOwner::Admin(20));

        // G12: a ctl caller with a *different* token cannot cancel the task.
        let err = state
            .cancel_task(
                "t-ctl",
                CancelAuthority::Ctl,
                None,
                None,
                Some("other-token"),
            )
            .unwrap_err();
        assert_eq!(err.0, ERR_DENIED);
        assert!(err.1.contains("another controller token"));
        assert!(!*ctl_kill.borrow());

        // G12 (neon review): a tokenless (unauthenticated) ctl caller is denied too —
        // the ownership check fails closed when the task was started by a specific token.
        let err = state
            .cancel_task("t-ctl", CancelAuthority::Ctl, None, None, None)
            .unwrap_err();
        assert_eq!(err.0, ERR_DENIED);
        assert!(err.1.contains("another controller token"));
        assert!(!*ctl_kill.borrow());

        // Ctl authority cannot cancel an Admin task -> ERR_DENIED.
        let err = state
            .cancel_task("t-adm", CancelAuthority::Ctl, None, None, None)
            .unwrap_err();
        assert_eq!(err.0, ERR_DENIED);
        assert!(!*adm_kill.borrow());

        // AdminOperator cannot cancel a Ctl task -> ERR_DENIED.
        let err = state
            .cancel_task(
                "t-ctl",
                CancelAuthority::AdminOperator,
                None,
                Some("w1"),
                None,
            )
            .unwrap_err();
        assert_eq!(err.0, ERR_DENIED);
        assert!(!*ctl_kill.borrow());

        // expected_worker mismatch returns Ok(false) without cancelling.
        assert!(
            !state
                .cancel_task(
                    "t-adm",
                    CancelAuthority::AdminOperator,
                    None,
                    Some("w1"),
                    None
                )
                .unwrap()
        );
        assert!(!*adm_kill.borrow());

        // AdminOperator can cancel an Admin task when worker matches.
        assert!(
            state
                .cancel_task(
                    "t-adm",
                    CancelAuthority::AdminOperator,
                    None,
                    Some("w2"),
                    None
                )
                .unwrap()
        );
        assert!(*adm_kill.borrow());

        // AdminFull can cancel a Ctl task.
        assert!(
            state
                .cancel_task("t-ctl", CancelAuthority::AdminFull, None, Some("w1"), None)
                .unwrap()
        );
        assert!(*ctl_kill.borrow());

        // ...and so can the owning controller token (entry stays until the task finishes).
        assert!(
            state
                .cancel_task("t-ctl", CancelAuthority::Ctl, None, None, Some("tok"))
                .unwrap()
        );

        // Unknown task returns Ok(false).
        assert!(
            !state
                .cancel_task("t-missing", CancelAuthority::AdminFull, None, None, None)
                .unwrap()
        );
    }

    #[tokio::test]
    async fn fleet_exec_audit_record_lists_matched_worker_ids() {
        use crate::fleet::audit::AuditQuery;
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let peer: SocketAddr = "127.0.0.1:50010".parse().unwrap();

        // Worker side: answers harness/tool_call.
        let (srv_w, cli_w) = duplex(65536);
        let (wr, ww) = tokio::io::split(srv_w);
        let (cli_wr, mut cli_ww) = tokio::io::split(cli_w);
        let hw = tokio::spawn(handle_worker(
            wr,
            ww,
            peer,
            Arc::clone(&state),
            test_worker_hello("w-audit", "n-audit", None),
        ));
        let worker_side = tokio::spawn(async move {
            let mut lines = BufReader::new(cli_wr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let result = match msg.get("method").and_then(Value::as_str) {
                    Some("ping") => json!({ "ok": true }),
                    Some("harness/tool_call") => {
                        json!({ "output": "hi", "isError": false, "exitCode": 0 })
                    }
                    _ => continue,
                };
                let mut s = serde_json::to_string(
                    &json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}),
                )
                .unwrap();
                s.push('\n');
                let _ = cli_ww.write_all(s.as_bytes()).await;
                let _ = cli_ww.flush().await;
            }
        });
        for _ in 0..100 {
            if state.workers.lock().unwrap().contains_key("w-audit") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Ctl side.
        let (srv_c, cli_c) = duplex(65536);
        let (cr, cw) = tokio::io::split(srv_c);
        let (cli_cr, mut cli_cw) = tokio::io::split(cli_c);
        let hello = CtlHello {
            msg_type: "ctl_hello".into(),
            proto: FLEET_PROTO_VERSION,
            token: None,
            client: "test".into(),
        };
        let hc = tokio::spawn(handle_ctl(
            cr,
            cw,
            "127.0.0.1:50011".parse().unwrap(),
            Arc::clone(&state),
            hello,
        ));
        let mut lines = BufReader::new(cli_cr).lines();
        let welcome: Welcome =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome.ok);
        let req = json!({
            "jsonrpc": "2.0", "id": 7, "method": "fleet/exec",
            "params": { "selector": "tag:gpu", "command": "echo hi" }
        });
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        cli_cw.write_all(line.as_bytes()).await.unwrap();
        cli_cw.flush().await.unwrap();
        let resp = loop {
            let v: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            if v.get("id") == Some(&json!(7)) {
                break v;
            }
        };
        // Wire protocol still carries the summary counters.
        assert_eq!(resp["result"]["total"], 1);
        assert_eq!(resp["result"]["ok"], 1);

        let recs = state.audit.recent(&AuditQuery {
            action_prefix: Some("fleet.exec".into()),
            ..Default::default()
        });
        assert_eq!(recs.len(), 1, "{recs:?}");
        assert_eq!(recs[0].target.as_deref(), Some("tag:gpu"));
        assert_eq!(recs[0].detail["workers"], json!(["w-audit"]));
        assert!(recs[0].detail["result"].get("workers").is_none());

        drop(cli_cw);
        drop(lines);
        let _ = hc.await;
        worker_side.abort();
        hw.abort();
    }

    /// Spawns a worker task answering ping / tool_call; returns its join handles.
    async fn spawn_test_worker(
        state: &Arc<FleetState>,
        id: &str,
        tag: &str,
        port: u16,
    ) -> (
        tokio::task::JoinHandle<Result<()>>,
        tokio::task::JoinHandle<()>,
    ) {
        let peer: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let (srv_w, cli_w) = duplex(65536);
        let (wr, ww) = tokio::io::split(srv_w);
        let (cli_wr, mut cli_ww) = tokio::io::split(cli_w);
        let mut hello = test_worker_hello(id, &format!("n-{id}"), None);
        hello.tags = vec![tag.to_string()];
        let hw = tokio::spawn(handle_worker(wr, ww, peer, Arc::clone(state), hello));
        let side = tokio::spawn(async move {
            let mut lines = BufReader::new(cli_wr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let result = match msg.get("method").and_then(Value::as_str) {
                    Some("ping") => json!({ "ok": true }),
                    Some("harness/tool_call") => {
                        json!({ "output": "hi", "isError": false, "exitCode": 0 })
                    }
                    _ => continue,
                };
                let mut s = serde_json::to_string(
                    &json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}),
                )
                .unwrap();
                s.push('\n');
                let _ = cli_ww.write_all(s.as_bytes()).await;
                let _ = cli_ww.flush().await;
            }
        });
        for _ in 0..100 {
            if state.workers.lock().unwrap().contains_key(id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (hw, side)
    }

    struct TestCtl {
        lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        handle: tokio::task::JoinHandle<Result<()>>,
        next_id: u64,
    }

    impl TestCtl {
        async fn connect(state: &Arc<FleetState>, token: &str, port: u16) -> Self {
            let (srv_c, cli_c) = duplex(65536);
            let (cr, cw) = tokio::io::split(srv_c);
            let (cli_cr, cli_cw) = tokio::io::split(cli_c);
            let hello = CtlHello {
                msg_type: "ctl_hello".into(),
                proto: FLEET_PROTO_VERSION,
                token: Some(token.to_string()),
                client: "test".into(),
            };
            let handle = tokio::spawn(handle_ctl(
                cr,
                cw,
                format!("127.0.0.1:{port}").parse().unwrap(),
                Arc::clone(state),
                hello,
            ));
            let mut lines = BufReader::new(cli_cr).lines();
            let welcome: Welcome =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(welcome.ok, "{welcome:?}");
            Self {
                lines,
                writer: cli_cw,
                handle,
                next_id: 1,
            }
        }

        async fn call(&mut self, method: &str, params: Value) -> Value {
            let id = self.next_id;
            self.next_id += 1;
            let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            let mut line = serde_json::to_string(&req).unwrap();
            line.push('\n');
            self.writer.write_all(line.as_bytes()).await.unwrap();
            self.writer.flush().await.unwrap();
            loop {
                let v: Value =
                    serde_json::from_str(&self.lines.next_line().await.unwrap().unwrap()).unwrap();
                if v.get("id") == Some(&json!(id)) {
                    return v;
                }
            }
        }
    }

    #[tokio::test]
    async fn effective_tags_drive_selectors_and_token_scope() {
        use crate::fleet::tokens::{CreateTokenOpts, TokenScope};
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let (hw1, ws1) = spawn_test_worker(&state, "w-a", "web", 50201).await;
        let (hw2, ws2) = spawn_test_worker(&state, "w-b", "db", 50202).await;
        let core = state.admin_core();

        let sel = Selector::parse("tag:prod").unwrap();
        assert!(state.snapshot_workers(&sel).is_empty());

        // Add `prod` to w-a and hide w-b's `db` tag; live handles update immediately.
        let v = core
            .patch_worker("w-a", Some(&["prod".to_string()]), None, Some("n"))
            .unwrap()
            .unwrap();
        assert_eq!(v.tags, vec!["prod".to_string(), "web".to_string()]);
        core.patch_worker("w-b", None, Some(&["db".to_string()]), None)
            .unwrap();
        let ids = |s: &str| -> Vec<String> {
            let mut v: Vec<String> = state
                .snapshot_workers(&Selector::parse(s).unwrap())
                .iter()
                .map(|w| w.info.id.clone())
                .collect();
            v.sort();
            v
        };
        assert_eq!(ids("tag:prod"), vec!["w-a"]);
        assert_eq!(ids("tag:web"), vec!["w-a"]);
        assert!(ids("tag:db").is_empty());
        assert_eq!(ids("all").len(), 2);

        // A scoped ctl token sees workers through effective tags too.
        let scoped = state
            .tokens
            .create_with(
                "scoped",
                Role::Ctl,
                CreateTokenOpts {
                    scope: Some(TokenScope {
                        workers: vec!["tag:prod".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        let mut ctl = TestCtl::connect(&state, &scoped.secret, 50203).await;
        let r = ctl.call("fleet/list", json!({})).await;
        let ws = r["result"]["workers"].as_array().unwrap();
        assert_eq!(ws.len(), 1, "{r}");
        assert_eq!(ws[0]["id"], "w-a");
        assert_eq!(ws[0]["tags"], json!(["prod", "web"]));
        // Overrides persist across a reconnect of the same worker id.
        drop(ctl);
        for h in [&hw1, &hw2] {
            h.abort();
        }
        for h in [&ws1, &ws2] {
            h.abort();
        }
        assert_eq!(
            state.inventory.get("w-a").unwrap().effective_tags(),
            vec!["prod".to_string(), "web".to_string()]
        );
    }

    #[tokio::test]
    async fn worker_control_rpc_updates_draining_and_requires_caps() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let core = state.admin_core();
        // Worker without caps.control -> 409 without touching the wire.
        let (hw0, ws0) = spawn_test_worker(&state, "w-old", "x", 50301).await;
        let err = core
            .worker_control("w-old", ControlAction::Drain)
            .await
            .unwrap_err();
        assert_eq!(err.0, 409);
        assert_eq!(
            core.worker_control("nope", ControlAction::Drain)
                .await
                .unwrap_err()
                .0,
            404
        );
        hw0.abort();
        ws0.abort();

        // Worker advertising control and answering worker/control.
        let peer: SocketAddr = "127.0.0.1:50302".parse().unwrap();
        let (srv_w, cli_w) = duplex(65536);
        let (wr, ww) = tokio::io::split(srv_w);
        let (cli_wr, mut cli_ww) = tokio::io::split(cli_w);
        let mut hello = test_worker_hello("w-ctl", "n-ctl", None);
        hello.caps.control = true;
        let hw = tokio::spawn(handle_worker(wr, ww, peer, Arc::clone(&state), hello));
        let side = tokio::spawn(async move {
            let mut lines = BufReader::new(cli_wr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let result = match msg.get("method").and_then(Value::as_str) {
                    Some("ping") => json!({ "pong": 1, "draining": false }),
                    Some("worker/control") => {
                        let a = msg["params"]["action"].as_str().unwrap().to_string();
                        json!({ "ok": true, "action": a, "draining": a != "undrain" })
                    }
                    _ => continue,
                };
                let mut s = serde_json::to_string(
                    &json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}),
                )
                .unwrap();
                s.push('\n');
                let _ = cli_ww.write_all(s.as_bytes()).await;
                let _ = cli_ww.flush().await;
            }
        });
        for _ in 0..100 {
            if state.workers.lock().unwrap().contains_key("w-ctl") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let view = |c: &AdminCore| {
            c.list_workers()
                .into_iter()
                .find(|w| w.id == "w-ctl")
                .unwrap()
        };
        assert!(view(&core).control);
        assert!(!view(&core).draining);
        core.worker_control("w-ctl", ControlAction::Drain)
            .await
            .unwrap();
        assert!(view(&core).draining);
        core.worker_control("w-ctl", ControlAction::Undrain)
            .await
            .unwrap();
        assert!(!view(&core).draining);
        hw.abort();
        side.abort();
    }

    #[tokio::test]
    async fn scoped_ctl_token_is_limited_to_scope_workers_and_actions() {
        use crate::fleet::audit::{AuditOutcome, AuditQuery};
        use crate::fleet::tokens::{CreateTokenOpts, TokenScope};
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let (hw1, ws1) = spawn_test_worker(&state, "w-in", "web", 50101).await;
        let (hw2, ws2) = spawn_test_worker(&state, "w-out", "db", 50102).await;

        let scoped = state
            .tokens
            .create_with(
                "scoped",
                Role::Ctl,
                CreateTokenOpts {
                    ttl_secs: None,
                    scope: Some(TokenScope {
                        workers: vec!["tag:web".into()],
                        actions: vec!["list".into(), "exec".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        let mut ctl = TestCtl::connect(&state, &scoped.secret, 50103).await;

        // In-scope worker: allowed.
        let ok = ctl
            .call(
                "fleet/exec",
                json!({ "selector": "w-in", "command": "echo hi" }),
            )
            .await;
        assert_eq!(ok["result"]["ok"], 1, "{ok}");

        // Out-of-scope worker: denied.
        let denied = ctl
            .call(
                "fleet/exec",
                json!({ "selector": "w-out", "command": "echo hi" }),
            )
            .await;
        assert_eq!(denied["error"]["code"], ERR_DENIED, "{denied}");
        // A broad selector that also matches an out-of-scope worker is denied as a whole.
        let broad = ctl
            .call(
                "fleet/exec",
                json!({ "selector": "all", "command": "echo hi" }),
            )
            .await;
        assert_eq!(broad["error"]["code"], ERR_DENIED, "{broad}");

        // Action not in scope.
        let no_prompt = ctl
            .call(
                "fleet/prompt",
                json!({ "selector": "w-in", "prompt": "hello" }),
            )
            .await;
        assert_eq!(no_prompt["error"]["code"], ERR_DENIED, "{no_prompt}");

        // list only shows in-scope workers.
        let list = ctl.call("fleet/list", json!({ "selector": "all" })).await;
        let ids: Vec<&str> = list["result"]["workers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["w-in"]);

        let recs = state.audit.recent(&AuditQuery {
            action_prefix: Some("fleet.exec".into()),
            ..Default::default()
        });
        assert_eq!(
            recs.iter()
                .filter(|r| r.outcome == AuditOutcome::Denied)
                .count(),
            2,
            "{recs:?}"
        );
        assert_eq!(
            recs.iter()
                .filter(|r| r.outcome == AuditOutcome::Ok)
                .count(),
            1
        );
        let prompt_recs = state.audit.recent(&AuditQuery {
            action_prefix: Some("fleet.prompt".into()),
            ..Default::default()
        });
        assert_eq!(prompt_recs.len(), 1, "no prompt.start for denied action");
        assert_eq!(prompt_recs[0].outcome, AuditOutcome::Denied);

        ctl.handle.abort();
        for h in [hw1, hw2] {
            h.abort();
        }
        ws1.abort();
        ws2.abort();
    }

    #[tokio::test]
    async fn fleet_tool_shell_requires_exec_and_tool_allowlist_is_enforced() {
        use crate::fleet::audit::{AuditOutcome, AuditQuery};
        use crate::fleet::tokens::{CreateTokenOpts, TokenScope};
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let (hw, ws) = spawn_test_worker(&state, "w-1", "web", 50301).await;
        let mk = |name: &str, actions: &[&str], tools: &[&str]| {
            state
                .tokens
                .create_with(
                    name,
                    Role::Ctl,
                    CreateTokenOpts {
                        scope: Some(TokenScope {
                            actions: actions.iter().map(|s| s.to_string()).collect(),
                            tools: tools.iter().map(|s| s.to_string()).collect(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
                .unwrap()
        };
        let shell = json!({ "selector": "w-1", "name": "shell", "arguments": { "command": "id" } });
        let read = json!({ "selector": "w-1", "name": "read", "arguments": { "path": "a" } });
        let edit = json!({ "selector": "w-1", "name": "edit", "arguments": {} });

        // actions [list, tool] without exec: shell is denied, read is allowed.
        let no_exec = mk("no-exec", &["list", "tool"], &[]);
        let mut ctl = TestCtl::connect(&state, &no_exec.secret, 50302).await;
        let r = ctl.call("fleet/tool", shell.clone()).await;
        assert_eq!(r["error"]["code"], ERR_DENIED, "{r}");
        assert!(r["error"]["message"].as_str().unwrap().contains("exec"));
        let mixed_case = json!({ "selector": "w-1", "name": " Shell ", "arguments": {} });
        let r = ctl.call("fleet/tool", mixed_case).await;
        assert_eq!(r["error"]["code"], ERR_DENIED, "{r}");
        let r = ctl.call("fleet/tool", read.clone()).await;
        assert_eq!(r["result"]["ok"], 1, "{r}");
        ctl.handle.abort();

        // actions [tool, exec]: shell allowed.
        let with_exec = mk("with-exec", &["tool", "exec"], &[]);
        let mut ctl = TestCtl::connect(&state, &with_exec.secret, 50303).await;
        let r = ctl.call("fleet/tool", shell.clone()).await;
        assert_eq!(r["result"]["ok"], 1, "{r}");
        ctl.handle.abort();

        // tools allowlist [read, ls]: read ok; edit and shell denied even with exec.
        let allow = mk("allow", &["tool", "exec"], &["read", "ls"]);
        let mut ctl = TestCtl::connect(&state, &allow.secret, 50304).await;
        let r = ctl.call("fleet/tool", read.clone()).await;
        assert_eq!(r["result"]["ok"], 1, "{r}");
        for denied in [edit.clone(), shell.clone()] {
            let r = ctl.call("fleet/tool", denied).await;
            assert_eq!(r["error"]["code"], ERR_DENIED, "{r}");
            assert!(r["error"]["message"].as_str().unwrap().contains("tool"));
        }
        ctl.handle.abort();

        let recs = state.audit.recent(&AuditQuery {
            action_prefix: Some("fleet.tool".into()),
            outcome: Some(AuditOutcome::Denied),
            ..Default::default()
        });
        assert_eq!(recs.len(), 4, "{recs:?}");

        // Unknown tool names are rejected when the scope is created.
        let bad = TokenScope {
            tools: vec!["rm".into()],
            ..Default::default()
        };
        assert!(bad.normalized().is_err());
        hw.abort();
        ws.abort();
    }

    #[tokio::test]
    async fn denied_prompt_records_no_start_but_allowed_one_does() {
        use crate::fleet::audit::{AuditOutcome, AuditQuery};
        use crate::fleet::tokens::{CreateTokenOpts, TokenScope};
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let (hw1, ws1) = spawn_test_worker(&state, "w-in", "web", 50311).await;
        let (hw2, ws2) = spawn_test_worker(&state, "w-out", "db", 50312).await;
        let scoped = state
            .tokens
            .create_with(
                "prompter",
                Role::Ctl,
                CreateTokenOpts {
                    scope: Some(TokenScope {
                        workers: vec!["tag:web".into()],
                        actions: vec!["prompt".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        let mut ctl = TestCtl::connect(&state, &scoped.secret, 50313).await;
        let r = ctl
            .call(
                "fleet/prompt",
                json!({ "selector": "w-out", "prompt": "hello" }),
            )
            .await;
        assert_eq!(r["error"]["code"], ERR_DENIED, "{r}");
        let recs = state.audit.recent(&AuditQuery {
            action_prefix: Some("fleet.prompt".into()),
            ..Default::default()
        });
        assert_eq!(recs.len(), 1, "{recs:?}");
        assert_eq!(recs[0].action, "fleet.prompt");
        assert_eq!(recs[0].outcome, AuditOutcome::Denied);

        // In scope: the start record appears (the test worker then refuses prompts, which is
        // fine -- the start record is written once the worker is selected and in scope).
        let _ = ctl
            .call(
                "fleet/prompt",
                json!({ "selector": "w-in", "prompt": "hello" }),
            )
            .await;
        let starts = state.audit.recent(&AuditQuery {
            action_prefix: Some("fleet.prompt.start".into()),
            ..Default::default()
        });
        assert_eq!(starts.len(), 1, "{starts:?}");
        assert_eq!(starts[0].detail["workers"], json!(["w-in"]));
        ctl.handle.abort();
        for h in [hw1, hw2] {
            h.abort();
        }
        ws1.abort();
        ws2.abort();
    }

    #[tokio::test]
    async fn sweep_kicks_expired_token_connections_and_audits_once() {
        use crate::fleet::audit::AuditQuery;
        use crate::fleet::tokens::CreateTokenOpts;
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let core = state.admin_core();
        let t0 = now_unix_secs();
        let created = state
            .tokens
            .create_with_at(
                "short",
                Role::Ctl,
                CreateTokenOpts {
                    ttl_secs: Some(60),
                    scope: None,
                    ..Default::default()
                },
                t0,
            )
            .unwrap();
        let ctl = TestCtl::connect(&state, &created.secret, 50201).await;
        assert!(core.sweep_expired_tokens(t0 + 59).is_empty());
        assert_eq!(state.registry.list().len(), 1);

        let swept = core.sweep_expired_tokens(t0 + 61);
        assert_eq!(swept, vec![(created.view.id.clone(), 1)]);
        tokio::time::timeout(Duration::from_secs(5), ctl.handle)
            .await
            .expect("ctl connection should be kicked")
            .unwrap()
            .unwrap();
        // Second sweep: already reported and nothing left to kick.
        assert!(core.sweep_expired_tokens(t0 + 90).is_empty());
        let recs = state.audit.recent(&AuditQuery {
            action_prefix: Some("token.expired".into()),
            ..Default::default()
        });
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].target.as_deref(), Some(created.view.id.as_str()));
        assert_eq!(recs[0].detail["kicked"], 1);
        assert_eq!(recs[0].actor.role.as_deref(), Some("system"));
    }

    #[tokio::test]
    async fn ctl_exec_fanout_records_one_task_with_per_worker_results() {
        use crate::fleet::task_history::{TaskKind, TaskQuery};
        let dir = tempfile::tempdir().unwrap();
        let cfg = FleetServerConfig {
            token_store_path: Some(dir.path().join("tokens.json")),
            ..Default::default()
        };
        let state = Arc::new(FleetState::try_new(cfg, None).unwrap());
        let (hw1, ws1) = spawn_test_worker(&state, "w-a", "web", 50401).await;
        let (hw2, ws2) = spawn_test_worker(&state, "w-b", "web", 50402).await;

        let created = state.tokens.create("ops-ctl", Role::Ctl).unwrap();
        let mut ctl = TestCtl::connect(&state, &created.secret, 50403).await;
        let res = ctl
            .call(
                "fleet/exec",
                json!({ "selector": "tag:web", "command": "echo hi", "cwd": "/tmp" }),
            )
            .await;
        assert_eq!(res["result"]["total"], 2, "{res}");
        assert_eq!(res["result"]["ok"], 2, "{res}");

        let recs = state.history.query(&TaskQuery {
            kind: Some(TaskKind::Exec),
            ..Default::default()
        });
        assert_eq!(recs.len(), 1, "{recs:?}");
        let rec = &recs[0];
        assert!(rec.id.starts_with("f-"), "{}", rec.id);
        assert_eq!(rec.status, "ok");
        assert_eq!(rec.exit_code, Some(0));
        assert_eq!(rec.selector, "tag:web");
        assert_eq!(rec.text, "echo hi");
        assert_eq!(rec.params["cwd"], "/tmp");
        assert_eq!(rec.workers, vec!["w-a", "w-b"]);
        assert_eq!(rec.actor.channel, "ctl");
        assert_eq!(rec.actor.token_name.as_deref(), Some("ops-ctl"));
        assert_eq!(rec.results.len(), 2);
        assert_eq!(rec.results[0].worker, "w-a");
        assert_eq!(rec.results[0].status, "ok");
        assert_eq!(rec.results[0].exit_code, Some(0));
        assert_eq!(rec.results[1].worker, "w-b");

        let out = String::from_utf8(state.history.read_output(&rec.id).unwrap()).unwrap();
        assert!(out.contains("=== w-a (ok, exit 0) ===\nhi\n"), "{out}");
        assert!(out.contains("=== w-b (ok, exit 0) ===\nhi\n"), "{out}");

        ctl.handle.abort();
        hw1.abort();
        hw2.abort();
        ws1.abort();
        ws2.abort();
    }

    #[test]
    fn reopen_aborts_running_tasks_and_writes_audit_record() {
        use crate::fleet::audit::AuditQuery;
        use crate::fleet::task_history::{TaskKind, default_task_history_path_for};
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("tokens.json");
        let audit_path = dir.path().join("audit.jsonl");

        {
            let h = TaskHistory::open(default_task_history_path_for(&token_path)).unwrap();
            h.insert(TaskRecord::start(
                "t-stale",
                TaskKind::Prompt,
                TaskActor {
                    channel: "admin".to_string(),
                    ..Default::default()
                },
                "w1",
                "still running",
                json!({}),
            ));
        }

        let state = FleetState::try_new(
            FleetServerConfig {
                token_store_path: Some(token_path),
                audit_log_path: Some(audit_path),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let t = state.history.get("t-stale").unwrap();
        assert_eq!(t.status, "aborted");
        let recs = state.audit.recent(&AuditQuery {
            action_prefix: Some("task.aborted_on_restart".into()),
            ..Default::default()
        });
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].detail["count"], 1);
        assert_eq!(recs[0].actor.role.as_deref(), Some("system"));
    }

    #[tokio::test]
    async fn pong_health_parsing_and_inventory_view() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let (hw, ws) = spawn_test_worker(&state, "w-health", "gpu", 50410).await;

        let handle = state
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get("w-health")
            .cloned()
            .unwrap();

        // Missing or malformed health in pong is ignored cleanly.
        handle.update_health_from_pong(&json!({ "pong": 1 }), 1_000_000);
        assert!(handle.health_snapshot().is_none());
        handle.update_health_from_pong(&json!({ "pong": 2, "health": "bad" }), 1_001_000);
        assert!(handle.health_snapshot().is_none());

        let sample = WorkerHealth {
            load: Some([3.0, 1.5, 1.0]),
            cpus: Some(2),
            mem_total_bytes: Some(100 << 30),
            mem_available_bytes: Some(50 << 30),
            disk_free_bytes: Some(80 << 30),
            disk_total_bytes: Some(200 << 30),
            uptime_secs: Some(3600),
            worker_uptime_secs: Some(42),
            acp_tasks: Some(1),
            execs: Some(2),
        };
        handle.update_health_from_pong(&json!({ "pong": 3, "health": sample }), 1_000_000);

        let rec = state.inventory.get("w-health").unwrap();
        let online_view = build_inventory_view(&rec, Some(&handle), 1005);
        assert_eq!(online_view.health, Some(sample.clone()));
        assert_eq!(online_view.health_level.as_deref(), Some("warn"));
        assert_eq!(online_view.health_age_secs, Some(5));

        let offline_view = build_inventory_view(&rec, None, 1005);
        assert!(offline_view.health.is_none());
        assert!(offline_view.health_level.is_none());
        assert!(offline_view.health_age_secs.is_none());

        let list_res = handle_ctl_list(&json!({ "selector": "all" }), &state, None).unwrap();
        let views: Vec<WorkerView> = serde_json::from_value(list_res["workers"].clone()).unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].health, Some(sample));

        hw.abort();
        ws.abort();
    }

    #[tokio::test]
    async fn pending_approval_flow_blocks_until_approved_and_coalesces_audit() {
        use crate::fleet::audit::AuditQuery;

        let state = Arc::new(FleetState::new(
            FleetServerConfig {
                require_worker_approval: true,
                ..Default::default()
            },
            None,
        ));
        let core = state.admin_core();
        let peer: SocketAddr = "127.0.0.1:50420".parse().unwrap();

        // First connection from unknown worker -> pending_approval.
        for attempt in 0..2 {
            let (srv, cli) = duplex(8192);
            let (r, w) = tokio::io::split(srv);
            let (cli_r, _cli_w) = tokio::io::split(cli);
            let mut lines = BufReader::new(cli_r).lines();

            let h = tokio::spawn(handle_worker(
                r,
                w,
                peer,
                Arc::clone(&state),
                test_worker_hello("w-pend", "n-pend", None),
            ));
            let welcome: Welcome =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(!welcome.ok, "attempt {attempt}");
            assert_eq!(welcome.error.as_deref(), Some("pending_approval"));
            assert_eq!(
                welcome.message.as_deref(),
                Some("worker is waiting for admin approval")
            );
            h.await.unwrap().unwrap();
        }

        // Appears in inventory with approved=false, status="pending".
        let listed = core.list_workers();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "w-pend");
        assert_eq!(listed[0].status, "pending");
        assert!(!listed[0].approved);
        assert!(listed[0].pending_since.is_some());

        // worker.pending audit was coalesced to 1 record within 10 minutes.
        let pending_audits = state.audit.recent(&AuditQuery {
            action_prefix: Some("worker.pending".into()),
            ..Default::default()
        });
        assert_eq!(pending_audits.len(), 1);

        // Approve and reconnect -> succeeds.
        let approved_view = core.approve_worker("w-pend").unwrap();
        assert!(approved_view.approved);
        assert_eq!(approved_view.pending_since, None);

        let (srv, cli) = duplex(8192);
        let (r, w) = tokio::io::split(srv);
        let (cli_r, cli_w) = tokio::io::split(cli);
        let mut lines = BufReader::new(cli_r).lines();
        let h = tokio::spawn(handle_worker(
            r,
            w,
            peer,
            Arc::clone(&state),
            test_worker_hello("w-pend", "n-pend", None),
        ));
        let welcome: Welcome =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome.ok, "{welcome:?}");
        assert!(core.list_workers()[0].approved);

        drop(cli_w);
        drop(lines);
        h.await.unwrap().unwrap();

        // Another unknown worker can be rejected (forgotten from pending queue).
        let (srv2, cli2) = duplex(8192);
        let (r2, w2) = tokio::io::split(srv2);
        let (cli_r2, _cli_w2) = tokio::io::split(cli2);
        let mut lines2 = BufReader::new(cli_r2).lines();
        let h2 = tokio::spawn(handle_worker(
            r2,
            w2,
            peer,
            Arc::clone(&state),
            test_worker_hello("w-rej", "n-rej", None),
        ));
        let w2_welcome: Welcome =
            serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(w2_welcome.error.as_deref(), Some("pending_approval"));
        h2.await.unwrap().unwrap();

        core.reject_worker("w-rej").unwrap();
        assert!(!core.list_workers().iter().any(|w| w.id == "w-rej"));
    }

    #[tokio::test]
    async fn enrollment_token_binds_auto_approves_and_rejects_other_worker_id() {
        use crate::fleet::audit::{AuditOutcome, AuditQuery};

        let state = Arc::new(FleetState::new(
            FleetServerConfig {
                require_worker_approval: true,
                ..Default::default()
            },
            None,
        ));
        let core = state.admin_core();
        let peer: SocketAddr = "127.0.0.1:50421".parse().unwrap();

        let enr = core
            .create_token_with(
                "enroll-w1",
                Role::Worker,
                CreateTokenOpts {
                    ttl_secs: Some(900),
                    enroll: true,
                    ..Default::default()
                },
            )
            .unwrap();

        // First worker connects with enrollment token: auto-approved and bound.
        let (srv1, cli1) = duplex(8192);
        let (r1, w1) = tokio::io::split(srv1);
        let (cli_r1, cli_w1) = tokio::io::split(cli1);
        let mut lines1 = BufReader::new(cli_r1).lines();
        let h1 = tokio::spawn(handle_worker(
            r1,
            w1,
            peer,
            Arc::clone(&state),
            test_worker_hello("w-enrolled", "n-1", Some(&enr.secret)),
        ));
        let welcome1: Welcome =
            serde_json::from_str(&lines1.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome1.ok, "{welcome1:?}");

        let tok_view = core
            .list_tokens()
            .into_iter()
            .find(|t| t.id == enr.view.id)
            .unwrap();
        assert!(tok_view.enroll);
        assert_eq!(tok_view.bound_worker.as_deref(), Some("w-enrolled"));
        assert_eq!(tok_view.expires_at, None);

        let inv_w = core
            .list_workers()
            .into_iter()
            .find(|w| w.id == "w-enrolled")
            .unwrap();
        assert!(inv_w.approved);

        let enrolled_audits = state.audit.recent(&AuditQuery {
            action_prefix: Some("worker.enrolled".into()),
            ..Default::default()
        });
        assert_eq!(enrolled_audits.len(), 1);
        assert_eq!(enrolled_audits[0].outcome, AuditOutcome::Ok);
        assert_eq!(enrolled_audits[0].detail["token_id"], enr.view.id);
        assert_eq!(enrolled_audits[0].detail["worker"], "w-enrolled");

        // A different worker id using the same bound token is rejected as unauthorized.
        let (srv2, cli2) = duplex(8192);
        let (r2, w2) = tokio::io::split(srv2);
        let (cli_r2, _cli_w2) = tokio::io::split(cli2);
        let mut lines2 = BufReader::new(cli_r2).lines();
        let h2 = tokio::spawn(handle_worker(
            r2,
            w2,
            peer,
            Arc::clone(&state),
            test_worker_hello("w-impostor", "n-2", Some(&enr.secret)),
        ));
        let welcome2: Welcome =
            serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
        assert!(!welcome2.ok);
        assert_eq!(welcome2.error.as_deref(), Some("unauthorized"));
        h2.await.unwrap().unwrap();

        let denied = state.audit.recent(&AuditQuery {
            action_prefix: Some("auth.worker".into()),
            outcome: Some(AuditOutcome::Denied),
            ..Default::default()
        });
        assert_eq!(denied.len(), 1);
        assert_eq!(denied[0].error.as_deref(), Some("enroll_token_bound"));

        // Disconnect w-enrolled and reconnect with the same id -> succeeds.
        drop(cli_w1);
        drop(lines1);
        h1.await.unwrap().unwrap();

        let (srv3, cli3) = duplex(8192);
        let (r3, w3) = tokio::io::split(srv3);
        let (cli_r3, cli_w3) = tokio::io::split(cli3);
        let mut lines3 = BufReader::new(cli_r3).lines();
        let h3 = tokio::spawn(handle_worker(
            r3,
            w3,
            peer,
            Arc::clone(&state),
            test_worker_hello("w-enrolled", "n-1", Some(&enr.secret)),
        ));
        let welcome3: Welcome =
            serde_json::from_str(&lines3.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome3.ok, "{welcome3:?}");

        // Second connect did NOT emit a duplicate worker.enrolled audit.
        let enrolled_audits_after = state.audit.recent(&AuditQuery {
            action_prefix: Some("worker.enrolled".into()),
            ..Default::default()
        });
        assert_eq!(enrolled_audits_after.len(), 1);

        drop(cli_w3);
        drop(lines3);
        h3.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn open_shell_denied_without_cap_and_routing_checks_conn() {
        use crate::fleet::proto::b64_encode;
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let peer: SocketAddr = "127.0.0.1:50500".parse().unwrap();

        // 1. Worker without caps.shell_pty is denied.
        let (srv_no, cli_no) = duplex(8192);
        let (r_no, w_no) = tokio::io::split(srv_no);
        let (cli_r_no, cli_w_no) = tokio::io::split(cli_no);
        let mut lines_no = BufReader::new(cli_r_no).lines();
        let h_no = tokio::spawn(handle_worker(
            r_no,
            w_no,
            peer,
            Arc::clone(&state),
            test_worker_hello("w-noshell", "n-no", None),
        ));
        let w_no_welcome: Welcome =
            serde_json::from_str(&lines_no.next_line().await.unwrap().unwrap()).unwrap();
        assert!(w_no_welcome.ok);
        let no_handle = state.worker("w-noshell").unwrap();
        let err = state
            .open_shell(&no_handle, 80, 24, "tok-a", "admin-a")
            .await
            .err()
            .unwrap();
        assert_eq!(err.0, ERR_DENIED);
        drop(cli_w_no);
        drop(lines_no);
        h_no.await.unwrap().unwrap();

        // 2. Two workers with caps.shell_pty=true: w2 cannot inject output/exit into w1's shell.
        let mut h1_hello = test_worker_hello("w-shell-1", "n-s1", None);
        h1_hello.caps.shell_pty = true;
        let (srv1, cli1) = duplex(16 * 1024);
        let (r1, w1) = tokio::io::split(srv1);
        let (cli_r1, mut cli_w1) = tokio::io::split(cli1);
        let mut lines1 = BufReader::new(cli_r1).lines();
        let h1 = tokio::spawn(handle_worker(r1, w1, peer, Arc::clone(&state), h1_hello));
        let welcome1: Welcome =
            serde_json::from_str(&lines1.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome1.ok);

        let mut h2_hello = test_worker_hello("w-shell-2", "n-s2", None);
        h2_hello.caps.shell_pty = true;
        let (srv2, cli2) = duplex(16 * 1024);
        let (r2, w2) = tokio::io::split(srv2);
        let (cli_r2, mut cli_w2) = tokio::io::split(cli2);
        let mut lines2 = BufReader::new(cli_r2).lines();
        let h2 = tokio::spawn(handle_worker(r2, w2, peer, Arc::clone(&state), h2_hello));
        let welcome2: Welcome =
            serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome2.ok);

        // Spawn responder for w1's shell/open RPC request.
        let responder1 = tokio::spawn(async move {
            let line = lines1.next_line().await.unwrap().unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["method"], "shell/open");
            let sid = req["params"]["shell_id"].as_str().unwrap().to_string();
            let resp = json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": { "shell_id": sid, "sandbox": "off", "pid": 4242 }
            });
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            cli_w1.write_all(out.as_bytes()).await.unwrap();
            cli_w1.flush().await.unwrap();
            (lines1, cli_w1)
        });

        let w1_handle = state.worker("w-shell-1").unwrap();
        let mut shell = state
            .open_shell(&w1_handle, 80, 24, "tok-a", "admin-a")
            .await
            .ok()
            .unwrap();
        assert_eq!(shell.sandbox, "off");
        assert_eq!(shell.pid, Some(4242));
        let (lines1, mut cli_w1) = responder1.await.unwrap();

        // Spoofed output and exit from w2 must be ignored.
        for notif in [
            json!({
                "jsonrpc": "2.0",
                "method": "shell/output",
                "params": { "shell_id": shell.shell_id, "b64": b64_encode(b"spoofed") }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "shell/exit",
                "params": { "shell_id": shell.shell_id, "code": 0, "reason": "spoofed" }
            }),
        ] {
            let mut s = serde_json::to_string(&notif).unwrap();
            s.push('\n');
            cli_w2.write_all(s.as_bytes()).await.unwrap();
        }
        cli_w2.flush().await.unwrap();

        // Legitimate output from w1 arrives intact.
        let legit = json!({
            "jsonrpc": "2.0",
            "method": "shell/output",
            "params": { "shell_id": shell.shell_id, "b64": b64_encode(b"legit") }
        });
        let mut s = serde_json::to_string(&legit).unwrap();
        s.push('\n');
        cli_w1.write_all(s.as_bytes()).await.unwrap();
        cli_w1.flush().await.unwrap();

        let ev = tokio::time::timeout(Duration::from_secs(3), shell.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev, ShellEvent::Output(b"legit".to_vec()));

        // Worker disconnect cleanup emits Exit { code: None, reason: "worker disconnected" }.
        drop(cli_w1);
        drop(lines1);
        h1.await.unwrap().unwrap();
        let exit_ev = tokio::time::timeout(Duration::from_secs(3), shell.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            exit_ev,
            ShellEvent::Exit {
                code: None,
                reason: "worker disconnected".to_string(),
            }
        );

        drop(cli_w2);
        drop(lines2);
        h2.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn shell_detach_reattach_ownership_and_shadow_viewers() {
        use crate::fleet::proto::b64_encode;
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let peer: SocketAddr = "127.0.0.1:50501".parse().unwrap();

        let mut hello = test_worker_hello("w-reattach", "n-reattach", None);
        hello.caps.shell_pty = true;
        hello.caps.shell_reattach = true;
        let (srv, cli) = duplex(32 * 1024);
        let (r, w) = tokio::io::split(srv);
        let (cli_r, mut cli_w) = tokio::io::split(cli);
        let mut lines = BufReader::new(cli_r).lines();
        let wh = tokio::spawn(handle_worker(r, w, peer, Arc::clone(&state), hello));
        let welcome: Welcome =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome.ok);

        let closed_seen = Arc::new(AtomicBool::new(false));
        let detach_seen = Arc::new(AtomicBool::new(false));
        let closed_c = Arc::clone(&closed_seen);
        let detach_c = Arc::clone(&detach_seen);
        let (attach_seen_tx, mut attach_seen_rx) = mpsc::channel::<String>(4);

        let worker_task = tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                match msg.get("method").and_then(Value::as_str) {
                    Some("shell/open") => {
                        let sid = msg["params"]["shell_id"].as_str().unwrap().to_string();
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": { "shell_id": sid, "sandbox": "bwrap", "pid": 777 }
                        });
                        let mut out = serde_json::to_string(&resp).unwrap();
                        out.push('\n');
                        cli_w.write_all(out.as_bytes()).await.unwrap();
                        cli_w.flush().await.unwrap();
                    }
                    Some("shell/detach") => {
                        detach_c.store(true, Ordering::SeqCst);
                    }
                    Some("shell/attach") => {
                        let sid = msg["params"]["shell_id"].as_str().unwrap().to_string();
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": { "replay_bytes": 0 }
                        });
                        let mut out = serde_json::to_string(&resp).unwrap();
                        out.push('\n');
                        cli_w.write_all(out.as_bytes()).await.unwrap();
                        cli_w.flush().await.unwrap();
                        let _ = attach_seen_tx.send(sid).await;
                    }
                    Some("shell/close") => {
                        closed_c.store(true, Ordering::SeqCst);
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": { "closed": true }
                        });
                        let mut out = serde_json::to_string(&resp).unwrap();
                        out.push('\n');
                        cli_w.write_all(out.as_bytes()).await.unwrap();
                        cli_w.flush().await.unwrap();
                    }
                    _ => {}
                }
            }
            cli_w
        });

        let w_handle = state.worker("w-reattach").unwrap();
        let shell = state
            .open_shell(&w_handle, 80, 24, "tok-owner", "owner-admin")
            .await
            .unwrap();
        let sid = shell.shell_id.clone();

        // Register two shadow viewers; fill the second one to verify slow viewers are dropped without closing the shell.
        let (v1_id, mut v1_rx) = state.shadow_shell("w-reattach", &sid).unwrap();
        let (v2_id, v2_rx) = state.shadow_shell("w-reattach", &sid).unwrap();
        let listed = state.list_shells("w-reattach");
        assert_eq!(listed.len(), 1);
        assert!(listed[0].attached);
        assert_eq!(listed[0].viewers, 2);

        // Detach the shell; worker receives shell/detach, never shell/close.
        assert!(state.detach_shell(&sid));
        drop(shell);

        tokio::time::timeout(Duration::from_secs(2), async {
            while !detach_seen.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!closed_seen.load(Ordering::SeqCst));
        let listed_det = state.list_shells("w-reattach");
        assert_eq!(listed_det.len(), 1);
        assert!(!listed_det[0].attached);
        assert!(listed_det[0].detached_since_ms.is_some());

        // Output arriving while detached is dropped silently for primary (shell stays alive),
        // while healthy shadow viewer still receives it.
        state.route_shell_output(
            "w-reattach",
            w_handle.conn_id,
            &json!({ "shell_id": sid, "b64": b64_encode(b"while-detached") }),
        );
        let v1_ev = tokio::time::timeout(Duration::from_secs(1), v1_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v1_ev, ShellEvent::Output(b"while-detached".to_vec()));
        assert!(!closed_seen.load(Ordering::SeqCst));
        assert_eq!(state.list_shells("w-reattach").len(), 1);

        // Overflow viewer 2 (> 1024 msgs without draining) -> dropped silently without closing the shell.
        for _ in 0..(SHELL_VIEWER_BOUND + 5) {
            state.route_shell_output(
                "w-reattach",
                w_handle.conn_id,
                &json!({ "shell_id": sid, "b64": b64_encode(b"x") }),
            );
            let _ = v1_rx.try_recv();
        }
        assert_eq!(state.list_shells("w-reattach")[0].viewers, 1);
        assert!(!closed_seen.load(Ordering::SeqCst));
        drop(v2_rx);
        let _ = v2_id;

        // Attach by another token id is denied.
        let denied = state
            .attach_shell(&w_handle, &sid, "tok-other", 100, 30)
            .await
            .err()
            .unwrap();
        assert_eq!(denied.0, ERR_DENIED);

        // Attach by owner succeeds.
        let mut reattached = state
            .attach_shell(&w_handle, &sid, "tok-owner", 100, 30)
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), attach_seen_rx.recv())
                .await
                .unwrap()
                .as_deref(),
            Some(sid.as_str())
        );

        // Second attach while attached -> ERR_WORKER_BUSY.
        let busy = state
            .attach_shell(&w_handle, &sid, "tok-owner", 80, 24)
            .await
            .err()
            .unwrap();
        assert_eq!(busy.0, ERR_WORKER_BUSY);

        // Output sent after attach is delivered on both the new handle and shadow viewer 1.
        state.route_shell_output(
            "w-reattach",
            w_handle.conn_id,
            &json!({ "shell_id": sid, "b64": b64_encode(b"after-attach") }),
        );
        let pri_ev = tokio::time::timeout(Duration::from_secs(1), reattached.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pri_ev, ShellEvent::Output(b"after-attach".to_vec()));
        let shd_ev = tokio::time::timeout(Duration::from_secs(1), v1_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(shd_ev, ShellEvent::Output(b"after-attach".to_vec()));

        state.remove_shell_viewer(&sid, v1_id);
        assert_eq!(state.list_shells("w-reattach")[0].viewers, 0);

        state.close_shell(&sid).await;
        assert!(closed_seen.load(Ordering::SeqCst));
        assert!(state.list_shells("w-reattach").is_empty());

        worker_task.abort();
        wh.abort();
    }

    #[tokio::test]
    async fn remote_approval_flow_ownership_queue_and_task_finish() {
        use crate::fleet::audit::AuditQuery;

        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let peer: SocketAddr = "127.0.0.1:50510".parse().unwrap();

        // Connect fake worker w1.
        let mut h1 = test_worker_hello("w-ap-1", "n-ap-1", None);
        h1.caps.remote_approval = true;
        let (srv1, cli1) = duplex(64 * 1024);
        let (r1, w1) = tokio::io::split(srv1);
        let (cli_r1, mut cli_w1) = tokio::io::split(cli1);
        let mut lines1 = BufReader::new(cli_r1).lines();
        let wh1 = tokio::spawn(handle_worker(r1, w1, peer, Arc::clone(&state), h1));
        let welcome1: Welcome =
            serde_json::from_str(&lines1.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome1.ok);

        // Connect second fake worker w2 (for cross-worker task check).
        let (srv2, cli2) = duplex(16 * 1024);
        let (r2, w2) = tokio::io::split(srv2);
        let (cli_r2, mut cli_w2) = tokio::io::split(cli2);
        let mut lines2 = BufReader::new(cli_r2).lines();
        let wh2 = tokio::spawn(handle_worker(
            r2,
            w2,
            peer,
            Arc::clone(&state),
            test_worker_hello("w-ap-2", "n-ap-2", None),
        ));
        let welcome2: Welcome =
            serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome2.ok);

        // Ack `fleet/run_task` on w1.
        let run_ack = tokio::spawn(async move {
            loop {
                let line = lines1.next_line().await.unwrap().unwrap();
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg.get("method").and_then(Value::as_str) == Some("fleet/run_task") {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": { "accepted": true }
                    });
                    let mut out = serde_json::to_string(&resp).unwrap();
                    out.push('\n');
                    cli_w1.write_all(out.as_bytes()).await.unwrap();
                    cli_w1.flush().await.unwrap();
                    return (lines1, cli_w1);
                }
            }
        });

        let req = PromptRequest {
            selector: "w-ap-1".to_string(),
            prompt: "do something".to_string(),
            backend: None,
            model: None,
            reasoning: None,
            timeout_secs: 60,
            queue_secs: 5,
            show_thoughts: false,
            advisor: None,
            resume_session: None,
        };
        let mut task = state
            .start_prompt(&req, TaskOwner::Admin(1), None, None)
            .await
            .ok()
            .unwrap();
        let (mut lines1, mut cli_w1) = run_ack.await.unwrap();
        let mut task_events = task.take_events();
        let task_id = task.task_id.clone();

        // 1. w1 sends `fleet/permission_request`; test reads event, checks authority, resolves allow, checks replay.
        let perm_req = json!({
            "jsonrpc": "2.0",
            "id": 101,
            "method": "fleet/permission_request",
            "params": {
                "task_id": task_id,
                "title": "Run shell command",
                "kind": "execute",
                "summary": "ls -la",
                "timeout_secs": 30
            }
        });
        let mut s = serde_json::to_string(&perm_req).unwrap();
        s.push('\n');
        cli_w1.write_all(s.as_bytes()).await.unwrap();
        cli_w1.flush().await.unwrap();

        let ev = tokio::time::timeout(Duration::from_secs(3), task_events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev["type"], "permission_request");
        assert_eq!(ev["title"], "Run shell command");
        assert_eq!(ev["tool_kind"], "execute");
        assert_eq!(ev["summary"], "ls -la");
        assert_eq!(ev["timeout_secs"], 30);
        let ap_id = ev["approval_id"].as_str().unwrap().to_string();
        assert!(ap_id.starts_with("ap-"));
        assert_eq!(state.approval_worker(&ap_id).as_deref(), Some("w-ap-1"));
        assert_eq!(state.list_approvals().len(), 1);

        // (a) Ctl(99) denied without removing entry.
        let err = state
            .resolve_approval(
                &ap_id,
                true,
                ApprovalAuthority::Ctl(99),
                AuditActor::new("ctl"),
            )
            .unwrap_err();
        assert_eq!(err.0, ERR_DENIED);
        assert_eq!(state.list_approvals().len(), 1);

        // (b) AdminOperator resolves allow -> Ok(true) and w1 receives {"decision":"allow"}.
        let ok = state
            .resolve_approval(
                &ap_id,
                true,
                ApprovalAuthority::AdminOperator,
                AuditActor::new("admin_web").token("tk_1", "op-alice"),
            )
            .unwrap();
        assert!(ok);

        let w1_resp_line = loop {
            let line = tokio::time::timeout(Duration::from_secs(3), lines1.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(101)) {
                break v;
            }
        };
        assert_eq!(w1_resp_line["result"]["decision"], "allow");
        assert_eq!(w1_resp_line["result"]["approval_id"], ap_id);

        let resolved_ev = tokio::time::timeout(Duration::from_secs(3), task_events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved_ev["type"], "permission_resolved");
        assert_eq!(resolved_ev["approval_id"], ap_id);
        assert_eq!(resolved_ev["decision"], "allow");
        assert_eq!(resolved_ev["by"], "op-alice");

        // (c) Replay of same approval_id -> Ok(false).
        assert!(
            !state
                .resolve_approval(
                    &ap_id,
                    true,
                    ApprovalAuthority::AdminFull,
                    AuditActor::new("admin_web"),
                )
                .unwrap()
        );

        // 2. Request for unknown task and for task belonging to another worker -> deny "unknown task".
        for (req_id, tid, w) in [
            (201, "t-nonexistent", &mut cli_w1),
            (202, task_id.as_str(), &mut cli_w2),
        ] {
            let msg = json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "fleet/permission_request",
                "params": {
                    "task_id": tid,
                    "title": "Read file",
                    "summary": "secret"
                }
            });
            let mut out = serde_json::to_string(&msg).unwrap();
            out.push('\n');
            w.write_all(out.as_bytes()).await.unwrap();
            w.flush().await.unwrap();
        }

        let r201: Value = loop {
            let line = lines1.next_line().await.unwrap().unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(201)) {
                break v;
            }
        };
        assert_eq!(r201["result"]["decision"], "deny");
        assert_eq!(r201["result"]["reason"], "unknown task");

        let r202: Value = loop {
            let line = lines2.next_line().await.unwrap().unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(202)) {
                break v;
            }
        };
        assert_eq!(r202["result"]["decision"], "deny");
        assert_eq!(r202["result"]["reason"], "unknown task");

        // 3. Queue full: 4 pending requests succeed in queuing, 5th returns "approval queue full".
        for i in 1..=APPROVAL_MAX_PENDING_PER_TASK {
            let msg = json!({
                "jsonrpc": "2.0",
                "id": 300 + i,
                "method": "fleet/permission_request",
                "params": {
                    "task_id": task_id,
                    "title": format!("Queued {i}"),
                    "summary": "payload"
                }
            });
            let mut out = serde_json::to_string(&msg).unwrap();
            out.push('\n');
            cli_w1.write_all(out.as_bytes()).await.unwrap();
        }
        cli_w1.flush().await.unwrap();

        for _ in 0..APPROVAL_MAX_PENDING_PER_TASK {
            let ev = tokio::time::timeout(Duration::from_secs(3), task_events.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ev["type"], "permission_request");
        }
        assert_eq!(state.list_approvals().len(), APPROVAL_MAX_PENDING_PER_TASK);

        let msg_5th = json!({
            "jsonrpc": "2.0",
            "id": 399,
            "method": "fleet/permission_request",
            "params": {
                "task_id": task_id,
                "title": "Overflow",
                "summary": "payload"
            }
        });
        let mut out = serde_json::to_string(&msg_5th).unwrap();
        out.push('\n');
        cli_w1.write_all(out.as_bytes()).await.unwrap();
        cli_w1.flush().await.unwrap();

        let r399: Value = loop {
            let line = tokio::time::timeout(Duration::from_secs(3), lines1.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(399)) {
                break v;
            }
        };
        assert_eq!(r399["result"]["decision"], "deny");
        assert_eq!(r399["result"]["reason"], "approval queue full");

        // Ensure summary was never logged to the audit log.
        let req_audits = state.audit.recent(&AuditQuery {
            action_prefix: Some("fleet.approval.request".into()),
            ..Default::default()
        });
        assert!(!req_audits.is_empty());
        for rec in &req_audits {
            assert!(rec.detail.get("summary").is_none());
        }

        // 4. Task finished -> pending requests return deny "task finished".
        drop(task);
        let mut finished_ids = std::collections::HashSet::new();
        while finished_ids.len() < APPROVAL_MAX_PENDING_PER_TASK {
            let line = tokio::time::timeout(Duration::from_secs(3), lines1.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if let Some(id) = v.get("id").and_then(Value::as_u64)
                && (301..=304).contains(&(id as usize))
            {
                assert_eq!(v["result"]["decision"], "deny");
                assert_eq!(v["result"]["reason"], "task finished");
                finished_ids.insert(id);
            }
        }
        assert!(state.list_approvals().is_empty());

        drop(cli_w1);
        drop(lines1);
        drop(cli_w2);
        drop(lines2);
        wh1.await.unwrap().unwrap();
        wh2.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn remote_approval_clamps_timeout_to_min_and_times_out() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let (rpc, _req_rx, _notif_rx) = {
            let (a, b) = duplex(4096);
            let (ar, aw) = tokio::io::split(a);
            let (_br, _bw) = tokio::io::split(b);
            RpcClient::spawn_with_limit(ar, aw, 64 * 1024)
        };
        let mut hello = test_worker_hello("w-to", "n-to", None);
        hello.caps.remote_approval = true;
        let worker = Arc::new(WorkerHandle {
            info: WorkerInfo::from_hello(&hello, "127.0.0.1:50511"),
            nonce: hello.nonce,
            conn_id: 42,
            token_id: "tk_w".to_string(),
            token_name: "w".to_string(),
            rpc,
            inflight: Arc::new(Semaphore::new(1)),
            active_tasks: AtomicUsize::new(0),
            missed_pings: AtomicU32::new(0),
            rtt_ms: AtomicU32::new(RTT_UNSET),
            connected_at: Instant::now(),
            kill: watch::channel(false).0,
            tags: std::sync::RwLock::new(vec![]),
            caps: std::sync::RwLock::new(hello.caps.clone()),
            draining: AtomicBool::new(false),
            disc_reason: std::sync::Mutex::new(None),
            health: std::sync::Mutex::new(None),
        });
        let (events_tx, mut events_rx) = mpsc::channel(8);
        let (done_tx, _done_rx) = oneshot::channel();
        state.tasks.lock().unwrap().insert(
            "t-to".to_string(),
            TaskEntry {
                worker_id: "w-to".to_string(),
                worker_conn_id: 42,
                token_id: "tk_w".to_string(),
                token_name: "w".to_string(),
                ticket: "tick".to_string(),
                owner: TaskOwner::Admin(1),
                first_slot: None,
                acp_count: 0,
                acp_kills: vec![],
                events: events_tx,
                done: Some(done_tx),
                dropped: Arc::new(AtomicU64::new(0)),
            },
        );

        let st = Arc::clone(&state);
        let wk = Arc::clone(&worker);
        let fut = tokio::spawn(async move {
            st.handle_permission_request(
                &wk,
                json!({
                    "task_id": "t-to",
                    "title": "Slow op",
                    "summary": "details",
                    "timeout_secs": 1
                }),
            )
            .await
        });

        let req_ev = events_rx.recv().await.unwrap();
        assert_eq!(req_ev["type"], "permission_request");
        assert_eq!(req_ev["timeout_secs"], APPROVAL_MIN_TIMEOUT_SECS);

        let resp = fut.await.unwrap();
        assert_eq!(resp["decision"], "deny");
        assert_eq!(resp["reason"], "timeout");
        assert!(state.list_approvals().is_empty());

        let res_ev = events_rx.recv().await.unwrap();
        assert_eq!(res_ev["type"], "permission_resolved");
        assert_eq!(res_ev["decision"], "deny");
        assert_eq!(res_ev["reason"], "timeout");
        assert!(res_ev["by"].is_null());
    }

    #[tokio::test]
    async fn worker_sessions_inventory_cap_and_resume_gate() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let core = state.admin_core();

        // Connect w-no-sess (sessions=false) and w-sess (sessions=true).
        let mut h1 = test_worker_hello("w-no-sess", "n1", None);
        h1.caps.sessions = false;
        let (srv1, _cli1) = duplex(4096);
        let (r1, w1) = tokio::io::split(srv1);
        let t1 = tokio::spawn(handle_worker(
            r1,
            w1,
            "127.0.0.1:50520".parse().unwrap(),
            Arc::clone(&state),
            h1,
        ));

        let mut h2 = test_worker_hello("w-sess", "n2", None);
        h2.caps.sessions = true;
        let (srv2, cli2) = duplex(8192);
        let (r2, w2) = tokio::io::split(srv2);
        let (cli2_r, mut cli2_w) = tokio::io::split(cli2);
        let t2 = tokio::spawn(handle_worker(
            r2,
            w2,
            "127.0.0.1:50521".parse().unwrap(),
            Arc::clone(&state),
            h2,
        ));

        tokio::time::timeout(Duration::from_secs(2), async {
            while state.worker("w-no-sess").is_none() || state.worker("w-sess").is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let workers = core.list_workers();
        let no_sess_view = workers.iter().find(|w| w.id == "w-no-sess").unwrap();
        let sess_view = workers.iter().find(|w| w.id == "w-sess").unwrap();
        assert!(!no_sess_view.sessions);
        assert!(sess_view.sessions);

        // Unsupported worker -> 409 on worker_sessions and worker_session_history.
        let (status, _) = core.worker_sessions("w-no-sess", None).await.unwrap_err();
        assert_eq!(status, 409);
        let (status, _) = core
            .worker_session_history("w-no-sess", "abc", None)
            .await
            .unwrap_err();
        assert_eq!(status, 409);

        // PromptRequest::from_params validates resume_session.
        assert!(
            PromptRequest::from_params(&json!({
                "selector": "w-sess",
                "prompt": "hi",
                "resume_session": "../evil"
            }))
            .is_err()
        );
        let req = PromptRequest::from_params(&json!({
            "selector": "w-no-sess",
            "prompt": "hi",
            "resume_session": "sess-1"
        }))
        .unwrap();
        assert_eq!(req.resume_session.as_deref(), Some("sess-1"));

        // start_prompt rejects resume on worker without caps.sessions with ERR_WORKER_BUSY (409).
        let (code, msg) = state
            .start_prompt(&req, TaskOwner::Admin(1), None, None)
            .await
            .err()
            .unwrap();
        assert_eq!(code, ERR_WORKER_BUSY);
        assert_eq!(msg, "worker does not support session resume");

        // Supported worker forwards sessions/list and returns 200.
        let responder = tokio::spawn(async move {
            let mut lines = BufReader::new(cli2_r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg.get("method").and_then(Value::as_str) == Some("sessions/list") {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": { "sessions": [{ "session_id": "s-1" }] }
                    });
                    let mut out = serde_json::to_string(&resp).unwrap();
                    out.push('\n');
                    cli2_w.write_all(out.as_bytes()).await.unwrap();
                    cli2_w.flush().await.unwrap();
                    break;
                }
            }
        });

        let listed = core.worker_sessions("w-sess", Some(10)).await.unwrap();
        assert_eq!(listed["sessions"][0]["session_id"], "s-1");
        responder.await.unwrap();

        t1.abort();
        t2.abort();
    }

    #[tokio::test]
    async fn interrupted_task_report_marks_history_aborted() {
        let state = FleetState::new(FleetServerConfig::default(), None);
        let actor = AuditActor::new("ctl");
        let mut rec = TaskRecord::start(
            "t-int",
            TaskKind::Prompt,
            TaskActor::from_audit("ctl", &actor),
            "w-int",
            "do work",
            json!({}),
        );
        rec.workers = vec!["w-int".to_string()];
        state.history.insert(rec);

        // A report from another worker must not touch this task.
        assert_eq!(
            state.mark_interrupted_tasks(
                "other",
                1,
                &json!({ "tasks": [{ "id": "t-int", "tail": "x" }] })
            ),
            0
        );
        assert_eq!(state.history.get("t-int").unwrap().status, "running");

        assert_eq!(
            state.mark_interrupted_tasks(
                "w-int",
                1,
                &json!({ "reason": "restart", "tasks": [{ "id": "t-int", "tail": "last line" }] })
            ),
            1
        );
        let rec = state.history.get("t-int").unwrap();
        assert_eq!(rec.status, "aborted");
        assert_eq!(rec.stop_reason.as_deref(), Some("interrupted"));
        assert!(rec.error.unwrap().contains("restarted"));
        assert!(rec.summary.contains("last line"));
    }

    #[tokio::test]
    async fn worker_to_worker_copy_relays_chunks_and_splits_authorization() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));

        let mut src_hello = test_worker_hello("w-src", "n-src", None);
        src_hello.caps.files = true;
        let (src_srv, src_cli) = duplex(64 * 1024);
        let (sr, sw) = tokio::io::split(src_srv);
        let (src_r, mut src_w) = tokio::io::split(src_cli);
        let src_task = tokio::spawn(handle_worker(
            sr,
            sw,
            "127.0.0.1:50600".parse().unwrap(),
            Arc::clone(&state),
            src_hello,
        ));
        let src_side = tokio::spawn(async move {
            let mut lines = BufReader::new(src_r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let id = msg["id"].clone();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let result = match method {
                    "files/stat" => json!({
                        "path": "a.txt",
                        "kind": "file",
                        "size": 5,
                        "mtime_secs": 1,
                        "sha256": digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hello")),
                    }),
                    "files/read" => {
                        let offset = msg["params"]["offset"].as_u64().unwrap_or(0);
                        if offset == 0 {
                            json!({ "b64": b64_encode(b"he"), "offset": 0, "len": 2, "eof": false, "size": 5 })
                        } else {
                            json!({ "b64": b64_encode(b"llo"), "offset": 2, "len": 3, "eof": true, "size": 5 })
                        }
                    }
                    _ => json!({}),
                };
                let mut out =
                    serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
                        .unwrap();
                out.push('\n');
                let _ = src_w.write_all(out.as_bytes()).await;
                let _ = src_w.flush().await;
            }
        });

        let mut dst_hello = test_worker_hello("w-dst", "n-dst", None);
        dst_hello.caps.files = true;
        dst_hello.caps.upload = true;
        let (dst_srv, dst_cli) = duplex(64 * 1024);
        let (dr, dw) = tokio::io::split(dst_srv);
        let (dst_r, mut dst_w) = tokio::io::split(dst_cli);
        let dst_task = tokio::spawn(handle_worker(
            dr,
            dw,
            "127.0.0.1:50601".parse().unwrap(),
            Arc::clone(&state),
            dst_hello,
        ));
        let writes = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let writes_side = Arc::clone(&writes);
        let dst_side = tokio::spawn(async move {
            let mut lines = BufReader::new(dst_r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let id = msg["id"].clone();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let result = if method == "files/write" {
                    let params = msg["params"].clone();
                    writes_side.lock().unwrap().push(params.clone());
                    json!({
                        "path": "b.txt",
                        "size": params["total_size"],
                        "sha256": params["sha256"],
                    })
                } else {
                    json!({})
                };
                let mut out =
                    serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
                        .unwrap();
                out.push('\n');
                let _ = dst_w.write_all(out.as_bytes()).await;
                let _ = dst_w.flush().await;
            }
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            while state.worker("w-src").is_none() || state.worker("w-dst").is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let core = state.admin_core();
        let res = core
            .copy_worker_file("w-src", "a.txt", "w-dst", "b.txt", true, true)
            .await
            .unwrap();
        assert_eq!(res["bytes"], 5);
        assert_eq!(
            res["sha256"],
            digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hello"))
        );
        let writes = writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0]["offset"], 0);
        assert_eq!(writes[0]["final_chunk"], false);
        assert_eq!(writes[1]["offset"], 2);
        assert_eq!(writes[1]["final_chunk"], true);
        assert_eq!(writes[1]["total_size"], 5);
        assert_eq!(
            writes[1]["sha256"],
            digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hello"))
        );

        // Read-only token: the source read check passes, the destination write check denies.
        let read_only = TokenScope {
            workers: Vec::new(),
            actions: vec!["files".to_string()],
            tools: Vec::new(),
        };
        let actor = AuditActor::new("ctl");
        let err = handle_ctl_files_copy(
            &json!({
                "src_worker": "w-src",
                "src_path": "a.txt",
                "dst_worker": "w-dst",
                "dst_path": "b.txt"
            }),
            &state,
            Some(&read_only),
            &actor,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, ERR_DENIED);
        assert!(err.1.contains("files.write"), "{}", err.1);

        src_task.abort();
        dst_task.abort();
        src_side.abort();
        dst_side.abort();
    }

    #[tokio::test]
    async fn worker_files_caps_chunked_download_and_mismatch() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let core = state.admin_core();

        // Worker without files cap -> 409.
        let h1 = test_worker_hello("w-nofiles", "n1", None);
        let (srv1, _cli1) = duplex(4096);
        let (r1, w1) = tokio::io::split(srv1);
        let t1 = tokio::spawn(handle_worker(
            r1,
            w1,
            "127.0.0.1:50530".parse().unwrap(),
            Arc::clone(&state),
            h1,
        ));

        // Worker with files=true, upload=false.
        let mut h2 = test_worker_hello("w-files", "n2", None);
        h2.caps.files = true;
        h2.caps.upload = false;
        let (srv2, cli2) = duplex(64 * 1024);
        let (r2, w2) = tokio::io::split(srv2);
        let (cli2_r, mut cli2_w) = tokio::io::split(cli2);
        let t2 = tokio::spawn(handle_worker(
            r2,
            w2,
            "127.0.0.1:50531".parse().unwrap(),
            Arc::clone(&state),
            h2,
        ));

        tokio::time::timeout(Duration::from_secs(2), async {
            while state.worker("w-nofiles").is_none() || state.worker("w-files").is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let workers = core.list_workers();
        let v1 = workers.iter().find(|w| w.id == "w-nofiles").unwrap();
        let v2 = workers.iter().find(|w| w.id == "w-files").unwrap();
        assert!(!v1.files && !v1.upload);
        assert!(v2.files && !v2.upload);

        let (st_no, _) = core.worker_file_list("w-nofiles", "").await.unwrap_err();
        assert_eq!(st_no, 409);
        let (st_up, _) = core
            .worker_file_write(
                "w-files",
                FileWriteParams {
                    upload_id: "u1".into(),
                    path: "a.txt".into(),
                    offset: 0,
                    b64: String::new(),
                    final_chunk: true,
                    sha256: None,
                    total_size: Some(0),
                    overwrite: false,
                    mkdir: false,
                    mode: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(st_up, 409);

        let responder = tokio::spawn(async move {
            let mut lines = BufReader::new(cli2_r).lines();
            let mut read_count = 0usize;
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let id = msg["id"].clone();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let result = match method {
                    "files/stat" => {
                        let p = msg["params"]["path"].as_str().unwrap_or("");
                        if p == "dir" {
                            json!({ "path": "dir", "kind": "dir" })
                        } else if p == "huge" {
                            json!({
                                "path": "huge",
                                "kind": "file",
                                "size": FILE_DOWNLOAD_MAX_BYTES + 1,
                                "mtime_secs": 1,
                                "sha256": "0".repeat(64)
                            })
                        } else if p == "changed" {
                            json!({
                                "path": "changed",
                                "kind": "file",
                                "size": 5,
                                "mtime_secs": 1,
                                "sha256": digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hello"))
                            })
                        } else {
                            json!({
                                "path": "sub/hi.txt",
                                "kind": "file",
                                "size": 5,
                                "mtime_secs": 1,
                                "sha256": digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hello"))
                            })
                        }
                    }
                    "files/read" => {
                        let p = msg["params"]["path"].as_str().unwrap_or("");
                        if p == "changed" {
                            json!({ "b64": b64_encode(b"world"), "offset": 0, "len": 5, "eof": true, "size": 5 })
                        } else {
                            read_count += 1;
                            if read_count == 1 {
                                json!({ "b64": b64_encode(b"he"), "offset": 0, "len": 2, "eof": false, "size": 5 })
                            } else {
                                json!({ "b64": b64_encode(b"llo"), "offset": 2, "len": 3, "eof": true, "size": 5 })
                            }
                        }
                    }
                    _ => json!({}),
                };
                let mut out = serde_json::to_string(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                }))
                .unwrap();
                out.push('\n');
                cli2_w.write_all(out.as_bytes()).await.unwrap();
                cli2_w.flush().await.unwrap();
            }
        });

        let (st_dir, _) = core
            .download_worker_file("w-files", "dir")
            .await
            .unwrap_err();
        assert_eq!(st_dir, 400);
        let (st_huge, _) = core
            .download_worker_file("w-files", "huge")
            .await
            .unwrap_err();
        assert_eq!(st_huge, 413);
        let (st_chg, _) = core
            .download_worker_file("w-files", "changed")
            .await
            .unwrap_err();
        assert_eq!(st_chg, 409);

        let (bytes, sha, name) = core
            .download_worker_file("w-files", "sub/hi.txt")
            .await
            .unwrap();
        assert_eq!(bytes, b"hello");
        assert_eq!(name, "hi.txt");
        assert_eq!(
            sha,
            digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hello"))
        );

        responder.abort();
        t1.abort();
        t2.abort();
    }

    async fn run_ed25519_handshake(
        state: Arc<FleetState>,
        peer: SocketAddr,
        hello: WorkerHello,
        sign_worker_id_override: Option<&str>,
        pkcs8_b64: &str,
        bad_signature: bool,
    ) -> (
        Welcome,
        Option<(
            tokio::task::JoinHandle<Result<()>>,
            BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
            tokio::io::WriteHalf<tokio::io::DuplexStream>,
        )>,
    ) {
        let nonce = hello.nonce.clone();
        let new_pk = hello.new_pubkey.clone();
        let sign_id = sign_worker_id_override
            .map(ToString::to_string)
            .unwrap_or_else(|| hello.id.clone());
        let (srv, cli) = duplex(16 * 1024);
        let (r, w) = tokio::io::split(srv);
        let (cli_r, mut cli_w) = tokio::io::split(cli);
        let mut lines = BufReader::new(cli_r);
        let h = tokio::spawn(handle_worker(r, w, peer, state, hello));

        let first = read_line_capped(&mut lines, 16 * 1024)
            .await
            .unwrap()
            .unwrap();
        let first_parsed: crate::fleet::proto::FirstLine =
            serde_json::from_str(first.trim()).unwrap();
        if first_parsed.msg_type == "welcome" {
            let welcome: Welcome = serde_json::from_str(first.trim()).unwrap();
            let _ = h.await;
            return (welcome, None);
        }
        assert_eq!(first_parsed.msg_type, "auth_challenge");
        let chal: AuthChallenge = serde_json::from_str(first.trim()).unwrap();
        let mut sig = identity::sign_auth_challenge(
            pkcs8_b64,
            &sign_id,
            &chal.challenge,
            &nonce,
            new_pk.as_deref(),
        )
        .unwrap();
        if bad_signature {
            let mut raw = b64_decode(&sig).unwrap();
            raw[0] ^= 0xff;
            sig = b64_encode(&raw);
        }
        let mut resp_line = serde_json::to_string(&AuthResponse {
            msg_type: "auth_response".to_string(),
            signature: sig,
        })
        .unwrap();
        resp_line.push('\n');
        cli_w.write_all(resp_line.as_bytes()).await.unwrap();
        cli_w.flush().await.unwrap();

        let wline = read_line_capped(&mut lines, 16 * 1024)
            .await
            .unwrap()
            .unwrap();
        let welcome: Welcome = serde_json::from_str(wline.trim()).unwrap();
        if welcome.ok {
            (welcome, Some((h, lines, cli_w)))
        } else {
            let _ = h.await;
            (welcome, None)
        }
    }

    #[tokio::test]
    async fn g13_activation_ed25519_antihijack_and_tag_pinning() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let core = state.admin_core();
        let peer: SocketAddr = "127.0.0.1:50601".parse().unwrap();

        let act = core
            .create_activation_token(
                "edge-box",
                ActivationTokenOpts {
                    ttl_secs: Some(600),
                    max_uses: Some(1),
                    allowed_tags: vec!["edge".into()],
                    ..Default::default()
                },
            )
            .unwrap();

        let (pkcs8, pubkey) = identity::generate_ed25519_keypair().unwrap();
        let pkcs8_b64 = b64_encode(&pkcs8);
        let pub_b64 = b64_encode(&pubkey);

        let mut hello = test_worker_hello("temp", "n-act", Some(&act.secret));
        hello.auth_mode = Some(WORKER_AUTH_ACTIVATE.to_string());
        hello.pubkey = Some(pub_b64.clone());
        hello.worker_name = Some("Edge Worker".to_string());
        hello.hostname = "Build_PC.local".to_string();
        hello.tags = vec!["edge".into(), "unapproved-admin".into()];

        let (welcome, conn) = run_ed25519_handshake(
            Arc::clone(&state),
            peer,
            hello,
            Some("__activate__"),
            &pkcs8_b64,
            false,
        )
        .await;
        assert!(welcome.ok, "{welcome:?}");
        let assigned_id = welcome.worker_id.clone().unwrap();
        assert!(
            assigned_id.starts_with("edge-worker-build-pc-local-"),
            "unexpected assigned_id: {assigned_id}"
        );

        // Unapproved hello tag stripped; only approved tag kept.
        let view = core
            .list_workers()
            .into_iter()
            .find(|w| w.id == assigned_id)
            .unwrap();
        assert!(view.has_identity);
        assert_eq!(view.identity_status, IdentityStatus::Active);
        assert_eq!(view.tags, vec!["edge".to_string()]);
        assert_eq!(view.approved_tags, Some(vec!["edge".to_string()]));

        // Activation token is now exhausted (single-use).
        let mut exhaust_hello = test_worker_hello("temp2", "n-act2", Some(&act.secret));
        exhaust_hello.auth_mode = Some(WORKER_AUTH_ACTIVATE.to_string());
        exhaust_hello.pubkey = Some(pub_b64.clone());
        let (exhaust_welcome, _) = run_ed25519_handshake(
            Arc::clone(&state),
            peer,
            exhaust_hello,
            Some("__activate__"),
            &pkcs8_b64,
            false,
        )
        .await;
        assert!(!exhaust_welcome.ok);
        assert_eq!(exhaust_welcome.error.as_deref(), Some("token_exhausted"));

        // Disconnect and reconnect via Ed25519 challenge-response.
        let (h, lines, cli_w) = conn.unwrap();
        drop(cli_w);
        drop(lines);
        h.await.unwrap().unwrap();

        // Wrong signature rejected.
        let mut bad_sig_hello = test_worker_hello(&assigned_id, "n-ed-bad", None);
        bad_sig_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
        bad_sig_hello.pubkey = Some(pub_b64.clone());
        let (bad_welcome, _) = run_ed25519_handshake(
            Arc::clone(&state),
            peer,
            bad_sig_hello,
            None,
            &pkcs8_b64,
            true,
        )
        .await;
        assert!(!bad_welcome.ok);
        assert_eq!(bad_welcome.error.as_deref(), Some("unauthorized"));

        // Legacy static token hijack attempt for `assigned_id` rejected!
        let legacy_tok = core
            .create_token_with(
                "legacy-wk",
                Role::Worker,
                CreateTokenOpts {
                    ttl_secs: Some(600),
                    ..Default::default()
                },
            )
            .unwrap();
        let (srv_hijack, cli_hijack) = duplex(8192);
        let (r_h, w_h) = tokio::io::split(srv_hijack);
        let (cli_r_h, _cli_w_h) = tokio::io::split(cli_hijack);
        let mut lines_h = BufReader::new(cli_r_h);
        let hj_task = tokio::spawn(handle_worker(
            r_h,
            w_h,
            peer,
            Arc::clone(&state),
            test_worker_hello(&assigned_id, "n-hj", Some(&legacy_tok.secret)),
        ));
        let hj_line = read_line_capped(&mut lines_h, 16 * 1024)
            .await
            .unwrap()
            .unwrap();
        let hj_welcome: Welcome = serde_json::from_str(hj_line.trim()).unwrap();
        assert!(!hj_welcome.ok);
        assert_eq!(hj_welcome.error.as_deref(), Some("unauthorized"));
        hj_task.await.unwrap().unwrap();

        // Valid Ed25519 reconnect succeeds even if worker tries to inject extra tags.
        let mut ed_hello = test_worker_hello(&assigned_id, "n-ed-ok", None);
        ed_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
        ed_hello.pubkey = Some(pub_b64.clone());
        ed_hello.tags = vec!["edge".into(), "evil".into()];
        let (ed_welcome, conn2) =
            run_ed25519_handshake(Arc::clone(&state), peer, ed_hello, None, &pkcs8_b64, false)
                .await;
        assert!(ed_welcome.ok, "{ed_welcome:?}");
        let view2 = core
            .list_workers()
            .into_iter()
            .find(|w| w.id == assigned_id)
            .unwrap();
        assert_eq!(view2.tags, vec!["edge".to_string()]);

        let (h2, lines2, cli_w2) = conn2.unwrap();
        drop(cli_w2);
        drop(lines2);
        h2.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn g13_freeze_unfreeze_revoke_reactivate_and_rotate() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let core = state.admin_core();
        let peer: SocketAddr = "127.0.0.1:50602".parse().unwrap();

        let act = core
            .create_activation_token(
                "worker-a",
                ActivationTokenOpts {
                    ttl_secs: Some(600),
                    max_uses: Some(1),
                    allowed_tags: vec!["prod".into()],
                    ..Default::default()
                },
            )
            .unwrap();
        let (pkcs8_1, pub_1) = identity::generate_ed25519_keypair().unwrap();
        let pkcs8_1_b64 = b64_encode(&pkcs8_1);
        let pub_1_b64 = b64_encode(&pub_1);

        let mut act_hello = test_worker_hello("temp", "n-1", Some(&act.secret));
        act_hello.auth_mode = Some(WORKER_AUTH_ACTIVATE.to_string());
        act_hello.pubkey = Some(pub_1_b64.clone());
        act_hello.tags = vec!["prod".into()];
        let (w_act, conn1) = run_ed25519_handshake(
            Arc::clone(&state),
            peer,
            act_hello,
            Some("__activate__"),
            &pkcs8_1_b64,
            false,
        )
        .await;
        assert!(w_act.ok);
        let wid = w_act.worker_id.unwrap();
        let (h1, _l1, _cw1) = conn1.unwrap();

        core.patch_worker(&wid, None, None, Some("keep-note"))
            .unwrap()
            .unwrap();

        // Freeze kicks live worker and rejects reconnect with worker_frozen.
        let (frozen_rec, kicked) = core.freeze_worker_identity(&wid).unwrap().unwrap();
        assert_eq!(frozen_rec.identity_status, IdentityStatus::Frozen);
        assert_eq!(kicked, 1);
        h1.await.unwrap().unwrap();

        let mut frozen_hello = test_worker_hello(&wid, "n-2", None);
        frozen_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
        frozen_hello.pubkey = Some(pub_1_b64.clone());
        let (w_frozen, _) = run_ed25519_handshake(
            Arc::clone(&state),
            peer,
            frozen_hello,
            None,
            &pkcs8_1_b64,
            false,
        )
        .await;
        assert!(!w_frozen.ok);
        assert_eq!(w_frozen.error.as_deref(), Some("worker_frozen"));

        // Unfreeze lets it reconnect.
        let unfrozen = core.unfreeze_worker_identity(&wid).unwrap().unwrap();
        assert_eq!(unfrozen.identity_status, IdentityStatus::Active);
        let mut unfr_hello = test_worker_hello(&wid, "n-3", None);
        unfr_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
        unfr_hello.pubkey = Some(pub_1_b64.clone());
        let (w_unfr, conn2) = run_ed25519_handshake(
            Arc::clone(&state),
            peer,
            unfr_hello,
            None,
            &pkcs8_1_b64,
            false,
        )
        .await;
        assert!(w_unfr.ok);
        let (h2, _l2, _cw2) = conn2.unwrap();

        // Key rotation: rotate from key1 -> key2; old key1 rejected, new key2 accepted.
        drop(_cw2);
        drop(_l2);
        h2.await.unwrap().unwrap();

        let (pkcs8_2, pub_2) = identity::generate_ed25519_keypair().unwrap();
        let pkcs8_2_b64 = b64_encode(&pkcs8_2);
        let pub_2_b64 = b64_encode(&pub_2);
        let mut rot_hello = test_worker_hello(&wid, "n-rot", None);
        rot_hello.auth_mode = Some(WORKER_AUTH_ROTATE.to_string());
        rot_hello.pubkey = Some(pub_1_b64.clone());
        rot_hello.new_pubkey = Some(pub_2_b64.clone());
        let (w_rot, conn_rot) = run_ed25519_handshake(
            Arc::clone(&state),
            peer,
            rot_hello,
            None,
            &pkcs8_1_b64,
            false,
        )
        .await;
        assert!(w_rot.ok, "{w_rot:?}");
        let (h_rot, _lr, _cwr) = conn_rot.unwrap();
        drop(_cwr);
        drop(_lr);
        h_rot.await.unwrap().unwrap();

        let mut old_key_hello = test_worker_hello(&wid, "n-old", None);
        old_key_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
        old_key_hello.pubkey = Some(pub_1_b64.clone());
        let (w_old, _) = run_ed25519_handshake(
            Arc::clone(&state),
            peer,
            old_key_hello,
            None,
            &pkcs8_1_b64,
            false,
        )
        .await;
        assert!(!w_old.ok);
        assert_eq!(w_old.error.as_deref(), Some("unauthorized"));

        let mut new_key_hello = test_worker_hello(&wid, "n-new", None);
        new_key_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
        new_key_hello.pubkey = Some(pub_2_b64.clone());
        let (w_new, conn_new) = run_ed25519_handshake(
            Arc::clone(&state),
            peer,
            new_key_hello,
            None,
            &pkcs8_2_b64,
            false,
        )
        .await;
        assert!(w_new.ok);
        let (h_new, _ln, _cwn) = conn_new.unwrap();

        // Revoke kicks live worker and rejects reconnect with unauthorized.
        let (rev_rec, rev_kicked) = core.revoke_worker_identity(&wid).unwrap().unwrap();
        assert_eq!(rev_rec.identity_status, IdentityStatus::Revoked);
        assert_eq!(rev_kicked, 1);
        h_new.await.unwrap().unwrap();

        let mut rev_hello = test_worker_hello(&wid, "n-rev", None);
        rev_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
        rev_hello.pubkey = Some(pub_2_b64.clone());
        let (w_rev, _) = run_ed25519_handshake(
            Arc::clone(&state),
            peer,
            rev_hello,
            None,
            &pkcs8_2_b64,
            false,
        )
        .await;
        assert!(!w_rev.ok);
        assert_eq!(w_rev.error.as_deref(), Some("unauthorized"));

        // Reactivate with key3: preserves notes & approved_tags!
        let react = core.create_reactivation_token(&wid, 300).unwrap().unwrap();
        let (pkcs8_3, pub_3) = identity::generate_ed25519_keypair().unwrap();
        let pkcs8_3_b64 = b64_encode(&pkcs8_3);
        let pub_3_b64 = b64_encode(&pub_3);
        let mut react_hello = test_worker_hello("temp", "n-react", Some(&react.secret));
        react_hello.auth_mode = Some(WORKER_AUTH_ACTIVATE.to_string());
        react_hello.pubkey = Some(pub_3_b64.clone());
        let (w_react, conn_react) = run_ed25519_handshake(
            Arc::clone(&state),
            peer,
            react_hello,
            Some("__activate__"),
            &pkcs8_3_b64,
            false,
        )
        .await;
        assert!(w_react.ok, "{w_react:?}");
        assert_eq!(w_react.worker_id.as_deref(), Some(wid.as_str()));
        let rec_after = core
            .list_workers()
            .into_iter()
            .find(|w| w.id == wid)
            .unwrap();
        assert_eq!(rec_after.notes, "keep-note");
        assert_eq!(rec_after.approved_tags, Some(vec!["prod".to_string()]));
        assert_eq!(rec_after.identity_status, IdentityStatus::Active);

        let (h_react, lr3, cwr3) = conn_react.unwrap();
        drop(cwr3);
        drop(lr3);
        h_react.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn disable_legacy_worker_token_rejects_legacy_handshake() {
        let state = Arc::new(FleetState::new(
            FleetServerConfig {
                disable_legacy_worker_token: true,
                ..Default::default()
            },
            None,
        ));
        let core = state.admin_core();
        let peer: SocketAddr = "127.0.0.1:50603".parse().unwrap();

        let tok = core
            .create_token_with(
                "legacy-only",
                Role::Worker,
                CreateTokenOpts {
                    ttl_secs: Some(600),
                    ..Default::default()
                },
            )
            .unwrap();

        let (srv, cli) = duplex(8192);
        let (r, w) = tokio::io::split(srv);
        let (cli_r, _cli_w) = tokio::io::split(cli);
        let mut lines = BufReader::new(cli_r);
        let h = tokio::spawn(handle_worker(
            r,
            w,
            peer,
            Arc::clone(&state),
            test_worker_hello("w-legacy", "n-leg", Some(&tok.secret)),
        ));
        let line = read_line_capped(&mut lines, 16 * 1024)
            .await
            .unwrap()
            .unwrap();
        let welcome: Welcome = serde_json::from_str(line.trim()).unwrap();
        assert!(!welcome.ok);
        assert_eq!(welcome.error.as_deref(), Some("unauthorized"));
        h.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn g13_rotate_while_pending_keeps_key_and_returns_pending_approval() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let core = state.admin_core();
        let peer: SocketAddr = "127.0.0.1:50611".parse().unwrap();
        let act = core
            .create_activation_token(
                "pend-box",
                ActivationTokenOpts {
                    ttl_secs: Some(600),
                    max_uses: Some(1),
                    require_approval: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        let (pkcs8, pubkey) = identity::generate_ed25519_keypair().unwrap();
        let pkcs8_b64 = b64_encode(&pkcs8);
        let pub_b64 = b64_encode(&pubkey);
        let mut hello = test_worker_hello("temp", "n-pa", Some(&act.secret));
        hello.auth_mode = Some(WORKER_AUTH_ACTIVATE.to_string());
        hello.pubkey = Some(pub_b64.clone());
        let (w0, _) = run_ed25519_handshake(
            Arc::clone(&state),
            peer,
            hello,
            Some("__activate__"),
            &pkcs8_b64,
            false,
        )
        .await;
        assert!(!w0.ok);
        assert_eq!(w0.error.as_deref(), Some("pending_approval"));
        let wid = core.list_workers().pop().unwrap().id;
        assert!(!state.inventory.get(&wid).unwrap().approved);

        let (_pkcs8_2, pub_2) = identity::generate_ed25519_keypair().unwrap();
        let mut rot = test_worker_hello(&wid, "n-pr", None);
        rot.auth_mode = Some(WORKER_AUTH_ROTATE.to_string());
        rot.pubkey = Some(pub_b64.clone());
        rot.new_pubkey = Some(b64_encode(&pub_2));
        let (w_rot, _) =
            run_ed25519_handshake(Arc::clone(&state), peer, rot, None, &pkcs8_b64, false).await;
        assert!(!w_rot.ok);
        assert_eq!(w_rot.error.as_deref(), Some("pending_approval"));
        assert_eq!(
            state
                .inventory
                .get(&wid)
                .unwrap()
                .identity_pubkey
                .as_deref(),
            Some(pub_b64.as_str())
        );
    }
}
