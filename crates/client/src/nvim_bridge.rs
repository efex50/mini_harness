//! NDJSON JSON-RPC 2.0 bridge between the embedded Neovim runtime and the harness client.
//!
//! One [`UiActor`] task solely owns [`AppState`]. A stdin reader task, background tasks
//! (ACP session, fleet) and the actor talk over channels; only the writer task writes to
//! stdout. The actor never awaits network I/O.
//!
//! Two protocols share the actor: the legacy `ui/action` single session, and the multi-tab
//! methods where every tab owns a [`ReplCore`] and this module carries out its effects.
#![deny(clippy::print_stdout, clippy::print_stderr)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use clap::Parser;
use harness_core::fleet::redact::redact_secrets;
use harness_core::inbox::{AgentInbox, InboxKind, InboxMessage, format_merged_prompt};
use harness_core::net_policy::NetPolicy;
use harness_diag::{CaptureHandle, Diag, LogStore};
use repl_core::{
    ApprovalDecision, ApprovalView, BlockId, BlockKind, Catalog, CatalogItem, ConfinedPath,
    CoreInput, CoreState, Effect, EventRecorder, FinishStatus, LockError, NoticeLevel,
    PathConfiner, ReplCommand, ReplCore, ReplEvent, SessionEvent, SessionLock, StatusSnapshot,
    TranscriptBlock, TranscriptOp, UiIntent, export_cast, read_recording, sha256_hex,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::acp::AcpSession;
use crate::acp::callbacks::{HarnessEvent, PendingPermission, PermissionDecision};
use crate::admin_http::{
    AdminAccountUsage, AdminApproval, AdminAuditRecord, AdminConnection, AdminHttpClient,
    AdminMainConfig, AdminPairing, AdminRecording, AdminSchedule, AdminToken, AdminWorker,
    CreateTokenRequest, validate_safe_id,
};
use crate::cast_player::{CastFrame, CastPlayer, encode_base64};
use crate::config::{BackendPreset, HarnessConfig, PermissionMode, parse_backend_name};
use crate::debug_cmd::{ConsoleThreshold, DebugCommand};
use crate::escalation::local_escalation_context;
use crate::fleet::ctl::{
    FleetClientTarget, FleetListSnapshot, OutputFormat, fetch_fleet_list,
    resolve_fleet_client_target, run_fleet_exec,
};
use crate::fleet::profiles::{default_profiles_path, load_profiles};
use crate::fleet::proto::{b64_decode, random_hex_secure, validate_worker_id};
use crate::history::{HistoryEntry, HistoryStore, SessionSummary};
use crate::log_forwarder::{LogForwarder, LogSubscription};
use crate::pty_relay::{PtyEvent, PtyRelay};
use crate::session::{
    SessionSwitcher, compact_active_session, compact_preview, resolve_allowed_tools,
    resolve_session_target, try_native_compact,
};
use crate::settings::{
    HarnessSettings, apply_compact_setting, apply_replay_setting, apply_role_command,
    apply_subagent_setting, default_settings_path, format_advisor_model_setting,
    format_compact_model_setting, format_roles_setting, load_settings_from, parse_model_spec,
    save_settings_to,
};
use crate::tls::TlsClientOptions;
use crate::tools::ls::{LsArgs, run_ls};
use crate::tools::read::{ReadArgs, run_read};
use crate::tools::subagent::{SubagentArgs, run_subagent};
use crate::tools::subagent_broker::with_escalation_context;
use crate::tools::{Toolset, WorkspaceGuard};

mod orchestrator;

pub const PROTOCOL_VERSION: u64 = 1;
pub const MAX_LINE_BYTES: usize = 1024 * 1024;
pub const APPROVAL_TTL: Duration = Duration::from_secs(600);
/// The UI addresses the single active session by this stable alias; the ACP session id
/// behind it is not known until the agent has connected.
pub const UI_SESSION_ID: &str = "s1";

pub const ERR_PARSE: i64 = -32700;
pub const ERR_INVALID_REQUEST: i64 = -32600;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_STALE_APPROVAL: i64 = -32001;
pub const ERR_DENIED: i64 = -32002;
/// The decision does not match the diff that is pending; the request stays open.
pub const ERR_STALE_HASH: i64 = -32003;
/// `settings/update` was based on an older `settings.json`.
pub const ERR_STALE_REV: i64 = -32004;
pub const DEFAULT_TAB: &str = "t1";

const MAX_TABS: usize = 16;
const MAX_TAB_HISTORY: usize = 2000;
const DEFAULT_LOG_SNAPSHOT: usize = 1000;
/// Ids of blocks and pickers made by the bridge itself, clear of the core's counters. Kept
/// small enough that Lua formats them without exponent notation.
const LOCAL_ID_BASE: u64 = 1_000_000_000;
const MAX_LOCAL_BLOCKS: usize = 500;
const MAX_REPLAY_TURNS: usize = 200;
const MAX_OUTPUT_BYTES: usize = 128 * 1024;
const DEFAULT_SESSION_LIMIT: usize = 50;
const MAX_SESSION_LIMIT: usize = 200;
/// Background quota polling cadence (admin connected only). The server caches for 60 s too.
const QUOTA_POLL_INTERVAL: Duration = Duration::from_secs(120);
const TAB_METHODS: [&str; 58] = [
    "settings/get",
    "settings/update",
    "accounts/usage",
    "sessions/list",
    "sessions/preview",
    "sessions/resume",
    "tab/open",
    "tab/close",
    "tab/focus",
    "repl/submit",
    "repl/steer",
    "repl/queue_send_now",
    "repl/queue_drop",
    "repl/queue_clear",
    "repl/cancel",
    "repl/complete",
    "approval/decide",
    "ui/pick_result",
    "view/resync",
    "log/subscribe",
    "log/unsubscribe",
    "log/resync",
    "log/clear",
    "log/export",
    "log/get",
    "panel/action",
    "ui/action",
    "cast/open",
    "cast/ctl",
    "cast/close",
    "shell/open",
    "shell/input",
    "shell/resize",
    "shell/close",
    "admin/workers_refresh",
    "admin/worker_control",
    "admin/approval_decide",
    "admin/recording_open",
    "admin/tokens_list",
    "admin/token_create",
    "admin/token_action",
    "admin/provision_list",
    "admin/provision_approve",
    "admin/provision_deny",
    "admin/provision_claim",
    "design/start",
    "design/reply",
    "admin/connections_list",
    "admin/connection_disconnect",
    "admin/audit_query",
    "admin/accounts_usage",
    "admin/pairings_list",
    "admin/pairing_approve",
    "admin/pairing_deny",
    "admin/main_config",
    "admin/main_mode_set",
    "admin/schedules_list",
    "admin/schedule_cancel",
];

const MAX_PROMPT_BYTES: usize = 64 * 1024;
/// Maximum queued prompts (session inbox + pending bridge queue) per tab.
const MAX_PENDING_QUEUE: usize = 32;
/// Synthetic queue ids used by the UI to address bridge-local and inbox items.
const INBOX_QUEUE_ID_BASE: u64 = 1_000_000_000_000;
const PENDING_QUEUE_ID_BASE: u64 = 2_000_000_000_000;
const MAX_REASON_BYTES: usize = 1024;
const MAX_DIFF_BYTES: usize = 512 * 1024;
const MAX_APPROVALS: usize = 64;
const MAX_LOG_LINES: usize = 500;
const MAX_CHAT_ENTRIES: usize = 1000;
const CHANNEL_CAPACITY: usize = 256;
const OUTBOX_PATCH_LIMIT: usize = 32;
const OUTBOX_TOAST_LIMIT: usize = 64;
const FLUSH_INTERVAL: Duration = Duration::from_millis(30);
const FLEET_TIMEOUT: Duration = Duration::from_secs(10);
const FLEET_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_CASTS: usize = 8;
const MAX_CAST_MARKERS: usize = 1000;
const CAST_TICK_INTERVAL: Duration = Duration::from_millis(30);
const CAST_HUD_INTERVAL: Duration = Duration::from_millis(250);
const MAX_SHELLS: usize = 8;
const MAX_SHELL_INPUT_BYTES: usize = 64 * 1024;
const SHELL_INPUT_QUEUE: usize = 64;
const SHELL_CHUNK_BYTES: usize = 64 * 1024;
const SHELL_POLL_INTERVAL: Duration = Duration::from_millis(10);

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApproveScope {
    Once,
    Session,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerOp {
    Pause,
    Resume,
    Drain,
    Restart,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(
    tag = "action",
    content = "args",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum UiAction {
    SendPrompt {
        session_id: String,
        text: String,
    },
    Cancel {
        session_id: String,
    },
    Approve {
        approval_id: String,
        scope: ApproveScope,
    },
    Reject {
        approval_id: String,
        #[serde(default)]
        reason: Option<String>,
    },
    SwitchModel {
        session_id: String,
        model: String,
    },
    SwitchMode {
        session_id: String,
        mode: String,
    },
    WorkerControl {
        worker_id: String,
        op: WorkerOp,
    },
    OpenShell {
        worker_id: String,
    },
    TogglePanel {
        panel: String,
    },
    Refresh {
        #[serde(default)]
        panel: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Panel {
    Chat,
    Workers,
    Approvals,
    Settings,
    Logs,
}

impl Panel {
    const ALL: [Panel; 5] = [
        Panel::Chat,
        Panel::Workers,
        Panel::Approvals,
        Panel::Settings,
        Panel::Logs,
    ];

    fn name(self) -> &'static str {
        match self {
            Panel::Chat => "chat",
            Panel::Workers => "workers",
            Panel::Approvals => "approvals",
            Panel::Settings => "settings",
            Panel::Logs => "logs",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == raw)
    }
}

type RpcError = (i64, String);

fn invalid_params(msg: impl Into<String>) -> RpcError {
    (ERR_INVALID_PARAMS, msg.into())
}

// ---------------------------------------------------------------------------
// Inbound messages
// ---------------------------------------------------------------------------

/// Old/new content shown for a pending approval.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffData {
    pub path: String,
    pub filetype: String,
    pub old: String,
    pub new: String,
}

pub enum Event {
    SessionReady(Arc<AcpSession>),
    SessionFailed(String),
    Harness(HarnessEvent),
    Permission {
        pending: PendingPermission,
        diff: DiffData,
    },
    PromptDone(Result<String, String>),
    ModelSwitched(Result<String, String>),
    Workers(Result<FleetListSnapshot, String>),
    Settings {
        data: Box<HarnessSettings>,
        show_thoughts: Option<bool>,
        lines: Vec<String>,
    },
    AdminWorkers(Result<Vec<AdminWorker>, String>),
    AdminApprovals(Result<Vec<AdminApproval>, String>),
    AdminRecordings(Result<Vec<AdminRecording>, String>),
    AdminTokens(Result<Vec<AdminToken>, String>),
    AdminConnections(Result<Vec<AdminConnection>, String>),
    AdminAudit(Result<Vec<AdminAuditRecord>, String>),
    AdminAccounts(Result<Vec<AdminAccountUsage>, String>),
    AdminPairings(Result<Vec<AdminPairing>, String>),
    AdminMainConfig(Result<AdminMainConfig, String>),
    AdminSchedules(Result<Vec<AdminSchedule>, String>),
    AdminActionDone {
        tab: String,
        label: String,
        refresh_panel: Option<&'static str>,
        result: Result<String, String>,
        /// Created token plaintext delivered once to an ephemeral Lua float (never logged).
        token_created: Option<(String, String, String, String)>,
    },
    AdminRecordingFetched {
        tab: String,
        id: String,
        result: Result<Vec<u8>, String>,
    },
    /// The install command goes only to an ephemeral Lua float (never logged or recorded).
    ProvisionClaimed {
        tab: String,
        id: String,
        result: Result<crate::admin_http::ProvisionClaimResult, String>,
    },
    /// A finished `accounts/usage` refresh; `request` is the JSON-RPC id to answer.
    AccountsUsage {
        request: Option<Value>,
        accounts: Vec<accounts::PickerAccount>,
    },
    /// Background work belonging to one tab.
    Tab {
        tab: String,
        event: TabEvent,
    },
}

/// Session facts gathered off the actor.
#[derive(Debug, Clone, Default)]
pub struct SessionInfo {
    pub backend: String,
    pub session_id: String,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub models: Vec<String>,
    pub reasoning_levels: Vec<String>,
    pub usage: Vec<String>,
}

pub enum TabEvent {
    Ready(Arc<AcpSession>, SessionInfo),
    Failed(String),
    Harness(HarnessEvent),
    Permission {
        pending: PendingPermission,
        diff: DiffData,
    },
    PromptDone {
        turn: u64,
        result: Result<String, String>,
    },
    Info(Result<SessionInfo, String>),
    Timer(u64),
    MainReady {
        client: crate::main_client::MainClient,
        history: Vec<crate::main_client::MainEvent>,
        approvals: Vec<crate::main_client::MainApproval>,
    },
    Main(crate::main_client::MainEvent),
    MainClosed,
    Design {
        id: String,
        update: crate::design::DesignUpdate,
    },
    /// Result of a background command (`/subagent`, `/diff`).
    Output {
        label: String,
        lang: &'static str,
        result: Result<String, String>,
    },
    /// `/compact` finished; `generation` detects a session replaced meanwhile.
    Compacted {
        generation: u64,
        result: Result<Option<Box<Compacted>>, String>,
        done_tx: mpsc::UnboundedSender<(u64, Result<String, String>)>,
    },
}

/// The fresh session produced by a summarizing `/compact`.
pub struct Compacted {
    session: Arc<AcpSession>,
    info: SessionInfo,
    turn_count: usize,
    summarizer: String,
    summary: String,
}

pub enum Inbound {
    Line(Vec<u8>),
    Oversized,
    Eof,
    Event(Box<Event>),
}

impl Inbound {
    pub fn event(event: Event) -> Self {
        Inbound::Event(Box::new(event))
    }
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// How to open the ACP session (local agent process, or remote bridge server).
#[derive(Clone)]
pub struct SessionSpec {
    pub config: HarnessConfig,
    pub guard: WorkspaceGuard,
    pub remote_addr: Option<String>,
    pub remote_token: Option<String>,
    pub remote_tls: Option<TlsClientOptions>,
    pub remote_backend_override: Option<BackendPreset>,
}

#[derive(Clone)]
pub struct BridgeConfig {
    pub harness_bin: String,
    /// `None` runs the bridge without an agent session.
    pub session: Option<SessionSpec>,
    /// `None` disables the fleet panel.
    pub fleet: Option<FleetClientTarget>,
    /// `None` disables the Admin HTTP API panels & actions.
    pub admin: Option<Arc<AdminHttpClient>>,
    pub allow_auto_all: bool,
    pub approval_ttl: Duration,
    /// `None` disables the `log/*` methods.
    pub logs: Option<LogStore>,
    /// Holds `recordings/` and `cache/casts/`; normally `~/.mini_harness`.
    pub data_dir: Option<PathBuf>,
    /// Overrides the default conversation history directory.
    pub history_dir: Option<PathBuf>,
    /// Overrides the default `settings.json` edited by `/role`.
    pub settings_path: Option<PathBuf>,
    /// Overrides the account registry read by the picker; `None` uses the default.
    pub accounts_dir: Option<PathBuf>,
    /// Lets `/debug level` change what `logs` captures.
    pub capture: Option<CaptureHandle>,
    /// Makes the first tab a Path 1 `main` tab attached to this server.
    pub main: Option<crate::main_client::MainTarget>,
    /// The screen is being recorded, so one-time secrets must not be shown.
    pub screen_recorded: bool,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            harness_bin: current_exe_string(),
            session: None,
            fleet: None,
            admin: None,
            allow_auto_all: true,
            approval_ttl: APPROVAL_TTL,
            logs: None,
            data_dir: std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".mini_harness")),
            history_dir: None,
            settings_path: None,
            accounts_dir: None,
            capture: None,
            main: None,
            screen_recorded: false,
        }
    }
}

fn current_exe_string() -> String {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatKind {
    User,
    Assistant,
    Thought,
    Tool,
    Info,
    Error,
}

struct ChatEntry {
    kind: ChatKind,
    id: String,
    text: String,
    status: String,
}

struct Approval {
    id: String,
    tool_call_id: String,
    title: String,
    kind: Option<String>,
    diff: DiffData,
    pending: PendingPermission,
    expires: Instant,
}

#[derive(Clone, PartialEq, Eq)]
struct RenderLine {
    text: String,
    hl: Option<&'static str>,
}

#[derive(Default)]
struct PanelState {
    rev: u64,
    sent: Vec<RenderLine>,
    dirty: bool,
    full: bool,
}

struct TabApproval {
    view: ApprovalView,
    diff: DiffData,
    pending: PendingPermission,
    expires: Instant,
}

/// One Neovim tabpage: its REPL core and the session behind it.
struct TabState {
    core: ReplCore,
    lock: Option<SessionLock>,
    session: Option<Arc<AcpSession>>,
    /// Last status reported by the core.
    status: StatusSnapshot,
    /// Revision of the transcript patches sent for this tab.
    rev: u64,
    spec: Option<SessionSpec>,
    profile: Option<String>,
    permission: PermissionMode,
    show_thoughts: bool,
    info: SessionInfo,
    connecting: bool,
    /// Ordinal of the latest `SendPrompt`, as the core counts turns.
    turn: u64,
    turn_started_at: Option<Instant>,
    /// Prompt queued while the tab is connecting, compacting or busy without a session inbox.
    pending_queue: VecDeque<String>,
    /// Session inbox shared with every AcpSession opened for this tab.
    inbox: Arc<AgentInbox>,
    /// Last queue length reported in status/update, to notice auto-drain changes.
    last_queue_len: usize,
    done_tx: Option<mpsc::UnboundedSender<(u64, Result<String, String>)>>,
    tasks: Vec<JoinHandle<()>>,
    approvals: BTreeMap<u64, TabApproval>,
    next_approval: u64,
    pick: Option<u64>,
    /// Account picked per account family (`claude`, `agy`); absent means auto. Not persisted.
    account_override: HashMap<String, accounts::AccountChoice>,
    history: Vec<String>,
    /// The command word as typed; the core folds `/resume` and `/sessions` into `/session`.
    slash_alias: Option<String>,
    /// Picker opened by the bridge for sessions; the core does not know about it.
    session_pick: Option<u64>,
    /// Blocks added by the bridge, each with the id of the core block it follows.
    local_blocks: Vec<(Option<u64>, TranscriptBlock)>,
    next_local: u64,
    /// Bumped whenever the session is replaced, to drop stale background results.
    generation: u64,
    compacting: bool,
    recorder: Option<TabRecorder>,
    /// Set for the Path 1 `main` tab, which has no local ACP session.
    main: Option<orchestrator::MainTab>,
    /// Live activity state collapsed from ACP tool/plan events for Neovim's activity indicator.
    activity_tool: Option<String>,
    activity_plan: Option<String>,
    last_activity_emit: Option<Instant>,
}

struct TabRecorder {
    recorder: EventRecorder<std::io::BufWriter<std::fs::File>>,
    path: PathBuf,
}

/// One open recording, driven by the actor's playback tick.
struct CastPlayerEntry {
    player: CastPlayer,
    tab: Option<String>,
    /// Opening order; requests without an `id` address the newest player.
    serial: u64,
    last_tick: Instant,
    last_hud: Instant,
}

/// One interactive PTY shell. Dropping the entry kills its process group.
struct ShellEntry {
    relay: Arc<PtyRelay>,
    /// Feeds the writer thread, so a child that stops reading cannot stall the actor.
    input: std::sync::mpsc::SyncSender<Vec<u8>>,
    tab: String,
    /// Tells apart events of an earlier shell that used the same id.
    serial: u64,
}

impl Drop for ShellEntry {
    fn drop(&mut self) {
        // The writer thread may still hold the relay inside a blocked write.
        self.relay.terminate();
    }
}

struct ShellMessage {
    id: String,
    serial: u64,
    event: PtyEvent,
}

/// Everything the UI shows. Owned exclusively by [`UiActor`].
struct AppState {
    tabs: BTreeMap<String, TabState>,
    designs: BTreeMap<String, orchestrator::DesignRun>,
    active_tab: String,
    next_tab: u64,
    /// The client speaks the multi-tab protocol, so legacy buffer patches are not sent.
    native: bool,
    initialized: bool,
    session: Option<Arc<AcpSession>>,
    connecting: bool,
    busy: bool,
    queued_prompt: Option<String>,
    backend: String,
    model: Option<String>,
    reasoning: Option<String>,
    permission: PermissionMode,
    available_models: Vec<String>,
    usage: Vec<String>,
    chat: Vec<ChatEntry>,
    workers: Option<FleetListSnapshot>,
    workers_error: Option<String>,
    workers_loading: bool,
    admin_workers: Option<Vec<AdminWorker>>,
    admin_workers_error: Option<String>,
    admin_workers_loading: bool,
    admin_approvals: Vec<AdminApproval>,
    admin_approvals_error: Option<String>,
    admin_recordings: Vec<AdminRecording>,
    admin_recordings_error: Option<String>,
    admin_tokens: Vec<AdminToken>,
    admin_tokens_error: Option<String>,
    admin_connections: Vec<AdminConnection>,
    admin_connections_error: Option<String>,
    admin_audit: Vec<AdminAuditRecord>,
    admin_audit_error: Option<String>,
    admin_accounts: Vec<AdminAccountUsage>,
    admin_accounts_error: Option<String>,
    admin_accounts_loading: bool,
    admin_pairings: Vec<AdminPairing>,
    admin_pairings_error: Option<String>,
    admin_main_config: Option<AdminMainConfig>,
    admin_main_config_error: Option<String>,
    admin_schedules: Vec<AdminSchedule>,
    admin_schedules_error: Option<String>,
    /// Plain-text quota digest computed by the bridge (e.g. `C72%·5h A40% DS¥12`).
    quota_summary: String,
    /// `ok` | `warn` | `crit`.
    quota_level: &'static str,
    approvals: Vec<Approval>,
    settings: Vec<String>,
    settings_data: HarnessSettings,
    settings_thoughts: Option<bool>,
    logs: VecDeque<String>,
    panels: HashMap<Panel, PanelState>,
    casts: HashMap<String, CastPlayerEntry>,
    shells: HashMap<String, ShellEntry>,
    /// Source of cast and shell serial numbers.
    next_media: u64,
}

// ---------------------------------------------------------------------------
// Actor
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// The UI closed stdin.
    Eof,
    /// The UI stopped reading (broken pipe).
    WriterClosed,
}

pub struct UiActor {
    cfg: BridgeConfig,
    state: AppState,
    inbound: mpsc::Sender<Inbound>,
    outbox: VecDeque<Value>,
    session_token: String,
    tasks: Vec<JoinHandle<()>>,
    logs: Option<LogForwarder>,
    /// Tab that subscribed to the log stream.
    log_tab: Option<String>,
    shell_tx: mpsc::Sender<ShellMessage>,
    /// Bounded, so a flooding child is slowed down while the UI is behind.
    shell_rx: mpsc::Receiver<ShellMessage>,
}

mod accounts;
mod actor;
mod admin;
mod helpers;
mod media;
mod runtime;
mod settings;
mod slash;
mod state;
mod tab_methods;
mod tab_session;
mod tab_view;
#[cfg(test)]
mod tests;

use actor::*;
use admin::{accounts_data, compute_quota_summary};
use helpers::*;
use state::*;

pub use helpers::build_diff;
pub use runtime::{BridgeArgs, BridgeHandle, SCREEN_RECORDED_ENV, run_from_args, start};
