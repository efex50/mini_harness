use super::*;

/// Policy governing tool exposure and secret isolation for an [`AdminAgent`] instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminToolPolicy {
    pub enable_ask_human: bool,
    pub seed_autoapprove_setting: bool,
    pub source_tag: &'static str,
    /// The Main Agent tool set: `admin_tokens list` only, plus the orchestration tools.
    pub main_tools: bool,
}

impl Default for AdminToolPolicy {
    fn default() -> Self {
        Self {
            enable_ask_human: false,
            seed_autoapprove_setting: true,
            source_tag: "web",
            main_tools: false,
        }
    }
}

impl AdminToolPolicy {
    /// Strict policy for isolated Telegram agent sessions:
    /// `ask_human` enabled, never mutates global autoapprove setting.
    pub fn telegram() -> Self {
        Self {
            enable_ask_human: true,
            seed_autoapprove_setting: false,
            source_tag: "telegram",
            main_tools: false,
        }
    }

    /// Policy of the [`crate::main_agent::MainAgentHub`] agent.
    pub fn main() -> Self {
        Self {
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

pub(super) struct ApprovalDecision {
    pub(super) allowed: bool,
    pub(super) by: String,
    pub(super) source: String,
}

pub(super) struct PendingApprovalEntry {
    pub(super) view: PendingApprovalView,
    pub(super) reply: oneshot::Sender<ApprovalDecision>,
}

pub(super) struct StatusState {
    pub(super) backend: BackendPreset,
    pub(super) models: SessionModels,
}

pub(super) struct ActiveAdminSession {
    pub(super) rpc: RpcClient,
    pub(super) session_id: String,
    pub(super) backend: BackendPreset,
    pub(super) account_name: Option<String>,
    /// `session_epoch` captured when this session's MCP bridge was spawned. Tool calls arriving
    /// through that bridge carry it, so a bridge outliving a reset/recycle/discard can never
    /// authorize anything against a newer session.
    pub(super) bridge_epoch: u64,
    pub(super) _account_lease: Option<harness_agent::accounts::AccountLease>,
    pub(super) first_turn: AtomicBool,
    pub(super) child: Option<Child>,
    pub(super) tasks: Vec<JoinHandle<()>>,
    pub(super) _conn_guard: ConnGuard,
    /// `agentCapabilities.promptCapabilities` from `initialize`.
    pub(super) prompt_capabilities: Value,
    /// Last lines the agent process wrote to stderr (untrusted, unredacted).
    pub(super) stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

impl ActiveAdminSession {
    pub(super) async fn shutdown(mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

/// Server Main Agent (Admin API / Telegram) managing tokens, live connections, and fleet orchestration
/// via an authenticated loopback MCP bridge with built-in tool blocking.
pub struct AdminAgent {
    pub(super) admin: AdminCore,
    pub(super) cfg: AdminAgentConfig,
    pub(super) internal_ctl_token: Mutex<Option<String>>,
    pub(super) events_buf: Mutex<VecDeque<AdminAgentEvent>>,
    pub(super) next_event_id: AtomicU64,
    pub(super) events_tx: broadcast::Sender<AdminAgentEvent>,
    pub(super) admin_events_tx: broadcast::Sender<AdminAgentEvent>,
    pub(super) pending_approvals: Mutex<HashMap<String, PendingApprovalEntry>>,
    /// Principal that submitted the prompt of the active turn. Set only after any session
    /// switch/reset of that prompt completed; cleared on reset and when the turn ends. `None`
    /// means "no provenance": nothing may derive worker authority from it.
    pub(super) active_principal: Mutex<Option<AdminPrincipal>>,
    pub(super) next_approval_id: AtomicU64,
    pub(super) session: tokio::sync::Mutex<Option<ActiveAdminSession>>,
    pub(super) status_state: Mutex<StatusState>,
    pub(super) busy: AtomicBool,
    pub(super) active_turn_abort: Mutex<Option<AbortHandle>>,
    pub(super) turn_generation: AtomicU64,
    pub(super) current_turn: AtomicU64,
    pub(super) turn_started_at_ms: AtomicU64,
    pub(super) main_hub: OnceLock<Weak<MainAgentHub>>,
    /// Extra ACP content blocks for the next turn.
    pub(super) attachments: Mutex<Vec<Value>>,
    pub(super) recovery: Mutex<RecoveryBreaker>,
    /// Bumped whenever the ACP session is dropped; approvals never cross it.
    pub(super) session_epoch: AtomicU64,
    /// Set by `cancel`, cleared when a turn is admitted.
    pub(super) cancel_requested: AtomicBool,
    /// Suppresses historical `session/update` replay while `session/load` is in flight.
    pub(super) suppress_replay: AtomicBool,
    /// Shared per-agent inbox (queued + steer messages).
    pub(super) inbox: Arc<harness_core::inbox::AgentInbox>,
}
