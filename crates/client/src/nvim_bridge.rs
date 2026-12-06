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
use crate::cast_player::{CastFrame, CastPlayer, encode_base64};
use crate::config::{BackendPreset, HarnessConfig, PermissionMode, parse_backend_name};
use crate::debug_cmd::{ConsoleThreshold, DebugCommand};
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
    apply_role_command, default_settings_path, format_roles_setting, load_settings,
    load_settings_from, save_settings_to,
};
use crate::tls::TlsClientOptions;
use crate::tools::{Toolset, WorkspaceGuard};
use crate::tools::ls::{LsArgs, run_ls};
use crate::tools::read::{ReadArgs, run_read};
use crate::tools::subagent::{SubagentArgs, run_subagent};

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
const TAB_METHODS: [&str; 27] = [
    "sessions/list",
    "sessions/preview",
    "sessions/resume",
    "tab/open",
    "tab/close",
    "tab/focus",
    "repl/submit",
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
];

const MAX_PROMPT_BYTES: usize = 64 * 1024;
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
    Settings(Vec<String>),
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
    /// Lets `/debug level` change what `logs` captures.
    pub capture: Option<CaptureHandle>,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            harness_bin: current_exe_string(),
            session: None,
            fleet: None,
            allow_auto_all: true,
            approval_ttl: APPROVAL_TTL,
            logs: None,
            data_dir: std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".mini_harness")),
            history_dir: None,
            settings_path: None,
            capture: None,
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
    pending_prompt: Option<String>,
    done_tx: Option<mpsc::UnboundedSender<(u64, Result<String, String>)>>,
    tasks: Vec<JoinHandle<()>>,
    approvals: BTreeMap<u64, TabApproval>,
    next_approval: u64,
    pick: Option<u64>,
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
}

struct TabRecorder {
    recorder: EventRecorder<std::io::BufWriter<std::fs::File>>,
    path: PathBuf,
}

impl TabState {
    fn new(spec: Option<SessionSpec>, profile: Option<String>) -> Self {
        let config = spec.as_ref().map(|s| &s.config);
        let mut tab = Self {
            core: ReplCore::new(),
            lock: None,
            session: None,
            status: StatusSnapshot::default(),
            rev: 0,
            profile,
            permission: config.map_or(PermissionMode::AutoRead, |c| c.permission),
            show_thoughts: config.is_some_and(|c| c.show_thoughts),
            info: SessionInfo {
                backend: config.map(|c| c.backend.to_string()).unwrap_or_default(),
                model: config.and_then(|c| c.model.clone()),
                reasoning: config.and_then(|c| c.reasoning.clone()),
                ..SessionInfo::default()
            },
            connecting: false,
            turn: 0,
            turn_started_at: None,
            pending_prompt: None,
            done_tx: None,
            tasks: Vec::new(),
            approvals: BTreeMap::new(),
            next_approval: 0,
            pick: None,
            history: Vec::new(),
            slash_alias: None,
            session_pick: None,
            local_blocks: Vec::new(),
            next_local: 0,
            generation: 0,
            compacting: false,
            recorder: None,
            spec,
        };
        // Nobody is listening yet; the effects are re-derived from the core on demand.
        let status = tab.status_input();
        tab.core
            .handle(CoreInput::Cmd(ReplCommand::SetStatus(status.clone())));
        tab.status = status;
        let catalog = tab.catalog_input();
        tab.core
            .handle(CoreInput::Cmd(ReplCommand::UpdateCatalog(catalog)));
        tab
    }

    fn status_input(&self) -> StatusSnapshot {
        StatusSnapshot {
            backend: self.info.backend.clone(),
            model: self.info.model.clone(),
            reasoning: self.info.reasoning.clone(),
            mode: Some(self.permission),
            session_id: (!self.info.session_id.is_empty()).then(|| self.info.session_id.clone()),
            busy: self.status.busy,
            queued: self.status.queued,
        }
    }

    fn catalog_input(&self) -> Catalog {
        let items = |values: &[&str]| -> Vec<CatalogItem> {
            values.iter().map(|v| CatalogItem::new(*v, "")).collect()
        };
        let owned = |values: &[String]| -> Vec<CatalogItem> {
            values
                .iter()
                .map(|v| CatalogItem::new(v.clone(), ""))
                .collect()
        };
        let backends = [
            BackendPreset::Agy,
            BackendPreset::Claude,
            BackendPreset::OpenCode,
        ]
        .into_iter()
        .filter_map(crate::backends::provider_for)
        .map(|p| CatalogItem::new(p.id(), p.display_name()))
        .collect();
        let models = if self.info.models.is_empty() {
            crate::backends::provider_for(
                parse_backend_name(&self.info.backend).unwrap_or(BackendPreset::Agy),
            )
            .map(|p| {
                p.default_models()
                    .iter()
                    .map(|m| CatalogItem::new(m.id, m.description))
                    .collect()
            })
            .unwrap_or_default()
        } else {
            owned(&self.info.models)
        };
        Catalog {
            backends,
            models,
            reasoning: owned(&self.info.reasoning_levels),
            modes: items(&["auto-read", "plan", "ask", "auto-all"]),
            ..Catalog::default()
        }
    }

    fn server(&self) -> Option<&str> {
        self.spec.as_ref().and_then(|s| s.remote_addr.as_deref())
    }

    fn status_json(&self) -> Value {
        let s = &self.status;
        json!({
            "backend": s.backend,
            "model": s.model,
            "reasoning": s.reasoning,
            "mode": s.mode.map(|m| m.to_string()),
            "session_id": s.session_id,
            "busy": s.busy,
            "connecting": self.connecting,
            "queued": s.queued,
            "server": self.server(),
            "profile": self.profile,
        })
    }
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
    approvals: Vec<Approval>,
    settings: Vec<String>,
    logs: VecDeque<String>,
    panels: HashMap<Panel, PanelState>,
    casts: HashMap<String, CastPlayerEntry>,
    shells: HashMap<String, ShellEntry>,
    /// Source of cast and shell serial numbers.
    next_media: u64,
}

impl AppState {
    fn new(cfg: &BridgeConfig) -> Self {
        let spec = cfg.session.as_ref().map(|s| &s.config);
        let first = TabState::new(cfg.session.clone(), None);
        Self {
            tabs: BTreeMap::from([(DEFAULT_TAB.to_string(), first)]),
            active_tab: DEFAULT_TAB.to_string(),
            next_tab: 2,
            native: false,
            initialized: false,
            session: None,
            connecting: false,
            busy: false,
            queued_prompt: None,
            backend: spec.map(|c| c.backend.to_string()).unwrap_or_default(),
            model: spec.and_then(|c| c.model.clone()),
            reasoning: spec.and_then(|c| c.reasoning.clone()),
            permission: spec.map_or(PermissionMode::AutoRead, |c| c.permission),
            available_models: Vec::new(),
            usage: Vec::new(),
            chat: Vec::new(),
            workers: None,
            workers_error: None,
            workers_loading: false,
            approvals: Vec::new(),
            settings: Vec::new(),
            logs: VecDeque::new(),
            panels: Panel::ALL
                .into_iter()
                .map(|p| (p, PanelState::default()))
                .collect(),
            casts: HashMap::new(),
            shells: HashMap::new(),
            next_media: 0,
        }
    }

    fn dirty(&mut self, panel: Panel) {
        if let Some(p) = self.panels.get_mut(&panel) {
            p.dirty = true;
        }
    }

    fn log(&mut self, msg: impl AsRef<str>) {
        for line in msg.as_ref().lines() {
            if self.logs.len() >= MAX_LOG_LINES {
                self.logs.pop_front();
            }
            self.logs.push_back(line.to_string());
        }
        self.dirty(Panel::Logs);
    }

    fn push_chat(&mut self, kind: ChatKind, id: &str, text: &str, status: &str) {
        if self.chat.len() >= MAX_CHAT_ENTRIES {
            self.chat.drain(..MAX_CHAT_ENTRIES / 4);
        }
        self.chat.push(ChatEntry {
            kind,
            id: id.to_string(),
            text: text.to_string(),
            status: status.to_string(),
        });
        self.dirty(Panel::Chat);
    }

    fn append_stream(&mut self, kind: ChatKind, chunk: &str) {
        match self.chat.last_mut() {
            Some(last) if last.kind == kind => {
                last.text.push_str(chunk);
                self.dirty(Panel::Chat);
            }
            _ => self.push_chat(kind, "", chunk, ""),
        }
    }

    fn update_tool(&mut self, id: &str, title: Option<String>, status: Option<String>) {
        if let Some(entry) = self
            .chat
            .iter_mut()
            .rev()
            .find(|e| e.kind == ChatKind::Tool && e.id == id)
        {
            if let Some(title) = title {
                entry.text = title;
            }
            if let Some(status) = status {
                entry.status = status;
            }
            self.dirty(Panel::Chat);
        }
    }

    fn render(&self, panel: Panel) -> Vec<RenderLine> {
        let mut out = Vec::new();
        let mut line = |text: &str, hl: Option<&'static str>| {
            // `nvim_buf_set_lines` rejects embedded newlines.
            for part in text.split('\n') {
                out.push(RenderLine {
                    text: part.trim_end_matches('\r').replace('\r', " "),
                    hl,
                });
            }
        };
        match panel {
            Panel::Chat => {
                for e in &self.chat {
                    match e.kind {
                        ChatKind::User => {
                            line("● You", Some("MhUser"));
                            line(&e.text, None);
                            line("", None);
                        }
                        ChatKind::Assistant => {
                            line("● Assistant", Some("MhAssistant"));
                            line(&e.text, None);
                            line("", None);
                        }
                        ChatKind::Thought => line(&e.text, Some("MhDim")),
                        ChatKind::Tool => {
                            line(&format!("⚙ {} ({})", e.text, e.status), Some("MhTool"));
                        }
                        ChatKind::Info => line(&e.text, Some("MhDim")),
                        ChatKind::Error => line(&e.text, Some("MhErr")),
                    }
                }
                if self.busy {
                    line("… working", Some("MhDim"));
                }
            }
            Panel::Workers => {
                line(
                    "# workers — t shell · d drain · p pause · r resume · R restart",
                    Some("MhDim"),
                );
                if let Some(err) = &self.workers_error {
                    line(&format!("# {err}"), Some("MhErr"));
                }
                match &self.workers {
                    Some(snap) => {
                        line(
                            &format!("# ACP slots {}/{}", snap.acp_active, snap.acp_max),
                            Some("MhDim"),
                        );
                        for w in &snap.workers {
                            let hl = if w.draining { "MhWarn" } else { "MhOk" };
                            let draining = if w.draining { " draining" } else { "" };
                            line(
                                &format!(
                                    "{}  {}{draining}  {}  {}/{}  tasks={}  [{}]",
                                    w.id,
                                    w.status,
                                    w.hostname,
                                    w.os,
                                    w.arch,
                                    w.active_tasks,
                                    w.tags.join(",")
                                ),
                                Some(hl),
                            );
                        }
                        if snap.workers.is_empty() {
                            line("# no workers connected", Some("MhDim"));
                        }
                    }
                    None if self.workers_loading => line("# loading…", Some("MhDim")),
                    None => {}
                }
            }
            Panel::Approvals => {
                line("# approvals — <CR> opens the diff", Some("MhDim"));
                for a in &self.approvals {
                    let left = a
                        .expires
                        .saturating_duration_since(Instant::now())
                        .as_secs();
                    line(
                        &format!(
                            "{}  {}  [{}]  expires in {}m",
                            a.id,
                            a.title.replace('\n', " "),
                            a.kind.as_deref().unwrap_or("tool"),
                            left.div_ceil(60)
                        ),
                        Some("MhWarn"),
                    );
                }
                if self.approvals.is_empty() {
                    line("# nothing pending", Some("MhDim"));
                }
            }
            Panel::Settings => {
                let or_default = |v: &Option<String>| v.clone().unwrap_or_else(|| "default".into());
                line(&format!("backend:    {}", self.backend), None);
                line(&format!("model:      {}", or_default(&self.model)), None);
                line(
                    &format!("reasoning:  {}", or_default(&self.reasoning)),
                    None,
                );
                line(&format!("permission: {}", self.permission), None);
                line("", None);
                line("# available models", Some("MhDim"));
                for m in &self.available_models {
                    line(m, None);
                }
                line("", None);
                line("# usage", Some("MhDim"));
                for u in &self.usage {
                    line(u, None);
                }
                line("", None);
                line("# settings.json", Some("MhDim"));
                for s in &self.settings {
                    line(s, None);
                }
            }
            Panel::Logs => {
                for l in &self.logs {
                    line(l, None);
                }
            }
        }
        out
    }

    /// Builds the next `view/patch` for `panel`, or `None` when nothing changed.
    fn patch(&mut self, panel: Panel) -> Option<Value> {
        let lines = self.render(panel);
        let state = self.panels.get_mut(&panel)?;
        let full = std::mem::take(&mut state.full) || state.rev == 0;
        state.dirty = false;
        let start = if full {
            0
        } else {
            let common = lines
                .iter()
                .zip(&state.sent)
                .take_while(|(a, b)| a == b)
                .count();
            if common == lines.len() && common == state.sent.len() {
                return None;
            }
            // An empty buffer still holds one blank line, so rewrite from the top.
            if state.sent.is_empty() { 0 } else { common }
        };
        state.rev += 1;
        let marks: Vec<Value> = lines
            .iter()
            .enumerate()
            .skip(start)
            .filter_map(|(i, l)| {
                let hl = l.hl?;
                (!l.text.is_empty()).then(|| {
                    json!({"line": i, "col": 0, "end_line": i, "end_col": l.text.len(), "hl": hl})
                })
            })
            .collect();
        let texts: Vec<&str> = lines[start..].iter().map(|l| l.text.as_str()).collect();
        let params = json!({
            "panel": panel.name(),
            "rev": state.rev,
            "start": start,
            "end": -1,
            "lines": texts,
            // `clear` applies from `start` to the end of the buffer.
            "extmarks": {"clear": true, "marks": marks},
        });
        state.sent = lines;
        Some(notification("view/patch", params))
    }
}

fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

fn error_response(id: Value, (code, message): RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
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

impl UiActor {
    fn new(cfg: BridgeConfig, inbound: mpsc::Sender<Inbound>) -> anyhow::Result<Self> {
        let (shell_tx, shell_rx) = mpsc::channel(CHANNEL_CAPACITY);
        Ok(Self {
            shell_tx,
            shell_rx,
            state: AppState::new(&cfg),
            logs: cfg.logs.clone().map(LogForwarder::new),
            log_tab: None,
            cfg,
            inbound,
            outbox: VecDeque::new(),
            session_token: random_hex_secure(16)?,
            tasks: Vec::new(),
        })
    }

    fn toast(&mut self, level: &str, msg: impl Into<String>) {
        let msg = msg.into();
        self.state.log(format!("[{level}] {msg}"));
        if self.state.initialized && self.outbox.len() < OUTBOX_TOAST_LIMIT {
            self.outbox.push_back(notification(
                "view/toast",
                json!({"level": level, "msg": msg, "timeout_ms": 3000}),
            ));
        }
    }

    fn send_open_diff(&mut self, index: usize) {
        let Some(a) = self.state.approvals.get(index) else {
            return;
        };
        let method = if self.state.native {
            "approval/requested"
        } else {
            "view/open_diff"
        };
        let msg = notification(
            method,
            json!({
                "approval_id": a.id,
                "path": a.diff.path,
                "filetype": a.diff.filetype,
                "old": a.diff.old,
                "new": a.diff.new,
            }),
        );
        self.outbox.push_back(msg);
    }

    fn handle(&mut self, msg: Inbound) {
        match msg {
            Inbound::Line(line) => self.handle_line(&line),
            Inbound::Oversized => self.outbox.push_back(error_response(
                Value::Null,
                (
                    ERR_INVALID_REQUEST,
                    format!("line exceeds {MAX_LINE_BYTES} bytes; send a smaller request"),
                ),
            )),
            Inbound::Event(event) => self.handle_event(*event),
            Inbound::Eof => {}
        }
    }

    fn handle_line(&mut self, line: &[u8]) {
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let value: Value = match serde_json::from_slice(line) {
            Ok(v) => v,
            Err(err) => {
                self.outbox.push_back(error_response(
                    Value::Null,
                    (ERR_PARSE, format!("parse error: {err}")),
                ));
                return;
            }
        };
        let id = value.get("id").cloned();
        let valid_id = id
            .as_ref()
            .is_none_or(|i| i.is_string() || i.is_number() || i.is_null());
        let method = value.get("method").and_then(Value::as_str);
        let (Some("2.0"), Some(method), true) = (
            value.get("jsonrpc").and_then(Value::as_str),
            method,
            valid_id,
        ) else {
            self.outbox.push_back(error_response(
                Value::Null,
                (ERR_INVALID_REQUEST, "not a JSON-RPC 2.0 request".into()),
            ));
            return;
        };
        let params = value.get("params").cloned().unwrap_or_else(|| json!({}));
        let mark = self.outbox.len();
        let result = match method {
            "ui/init" => self.ui_init(&params),
            known if TAB_METHODS.contains(&known) && !self.state.initialized => {
                Err((ERR_INVALID_REQUEST, "call ui/init first".into()))
            }
            "ui/action" => parse_action(params).and_then(|a| self.action(a)),
            other => self.tab_method(other, &params),
        };
        // JSON-RPC notifications get no response.
        let Some(id) = id else {
            if let Err((_, msg)) = result {
                self.state.log(format!("notification failed: {msg}"));
            }
            return;
        };
        let response = match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(err) => error_response(id, err),
        };
        // The response must precede any notification the request produced.
        let pos = match method {
            "ui/init" => 0,
            // The client must learn the new id before notifications that carry it.
            "tab/open" | "cast/open" | "shell/open" | "sessions/resume" => {
                mark.min(self.outbox.len())
            }
            _ => self.outbox.len(),
        };
        self.outbox.insert(pos, response);
    }

    fn ui_init(&mut self, params: &Value) -> Result<Value, RpcError> {
        if params.get("protocol").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
            return Err(invalid_params(format!(
                "unsupported protocol; this bridge speaks {PROTOCOL_VERSION} (restart `ui` so the runtime matches the binary)"
            )));
        }
        self.state.initialized = true;
        self.state.native = params.get("nvim_version").is_some() || params.get("panels").is_some();
        // Drop notifications queued for a previous view; everything is resent.
        self.outbox
            .retain(|m| m.get("method").is_none_or(|v| v == "view/toast"));
        for p in self.state.panels.values_mut() {
            p.full = true;
            p.dirty = true;
        }
        for i in 0..self.state.approvals.len() {
            self.send_open_diff(i);
        }
        if self.state.native {
            let ids: Vec<String> = self.state.tabs.keys().cloned().collect();
            for id in &ids {
                self.announce_tab(id);
            }
            for panel in ["servers", "recordings", "debug"] {
                self.push_panel(panel);
            }
            let active = self.state.active_tab.clone();
            self.connect_tab(&active);
        } else {
            self.connect_session();
        }
        let panels: serde_json::Map<String, Value> = Panel::ALL
            .into_iter()
            .map(|p| {
                let rev = self.state.panels.get(&p).map_or(0, |s| s.rev);
                (p.name().to_string(), json!({ "rev": rev }))
            })
            .collect();
        Ok(json!({
            "protocol": PROTOCOL_VERSION,
            "session_token": self.session_token,
            "session_id": UI_SESSION_ID,
            "harness_bin": self.cfg.harness_bin,
            "panels": panels,
            "tab": self.state.active_tab,
            "workspace_root": self.cfg.session.as_ref().map(|s| s.guard.root().display().to_string()),
        }))
    }

    fn check_session_id(session_id: &str) -> Result<(), RpcError> {
        if session_id == UI_SESSION_ID {
            Ok(())
        } else {
            Err(invalid_params(format!(
                "unknown session_id; use `{UI_SESSION_ID}` from ui/init"
            )))
        }
    }

    fn action(&mut self, action: UiAction) -> Result<Value, RpcError> {
        match action {
            UiAction::SendPrompt { session_id, text } => {
                Self::check_session_id(&session_id)?;
                self.send_prompt(text)
            }
            UiAction::Cancel { session_id } => {
                Self::check_session_id(&session_id)?;
                self.state.queued_prompt = None;
                self.reject_all_approvals();
                if let Some(session) = self.state.session.clone() {
                    tokio::spawn(async move {
                        let _ = session.cancel().await;
                    });
                }
                Ok(json!({"ok": true}))
            }
            UiAction::Approve { approval_id, scope } => {
                let approval = self.take_approval(&approval_id)?;
                let decision = approve_decision(&approval.pending, scope);
                self.resolve_approval(approval, decision, "approved");
                Ok(json!({"ok": true}))
            }
            UiAction::Reject {
                approval_id,
                reason,
            } => {
                if reason.as_ref().is_some_and(|r| r.len() > MAX_REASON_BYTES) {
                    return Err(invalid_params("reason exceeds 1 KiB; shorten it"));
                }
                let approval = self.take_approval(&approval_id)?;
                let verb = match reason {
                    Some(r) => format!("rejected ({r})"),
                    None => "rejected".to_string(),
                };
                self.resolve_approval(approval, PermissionDecision::Reject, &verb);
                Ok(json!({"ok": true}))
            }
            UiAction::SwitchModel { session_id, model } => {
                Self::check_session_id(&session_id)?;
                self.switch_model(model)
            }
            UiAction::SwitchMode { session_id, mode } => {
                Self::check_session_id(&session_id)?;
                self.switch_mode(&mode)
            }
            UiAction::WorkerControl { worker_id, op } => {
                self.known_worker(&worker_id)?;
                // The fleet ctl protocol has no worker-control method; only the admin
                // API can send `worker/control`.
                Err((
                    ERR_DENIED,
                    format!(
                        "{op:?} is not available over the fleet ctl channel; use the Workers page of the admin web UI (start the server with --admin-listen)"
                    ),
                ))
            }
            UiAction::OpenShell { worker_id } => self.open_shell(&worker_id),
            UiAction::TogglePanel { panel } => {
                if panel != "term" && Panel::parse(&panel).is_none() {
                    return Err(invalid_params(format!("unknown panel `{panel}`")));
                }
                Ok(json!({ "panel": panel }))
            }
            UiAction::Refresh { panel } => {
                let panels = match panel.as_deref() {
                    None => Panel::ALL.to_vec(),
                    Some(name) => vec![
                        Panel::parse(name)
                            .ok_or_else(|| invalid_params(format!("unknown panel `{name}`")))?,
                    ],
                };
                for p in panels {
                    if let Some(state) = self.state.panels.get_mut(&p) {
                        state.full = true;
                        state.dirty = true;
                    }
                    match p {
                        Panel::Workers => self.refresh_workers(),
                        Panel::Settings => self.refresh_settings(),
                        _ => {}
                    }
                }
                Ok(json!({"ok": true}))
            }
        }
    }

    // ----- ACP session ------------------------------------------------------

    fn connect_session(&mut self) {
        let Some(spec) = self.cfg.session.clone() else {
            return;
        };
        if self.state.connecting || self.state.session.is_some() {
            return;
        }
        self.state.connecting = true;
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        self.tasks.push(tokio::spawn(pump_events(
            events_rx,
            spec.guard.clone(),
            self.inbound.clone(),
        )));
        let mut config = spec.config.clone();
        config.permission = self.state.permission;
        let switcher = SessionSwitcher {
            base_config: config,
            remote_addr: spec.remote_addr,
            remote_token: spec.remote_token,
            remote_tls: spec.remote_tls,
            remote_backend_override: spec.remote_backend_override,
            events_tx,
            interactive: true,
        };
        let inbound = self.inbound.clone();
        self.tasks.push(tokio::spawn(async move {
            let event = match switcher.connect_initial(&spec.guard).await {
                Ok(session) => Event::SessionReady(Arc::new(session)),
                Err(err) => Event::SessionFailed(format!("{err:#}")),
            };
            let _ = inbound.send(Inbound::event(event)).await;
        }));
    }

    fn send_prompt(&mut self, text: String) -> Result<Value, RpcError> {
        if text.trim().is_empty() {
            return Err(invalid_params("prompt is empty"));
        }
        if text.len() > MAX_PROMPT_BYTES {
            return Err(invalid_params("prompt exceeds 64 KiB; split it"));
        }
        if self.cfg.session.is_none() {
            return Err((
                ERR_DENIED,
                "no agent session; restart `ui` without --no-connect".into(),
            ));
        }
        if self.state.busy || self.state.queued_prompt.is_some() {
            return Err((
                ERR_INVALID_REQUEST,
                "a turn is already running; wait for it or cancel first".into(),
            ));
        }
        self.state.push_chat(ChatKind::User, "", &text, "");
        match self.state.session.clone() {
            Some(session) => {
                self.start_turn(session, text);
                Ok(json!({"accepted": true}))
            }
            None => {
                self.state.queued_prompt = Some(text);
                self.connect_session();
                Ok(json!({"accepted": true, "queued": true}))
            }
        }
    }

    fn start_queued_prompt(&mut self) {
        if let Some(session) = self.state.session.clone()
            && let Some(text) = self.state.queued_prompt.take()
        {
            self.start_turn(session, text);
        }
    }

    fn start_turn(&mut self, session: Arc<AcpSession>, text: String) {
        self.state.busy = true;
        self.state.dirty(Panel::Chat);
        let inbound = self.inbound.clone();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            let res = session.prompt(&text).await.map_err(|e| format!("{e:#}"));
            let _ = inbound.send(Inbound::event(Event::PromptDone(res))).await;
        }));
    }

    /// Pushes the UI's permission mode into the session. It runs before the next message is
    /// handled, so a switch (also one made while connecting) precedes any later prompt.
    async fn apply_permission(&self) {
        if let Some(session) = &self.state.session {
            let mode = session.permission_mode();
            if *mode.read().await != self.state.permission {
                *mode.write().await = self.state.permission;
            }
        }
    }

    async fn sync_session_info(&mut self) {
        let Some(session) = self.state.session.clone() else {
            return;
        };
        let models = session.models();
        let models = models.read().await;
        self.state.backend = session.backend().to_string();
        self.state.model = models.current_model.clone();
        self.state.reasoning = models.current_reasoning.clone();
        self.state.available_models = models.available.iter().map(|m| m.id.clone()).collect();
        self.state.usage = session.usage_stats().report_lines();
        self.state.dirty(Panel::Settings);
    }

    fn switch_model(&mut self, model: String) -> Result<Value, RpcError> {
        if !self.state.available_models.contains(&model) {
            return Err(invalid_params(format!(
                "model `{model}` is not advertised; pick one listed in the settings panel"
            )));
        }
        let Some(session) = self.state.session.clone() else {
            return Err((
                ERR_INVALID_REQUEST,
                "session is not connected yet; retry shortly".into(),
            ));
        };
        let inbound = self.inbound.clone();
        tokio::spawn(async move {
            let res = session
                .set_model(&model)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = inbound
                .send(Inbound::event(Event::ModelSwitched(res)))
                .await;
        });
        Ok(json!({"accepted": true}))
    }

    fn switch_mode(&mut self, raw: &str) -> Result<Value, RpcError> {
        let mode = PermissionMode::parse(raw)
            .ok_or_else(|| invalid_params("mode must be plan, auto-read, ask or auto-all"))?;
        if mode == PermissionMode::AutoAll && !self.cfg.allow_auto_all {
            return Err((
                ERR_DENIED,
                "auto-all is disabled; restart `ui` without --deny-auto-all to allow it".into(),
            ));
        }
        self.state.permission = mode;
        self.state.dirty(Panel::Settings);
        self.toast("info", format!("permission mode: {mode}"));
        Ok(json!({"mode": mode.to_string()}))
    }

    // ----- approvals --------------------------------------------------------

    fn add_approval(&mut self, pending: PendingPermission, diff: DiffData) {
        if self.state.approvals.len() >= MAX_APPROVALS {
            let _ = pending.reply.send(PermissionDecision::Reject);
            self.toast("error", "approval queue full; request rejected");
            return;
        }
        let id = match random_hex_secure(16) {
            Ok(hex) => format!("ap_{hex}"),
            Err(err) => {
                let _ = pending.reply.send(PermissionDecision::Reject);
                self.toast("error", format!("cannot create approval id: {err}"));
                return;
            }
        };
        let tool_call_id = pending
            .input
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.state.log(format!(
            "approval {id} requested for session {UI_SESSION_ID} tool call `{tool_call_id}`"
        ));
        self.state.approvals.push(Approval {
            id,
            tool_call_id,
            title: pending.title.clone(),
            kind: pending.kind.clone(),
            diff,
            pending,
            expires: Instant::now() + self.cfg.approval_ttl,
        });
        self.state.dirty(Panel::Approvals);
        if self.state.initialized {
            self.send_open_diff(self.state.approvals.len() - 1);
        }
    }

    /// Removes a live approval; ids are one-shot.
    fn take_approval(&mut self, id: &str) -> Result<Approval, RpcError> {
        self.expire_approvals();
        let pos = self
            .state
            .approvals
            .iter()
            .position(|a| a.id == id)
            .ok_or_else(|| {
                (
                    ERR_STALE_APPROVAL,
                    "unknown or expired approval_id; refresh the approvals panel".to_string(),
                )
            })?;
        self.state.dirty(Panel::Approvals);
        Ok(self.state.approvals.remove(pos))
    }

    fn resolve_approval(&mut self, approval: Approval, decision: PermissionDecision, verb: &str) {
        let delivered = approval.pending.reply.send(decision).is_ok();
        self.state.log(format!(
            "approval {} `{}` (tool call `{}`): {verb}",
            approval.id, approval.title, approval.tool_call_id
        ));
        if !delivered {
            self.toast("warn", "the agent no longer waits for this approval");
        }
    }

    fn reject_all_approvals(&mut self) {
        for a in std::mem::take(&mut self.state.approvals) {
            self.resolve_approval(a, PermissionDecision::Reject, "rejected");
        }
        self.state.dirty(Panel::Approvals);
    }

    fn expire_approvals(&mut self) {
        let now = Instant::now();
        while let Some(pos) = self.state.approvals.iter().position(|a| a.expires <= now) {
            let a = self.state.approvals.remove(pos);
            self.state.dirty(Panel::Approvals);
            self.toast("warn", format!("approval for `{}` expired", a.title));
            self.resolve_approval(a, PermissionDecision::Reject, "expired");
        }
    }

    // ----- fleet ------------------------------------------------------------

    fn refresh_workers(&mut self) {
        let Some(target) = self.cfg.fleet.clone() else {
            self.state.workers_error =
                Some("fleet disabled; set --fleet-server or MINI_HARNESS_SERVER".into());
            self.state.dirty(Panel::Workers);
            return;
        };
        if self.state.workers_loading {
            return;
        }
        self.state.workers_loading = true;
        let inbound = self.inbound.clone();
        tokio::spawn(async move {
            let res =
                match tokio::time::timeout(FLEET_TIMEOUT, fetch_fleet_list(&target, None)).await {
                    Ok(Ok(snap)) => Ok(snap),
                    Ok(Err(err)) => Err(format!("{err:#}")),
                    Err(_) => Err("timed out".to_string()),
                };
            let _ = inbound.send(Inbound::event(Event::Workers(res))).await;
        });
    }

    fn known_worker(&self, worker_id: &str) -> Result<(), RpcError> {
        validate_worker_id(worker_id).map_err(|e| invalid_params(e.to_string()))?;
        let known = self
            .state
            .workers
            .as_ref()
            .is_some_and(|s| s.workers.iter().any(|w| w.id == worker_id));
        if known {
            Ok(())
        } else {
            Err(invalid_params(format!(
                "worker `{worker_id}` is not in the inventory; refresh the workers panel"
            )))
        }
    }

    /// Authorization is enforced by the fleet server on every command the shell runs.
    fn open_shell(&mut self, worker_id: &str) -> Result<Value, RpcError> {
        self.known_worker(worker_id)?;
        let Some(target) = &self.cfg.fleet else {
            return Err((ERR_DENIED, "fleet disabled; set --fleet-server".into()));
        };
        // The token is inherited through the environment, never placed on argv.
        let cmd = vec![
            self.cfg.harness_bin.clone(),
            "nvim-bridge".to_string(),
            "--shell".to_string(),
            worker_id.to_string(),
            "--fleet-server".to_string(),
            target.server.clone(),
        ];
        self.outbox.push_back(notification(
            "view/open_term",
            json!({"cmd": cmd, "cwd": null, "title": worker_id}),
        ));
        Ok(json!({"ok": true}))
    }

    fn refresh_settings(&mut self) {
        let inbound = self.inbound.clone();
        tokio::spawn(async move {
            let lines = tokio::task::spawn_blocking(|| {
                serde_json::to_string_pretty(&load_settings())
                    .map(|s| s.lines().map(str::to_string).collect())
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            let _ = inbound.send(Inbound::event(Event::Settings(lines))).await;
        });
    }

    // ----- background events ------------------------------------------------

    fn handle_event(&mut self, event: Event) {
        match event {
            Event::SessionReady(session) => {
                self.state.connecting = false;
                self.state.session = Some(session.clone());
                self.toast("info", format!("connected to {}", session.agent_name()));
            }
            Event::SessionFailed(err) => {
                self.state.connecting = false;
                self.state.queued_prompt = None;
                let msg = format!("agent connection failed: {err} (send a prompt to retry)");
                self.state.push_chat(ChatKind::Error, "", &msg, "");
                self.toast("error", msg);
            }
            Event::Harness(ev) => self.handle_harness_event(ev),
            Event::Permission { pending, diff } => self.add_approval(pending, diff),
            Event::PromptDone(res) => {
                self.state.busy = false;
                self.state.dirty(Panel::Chat);
                match res {
                    Ok(reason) if reason != "end_turn" => {
                        self.state.push_chat(
                            ChatKind::Info,
                            "",
                            &format!("[stopped: {reason}]"),
                            "",
                        );
                    }
                    Ok(_) => {}
                    Err(err) => {
                        self.state.push_chat(ChatKind::Error, "", &err, "");
                        self.toast("error", err);
                    }
                }
            }
            Event::ModelSwitched(Ok(model)) => self.toast("info", format!("model: {model}")),
            Event::ModelSwitched(Err(err)) => {
                self.toast("error", format!("model switch failed: {err}"));
            }
            Event::Workers(res) => {
                self.state.workers_loading = false;
                self.state.dirty(Panel::Workers);
                match res {
                    Ok(snap) => {
                        self.state.workers = Some(snap);
                        self.state.workers_error = None;
                    }
                    Err(err) => {
                        let msg = format!(
                            "fleet unavailable: {err} (check --fleet-server and MINI_HARNESS_CTL_TOKEN)"
                        );
                        self.state.log(&msg);
                        self.state.workers = None;
                        self.state.workers_error = Some(msg.replace('\n', " "));
                    }
                }
            }
            Event::Settings(lines) => {
                self.state.settings = lines;
                self.state.dirty(Panel::Settings);
            }
            Event::Tab { tab, event } => self.handle_tab_event(&tab, event),
        }
    }

    fn handle_harness_event(&mut self, ev: HarnessEvent) {
        match ev {
            HarnessEvent::AgentChunk(c) => self.state.append_stream(ChatKind::Assistant, &c),
            HarnessEvent::ThoughtChunk(c) => {
                if self
                    .cfg
                    .session
                    .as_ref()
                    .is_some_and(|s| s.config.show_thoughts)
                {
                    self.state.append_stream(ChatKind::Thought, &c);
                }
            }
            HarnessEvent::ToolCall { id, title, status } => {
                self.state.push_chat(ChatKind::Tool, &id, &title, &status);
            }
            HarnessEvent::ToolUpdate {
                id, title, status, ..
            } => self.state.update_tool(&id, title, status),
            HarnessEvent::BlockedBuiltinTool { title } => {
                self.state.log(format!("blocked built-in tool: {title}"));
            }
            HarnessEvent::HarnessToolExecuted {
                name,
                summary,
                is_error,
            } => {
                let mark = if is_error { "err" } else { "ok" };
                self.state.log(format!("[{mark}] {name}: {summary}"));
            }
            // The event pump turns these into `Event::Permission`.
            HarnessEvent::PermissionPrompt(pending) => {
                let diff = DiffData {
                    path: pending.title.clone(),
                    new: pending.summary.clone(),
                    ..DiffData::default()
                };
                self.add_approval(pending, diff);
            }
            HarnessEvent::Status(s) => self.state.log(s),
            HarnessEvent::Error(e) => self.toast("error", e),
        }
    }

    // ----- main loop --------------------------------------------------------

    fn flush_panels(&mut self) {
        if !self.state.initialized {
            return;
        }
        if self.state.native {
            for panel in [Panel::Workers, Panel::Approvals, Panel::Settings] {
                if self.outbox.len() < OUTBOX_PATCH_LIMIT
                    && let Some(state) = self.state.panels.get_mut(&panel)
                    && std::mem::take(&mut state.dirty)
                {
                    self.push_panel(panel.name());
                }
            }
            return;
        }
        for panel in Panel::ALL {
            // While the writer is behind, panels stay dirty and coalesce.
            if self.outbox.len() >= OUTBOX_PATCH_LIMIT {
                break;
            }
            if self.state.panels.get(&panel).is_some_and(|p| p.dirty)
                && let Some(patch) = self.state.patch(panel)
            {
                self.outbox.push_back(patch);
            }
        }
    }

    async fn run(
        mut self,
        mut rx: mpsc::Receiver<Inbound>,
        out: mpsc::Sender<Value>,
    ) -> ExitReason {
        if self.cfg.fleet.is_some() {
            self.refresh_workers();
        }
        self.refresh_settings();

        let mut flush = tokio::time::interval(FLUSH_INTERVAL);
        flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut fleet_tick = tokio::time::interval(FLEET_REFRESH_INTERVAL);
        fleet_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut cast_tick = tokio::time::interval(CAST_TICK_INTERVAL);
        cast_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let reason = loop {
            tokio::select! {
                permit = out.reserve(), if !self.outbox.is_empty() => {
                    let Ok(permit) = permit else { break ExitReason::WriterClosed };
                    if let Some(msg) = self.outbox.pop_front() {
                        permit.send(msg);
                    }
                }
                () = out.closed() => break ExitReason::WriterClosed,
                msg = rx.recv() => match msg {
                    None | Some(Inbound::Eof) => break ExitReason::Eof,
                    Some(msg) => {
                        let session_event = matches!(
                            &msg,
                            Inbound::Event(e) if matches!(
                                **e,
                                Event::SessionReady(_) | Event::PromptDone(_) | Event::ModelSwitched(_)
                            )
                        );
                        self.handle(msg);
                        self.apply_permission().await;
                        self.apply_tab_permissions().await;
                        self.start_queued_prompt();
                        if session_event {
                            self.sync_session_info().await;
                        }
                    }
                },
                _ = flush.tick() => {
                    self.expire_approvals();
                    self.expire_tab_approvals();
                    self.flush_panels();
                    self.flush_logs();
                }
                () = next_log(&mut self.logs) => {}
                Some(msg) = self.shell_rx.recv(), if self.outbox.len() < OUTBOX_PATCH_LIMIT => {
                    self.handle_shell(msg);
                }
                _ = cast_tick.tick(), if self.outbox.len() < OUTBOX_PATCH_LIMIT
                    && self.state.casts.values().any(|c| c.player.is_playing()) =>
                {
                    self.tick_casts(Instant::now());
                }
                _ = fleet_tick.tick() => {
                    // Only poll a fleet server that has answered before.
                    if self.state.workers.is_some() {
                        self.refresh_workers();
                    }
                }
            }
        };

        self.shutdown().await;
        if reason == ExitReason::Eof {
            while let Some(msg) = self.outbox.pop_front() {
                if tokio::time::timeout(SHUTDOWN_TIMEOUT, out.send(msg))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
        reason
    }

    async fn shutdown(&mut self) {
        self.reject_all_approvals();
        self.state.casts.clear();
        self.state.shells.clear();
        self.shutdown_tabs().await;
        if let Some(session) = &self.state.session
            && self.state.busy
        {
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, session.cancel()).await;
        }
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
        if let Some(session) = self.state.session.take()
            && let Some(mut session) = Arc::into_inner(session)
        {
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, session.shutdown()).await;
        }
    }
}

fn parse_action(mut params: Value) -> Result<UiAction, RpcError> {
    if let Some(obj) = params.as_object_mut() {
        obj.entry("args").or_insert_with(|| json!({}));
    }
    serde_json::from_value(params).map_err(|e| invalid_params(format!("bad ui/action params: {e}")))
}

fn approve_decision(pending: &PendingPermission, scope: ApproveScope) -> PermissionDecision {
    let find = |kind: &str| {
        pending
            .options
            .iter()
            .find(|o| o.kind == kind)
            .map(|o| o.option_id.clone())
    };
    let once = find("allow_once");
    match scope {
        ApproveScope::Once => once.map_or(
            // Never widen a one-time approval into a standing grant.
            PermissionDecision::Reject,
            PermissionDecision::SelectOption,
        ),
        ApproveScope::Session => find("allow_always")
            .or(once)
            .map_or(PermissionDecision::Reject, PermissionDecision::AllowAlways),
    }
}

// ---------------------------------------------------------------------------
// Multi-tab protocol
// ---------------------------------------------------------------------------

async fn next_log(logs: &mut Option<LogForwarder>) {
    match logs {
        Some(logs) => logs.recv().await,
        None => std::future::pending().await,
    }
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(invalid_params(format!("`{key}` must be a string"))),
    }
}

fn req_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    opt_str(params, key)?.ok_or_else(|| invalid_params(format!("missing `{key}`")))
}

fn u64_param(params: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|k| {
        let v = params.get(*k)?;
        v.as_u64().or_else(|| v.as_str()?.parse().ok())
    })
}

fn catalog_json(tab: &str, catalog: &Catalog) -> Value {
    // The Lua completer reads `value`/`name`, not `id`.
    let items = |values: &[CatalogItem]| -> Vec<Value> {
        values
            .iter()
            .map(|v| json!({"id": v.id, "value": v.id, "description": v.description}))
            .collect()
    };
    json!({
        "tab": tab,
        "commands": catalog.commands,
        "backends": items(&catalog.backends),
        "models": items(&catalog.models),
        "reasoning": items(&catalog.reasoning),
        "modes": items(&catalog.modes),
        "sessions": items(&catalog.sessions),
        "roles": items(&catalog.roles),
    })
}

fn wire_op(op: TranscriptOp) -> Value {
    match op {
        TranscriptOp::Append { block } => {
            let mut text = block.text;
            if text.is_empty()
                && let Some(title) = &block.title
            {
                text = format!("{title}\n");
            }
            json!({"op": "begin", "id": block.id, "block_kind": block.kind, "title": block.title, "text": text})
        }
        TranscriptOp::Delta { id, text } => json!({"op": "delta", "id": id, "text": text}),
        TranscriptOp::Finish { id, status } => {
            json!({"op": "finish", "id": id, "status": status})
        }
        TranscriptOp::Clear => json!({"op": "clear"}),
    }
}

fn approval_wire_id(tab: &str, id: u64) -> String {
    format!("ap_{tab}_{id}")
}

fn approval_json(tab: &str, a: &TabApproval) -> Value {
    let wire = approval_wire_id(tab, a.view.id);
    json!({
        "tab": tab,
        "approval_id": wire,
        "id": wire,
        "tool": a.view.tool,
        "summary": a.view.summary,
        "path": a.diff.path,
        "filetype": a.diff.filetype,
        "old": a.diff.old,
        "new": a.diff.new,
        "hash": a.view.diff_hash,
    })
}

fn diff_hash(diff: &DiffData) -> String {
    sha256_hex(format!("{}\0{}\0{}", diff.path, diff.old, diff.new).as_bytes())
}

fn parse_model_slash_args(args: &str) -> Result<(String, Option<String>), &'static str> {
    let mut parts = args.split_whitespace();
    let model = parts.next().unwrap_or_default().to_string();
    let reasoning = parts.next().map(str::to_string);
    if parts.next().is_some() {
        return Err("usage: /model <model_id> [reasoning]");
    }
    Ok((model, reasoning))
}

fn parse_model_slash_args_with_backend(
    args: &str,
) -> Result<(Option<String>, String, Option<String>), &'static str> {
    let trimmed = args.trim();
    if let Some(rest) = trimmed.strip_prefix("backend:") {
        let mut parts = rest.splitn(2, char::is_whitespace);
        let backend = parts.next().unwrap_or_default().trim();
        let tail = parts.next().unwrap_or_default().trim();
        if backend.is_empty() || tail.is_empty() {
            return Err("usage: /model [backend:<id>] <model_id> [reasoning]");
        }
        let (model, reasoning) = parse_model_slash_args(tail)?;
        if model.is_empty() {
            return Err("usage: /model [backend:<id>] <model_id> [reasoning]");
        }
        Ok((Some(backend.to_string()), model, reasoning))
    } else {
        let (model, reasoning) = parse_model_slash_args(trimmed)?;
        if model.is_empty() {
            return Err("usage: /model <model_id> [reasoning]");
        }
        Ok((None, model, reasoning))
    }
}

async fn session_info(session: &AcpSession) -> SessionInfo {
    let models = session.models();
    let models = models.read().await;
    SessionInfo {
        backend: session.backend().to_string(),
        session_id: session.session_id().to_string(),
        model: models.current_model.clone(),
        reasoning: models.current_reasoning.clone(),
        models: models.available.iter().map(|m| m.id.clone()).collect(),
        reasoning_levels: models
            .available_reasoning
            .iter()
            .map(|m| m.id.clone())
            .collect(),
        usage: session.usage_stats().report_lines(),
    }
}

/// Forwards one tab's session events. Completion of a prompt is delivered only after every
/// event queued before it, so the tail of an answer is never dropped as stale.
async fn pump_tab_events(
    tab: String,
    mut events: mpsc::UnboundedReceiver<HarnessEvent>,
    mut done: mpsc::UnboundedReceiver<(u64, Result<String, String>)>,
    guard: WorkspaceGuard,
    inbound: mpsc::Sender<Inbound>,
) {
    let convert = async |ev: HarnessEvent| match ev {
        HarnessEvent::PermissionPrompt(pending) => {
            let guard = guard.clone();
            let (title, summary, input) = (
                pending.title.clone(),
                pending.summary.clone(),
                pending.input.clone(),
            );
            let diff =
                tokio::task::spawn_blocking(move || build_diff(&guard, &title, &summary, &input))
                    .await
                    .unwrap_or_default();
            TabEvent::Permission { pending, diff }
        }
        other => TabEvent::Harness(other),
    };
    let send = async |event: TabEvent| {
        let event = Event::Tab {
            tab: tab.clone(),
            event,
        };
        inbound.send(Inbound::event(event)).await.is_ok()
    };
    loop {
        tokio::select! {
            biased;
            ev = events.recv() => {
                let Some(ev) = ev else { break };
                if !send(convert(ev).await).await {
                    break;
                }
            }
            finished = done.recv() => {
                let Some((turn, result)) = finished else { break };
                while let Ok(ev) = events.try_recv() {
                    send(convert(ev).await).await;
                }
                if !send(TabEvent::PromptDone { turn, result }).await {
                    break;
                }
            }
        }
    }
}

/// Cancels, then closes, a session that no tab refers to any more.
async fn close_session(session: Arc<AcpSession>, tasks: Vec<JoinHandle<()>>, busy: bool) {
    if busy {
        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, session.cancel()).await;
    }
    for task in &tasks {
        task.abort();
    }
    for task in tasks {
        let _ = task.await;
    }
    if let Some(mut session) = Arc::into_inner(session) {
        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, session.shutdown()).await;
    }
}

fn recording_lines() -> Vec<String> {
    let Some(home) = std::env::var_os("HOME") else {
        return vec!["# HOME is not set".into()];
    };
    let dir = PathBuf::from(home).join(".mini_harness/recordings");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".cast"))
        .collect();
    names.sort();
    names.truncate(200);
    if names.is_empty() {
        names.push(format!("# no recordings in {}", dir.display()));
    }
    names
}

/// Saved fleet profiles. Tokens are never rendered.
fn server_lines() -> Vec<String> {
    match load_profiles(&default_profiles_path()) {
        Ok(store) if store.profiles.is_empty() => {
            vec!["# no saved servers; add one with `fleet login`".into()]
        }
        Ok(store) => store
            .profiles
            .iter()
            .map(|(name, p)| {
                let mark = if store.default.as_ref() == Some(name) {
                    "*"
                } else {
                    " "
                };
                let tls = if p.tls || p.ca_cert.is_some() {
                    "  tls"
                } else {
                    ""
                };
                format!("{mark} {name}  {}{tls}", p.server)
            })
            .collect(),
        Err(err) => vec![format!("# {err:#}")],
    }
}

impl UiActor {
    fn notify_ui(&mut self, method: &str, params: Value) {
        if self.state.initialized {
            self.outbox.push_back(notification(method, params));
        }
    }

    fn tab_notice(&mut self, tab: &str, level: NoticeLevel, text: impl Into<String>) {
        let text = text.into();
        self.notify_ui(
            "notify",
            json!({"tab": tab, "level": level, "message": text}),
        );
    }

    /// Appends transcript operations, merging into a patch that has not been written yet.
    fn push_patch(&mut self, tab: &str, ops: &mut Vec<Value>) {
        let Some(state) = self.state.tabs.get_mut(tab) else {
            return;
        };
        if ops.is_empty() || !self.state.initialized {
            ops.clear();
            return;
        }
        state.rev += 1;
        if let Some(last) = self.outbox.back_mut()
            && last["method"] == "view/patch"
            && last["params"]["tab"] == tab
            && let Some(queued) = last["params"]["ops"].as_array_mut()
        {
            queued.append(ops);
            last["params"]["rev"] = json!(state.rev);
            return;
        }
        let params = json!({"tab": tab, "rev": state.rev, "ops": std::mem::take(ops)});
        self.outbox.push_back(notification("view/patch", params));
    }

    fn emit_tab_status(&mut self, id: &str) {
        if let Some(tab) = self.state.tabs.get(id) {
            let params = json!({"tab": id, "status": tab.status_json()});
            self.notify_ui("status/update", params);
        }
    }

    /// Sends a tab's status, catalog and pending approvals.
    fn announce_tab(&mut self, id: &str) {
        let Some(tab) = self.state.tabs.get(id) else {
            return;
        };
        let status = json!({"tab": id, "status": tab.status_json()});
        let catalog = catalog_json(id, tab.core.catalog());
        let approvals: Vec<Value> = tab
            .approvals
            .values()
            .map(|a| approval_json(id, a))
            .collect();
        self.notify_ui("status/update", status);
        self.notify_ui("catalog/update", catalog);
        for approval in approvals {
            self.notify_ui("approval/requested", approval);
        }
    }

    fn feed(&mut self, id: &str, input: CoreInput) {
        if let Some(tab) = self.state.tabs.get_mut(id) {
            let effects = tab.core.handle(input);
            self.run_effects(id, effects);
        }
    }

    /// Pushes changed session facts through the core.
    fn sync_tab(&mut self, id: &str) {
        let Some(tab) = self.state.tabs.get(id) else {
            return;
        };
        let (status, catalog) = (tab.status_input(), tab.catalog_input());
        self.feed(id, CoreInput::Cmd(ReplCommand::UpdateCatalog(catalog)));
        self.feed(id, CoreInput::Cmd(ReplCommand::SetStatus(status)));
        self.state.dirty(Panel::Settings);
    }

    /// Carries out effects in order; inputs they produce are handled after the batch.
    fn run_effects(&mut self, id: &str, effects: Vec<Effect>) {
        let mut queue: VecDeque<Effect> = effects.into();
        let mut ops = Vec::new();
        while let Some(effect) = queue.pop_front() {
            if let Effect::Emit(ReplEvent::Transcript(op)) = effect {
                if let Some(tab) = self.state.tabs.get_mut(id) {
                    if op == TranscriptOp::Clear {
                        tab.local_blocks.clear();
                    }
                    record_event(tab, &ReplEvent::Transcript(op.clone()));
                }
                ops.push(wire_op(op));
                continue;
            }
            self.push_patch(id, &mut ops);
            let follow_up = match effect {
                Effect::Emit(event) => {
                    self.emit(id, event);
                    None
                }
                Effect::SendPrompt(text) => self.send_tab_prompt(id, text),
                Effect::CancelTurn => self.cancel_tab_turn(id),
                Effect::ReplyApproval {
                    id: approval,
                    decision,
                } => {
                    self.reply_approval(id, approval, &decision);
                    None
                }
                Effect::RunSlash { name, args } => {
                    self.run_slash(id, &name, &args);
                    None
                }
                Effect::StartTimer { token, after_ms } => {
                    let inbound = self.inbound.clone();
                    let tab = id.to_string();
                    self.tasks.retain(|t| !t.is_finished());
                    self.tasks.push(tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(after_ms)).await;
                        let event = Event::Tab {
                            tab,
                            event: TabEvent::Timer(token),
                        };
                        let _ = inbound.send(Inbound::event(event)).await;
                    }));
                    None
                }
                // The agent session records its own turns; the UI keeps the input history.
                Effect::PersistHistory(_) => None,
            };
            if let Some(event) = follow_up
                && let Some(tab) = self.state.tabs.get_mut(id)
            {
                queue.extend(tab.core.handle(CoreInput::Session(event)));
            }
        }
        self.push_patch(id, &mut ops);
    }

    fn emit(&mut self, id: &str, event: ReplEvent) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        if !matches!(event, ReplEvent::Transcript(_)) {
            record_event(tab, &event);
        }
        match event {
            // Batched by `run_effects`.
            ReplEvent::Transcript(_) => {}
            ReplEvent::Notice { level, text } => self.tab_notice(id, level, text),
            ReplEvent::Status(status) => {
                tab.status = status;
                let params = json!({"tab": id, "status": tab.status_json()});
                self.notify_ui("status/update", params);
            }
            ReplEvent::Catalog(catalog) => {
                self.notify_ui("catalog/update", catalog_json(id, &catalog));
            }
            ReplEvent::HistoryAppend(entry) => {
                if tab.history.len() >= MAX_TAB_HISTORY {
                    tab.history.remove(0);
                }
                tab.history.push(entry.clone());
                self.notify_ui("history/append", json!({"tab": id, "entry": entry}));
            }
            ReplEvent::ApprovalRequested(view) => {
                if let Some(approval) = tab.approvals.get(&view.id) {
                    let params = approval_json(id, approval);
                    self.notify_ui("approval/requested", params);
                }
            }
            ReplEvent::ApprovalResolved { id: approval } => {
                self.state.dirty(Panel::Approvals);
                let wire = approval_wire_id(id, approval);
                self.notify_ui("approval/resolved", json!({"tab": id, "approval_id": wire}));
            }
            ReplEvent::Intent(intent) => self.emit_intent(id, intent),
        }
    }

    /// The Neovim runtime treats every `ui/intent` as a picker, so only pickers use it.
    fn emit_intent(&mut self, id: &str, intent: UiIntent) {
        match intent {
            UiIntent::OpenPicker {
                pick_id,
                command,
                items,
            } => {
                let mut model_meta: Option<(
                    String,
                    Option<String>,
                    Option<String>,
                    Vec<String>,
                    Vec<String>,
                )> = None;
                if let Some(tab) = self.state.tabs.get_mut(id) {
                    tab.pick = Some(pick_id);
                    if command == "model" {
                        let reasoning_levels = if tab.info.reasoning_levels.is_empty() {
                            vec![
                                "default".to_string(),
                                "low".to_string(),
                                "medium".to_string(),
                                "high".to_string(),
                            ]
                        } else {
                            tab.info.reasoning_levels.clone()
                        };
                        model_meta = Some((
                            tab.info.backend.clone(),
                            tab.info.model.clone(),
                            tab.info.reasoning.clone(),
                            reasoning_levels,
                            tab.info.models.clone(),
                        ));
                    }
                }
                let picker_items: Vec<Value> = if let Some((
                    ref tab_backend,
                    _,
                    _,
                    ref tab_reasoning,
                    ref tab_models,
                )) = model_meta
                {
                    let mut grouped = Vec::new();
                    for preset in [
                        BackendPreset::Agy,
                        BackendPreset::Claude,
                        BackendPreset::OpenCode,
                    ] {
                        let Some(p) = crate::backends::provider_for(preset) else {
                            continue;
                        };
                        grouped.push(json!({
                            "header": true,
                            "label": p.display_name(),
                            "backend": p.id(),
                        }));
                        if p.id() == tab_backend && !tab_models.is_empty() {
                            for model_id in tab_models {
                                let desc = items
                                    .iter()
                                    .find(|i| i.id == *model_id && !i.description.is_empty())
                                    .map(|i| i.description.as_str())
                                    .or_else(|| {
                                        p.default_models()
                                            .iter()
                                            .find(|m| m.id == model_id)
                                            .map(|m| m.description)
                                    })
                                    .unwrap_or("");
                                grouped.push(json!({
                                    "id": model_id,
                                    "value": model_id,
                                    "label": model_id,
                                    "description": desc,
                                    "backend": p.id(),
                                    "reasoning_levels": tab_reasoning,
                                }));
                            }
                        } else {
                            let default_levels = p.default_reasoning_levels();
                            if p.id() == "opencode"
                                && !p
                                    .default_models()
                                    .iter()
                                    .any(|m| m.id == "deepseek/deepseek-flash")
                            {
                                grouped.push(json!({
                                    "id": "deepseek/deepseek-flash",
                                    "value": "deepseek/deepseek-flash",
                                    "label": "deepseek/deepseek-flash",
                                    "description": "Fast DeepSeek Flash model",
                                    "backend": p.id(),
                                    "reasoning_levels": default_levels,
                                }));
                            }
                            for m in p.default_models() {
                                let levels = if m.reasoning_levels.is_empty() {
                                    default_levels
                                } else {
                                    m.reasoning_levels
                                };
                                grouped.push(json!({
                                    "id": m.id,
                                    "value": m.id,
                                    "label": m.id,
                                    "description": m.description,
                                    "backend": p.id(),
                                    "reasoning_levels": levels,
                                }));
                            }
                        }
                    }
                    grouped
                } else {
                    items
                        .iter()
                        .map(|i| json!({"id": i.id, "value": i.id, "label": i.id, "description": i.description}))
                        .collect()
                };
                let mut payload = json!({
                    "tab": id,
                    "intent": "open_picker",
                    "pick_id": pick_id,
                    "picker_id": pick_id,
                    "kind": command,
                    "command": command,
                    "title": command,
                    "items": picker_items,
                });
                if let Some((backend, current, current_reasoning, reasoning_levels, _)) = model_meta
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert("backend".into(), json!(backend));
                    obj.insert("current".into(), json!(current));
                    obj.insert("current_reasoning".into(), json!(current_reasoning));
                    obj.insert("reasoning_levels".into(), json!(reasoning_levels));
                }
                self.notify_ui("ui/intent", payload);
            }
            UiIntent::Dismiss => {
                if let Some(pick) = self.state.tabs.get_mut(id).and_then(|t| t.pick.take()) {
                    self.notify_ui("ui/dismiss", json!({"tab": id, "picker_id": pick}));
                }
            }
            UiIntent::TogglePanel { panel } => self.push_panel(&panel),
            UiIntent::OpenDebug { args } => self.slash_debug(id, &args),
            UiIntent::OpenShellTerm { command } => self.slash_shell(id, command.as_deref()),
            UiIntent::OpenReplay { target } => self.slash_replay(id, target.as_deref()),
            UiIntent::OpenFile { path } => self.slash_read(id, &path),
            UiIntent::OpenDiff { path } => self.slash_diff(id, &path),
        }
    }

    fn switch_tab_backend(
        &mut self,
        id: &str,
        preset: BackendPreset,
        model: Option<String>,
        reasoning: Option<String>,
        notice: String,
    ) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let Some(spec) = tab.spec.as_mut() else {
            self.tab_notice(
                id,
                NoticeLevel::Warn,
                "no agent session; restart `ui` without --no-connect",
            );
            return;
        };
        if preset == BackendPreset::Custom
            && spec
                .config
                .custom_cmd
                .as_deref()
                .is_none_or(|c| c.trim().is_empty())
        {
            self.tab_notice(
                id,
                NoticeLevel::Error,
                "cannot switch to `custom` backend without --cmd",
            );
            return;
        }
        spec.config.backend = preset;
        if preset != BackendPreset::Custom {
            spec.config.custom_cmd = None;
        }
        spec.config.model = model.clone();
        spec.config.reasoning = reasoning.clone();
        spec.remote_backend_override = Some(preset);

        tracing::info!(
            target: "mh::bridge",
            tab = %id,
            backend = %preset,
            model = model.as_deref().unwrap_or("default"),
            reasoning = reasoning.as_deref().unwrap_or("default"),
            "switching backend"
        );

        drop(tab.lock.take());
        tab.connecting = false;
        tab.done_tx = None;
        tab.generation += 1;
        tab.compacting = false;
        if let Some(spec) = tab.spec.as_mut() {
            spec.config.resume_session = None;
        }
        match tab.session.take() {
            Some(session) => {
                let busy = tab.status.busy;
                let tasks = std::mem::take(&mut tab.tasks);
                self.tasks
                    .push(tokio::spawn(close_session(session, tasks, busy)));
            }
            None => {
                for task in tab.tasks.drain(..) {
                    task.abort();
                }
            }
        }
        tab.info = SessionInfo {
            backend: preset.to_string(),
            model,
            reasoning,
            ..SessionInfo::default()
        };
        self.sync_tab(id);
        self.tab_notice(id, NoticeLevel::Info, notice);
        self.connect_tab(id);
    }

    fn run_slash(&mut self, id: &str, name: &str, args: &str) {
        let allow_auto_all = self.cfg.allow_auto_all;
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        match name {
            "shell" => self.slash_shell(id, Some(args)),
            "backend" => {
                if args.trim().is_empty() {
                    self.tab_notice(
                        id,
                        NoticeLevel::Error,
                        "usage: /backend <agy|claude|opencode>",
                    );
                    return;
                }
                let (preset, model) = match crate::session::parse_backend_switch_args(args) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        self.tab_notice(id, NoticeLevel::Error, format!("{err:#}"));
                        return;
                    }
                };
                self.switch_tab_backend(
                    id,
                    preset,
                    model,
                    None,
                    format!("switching backend to {preset}..."),
                );
            }
            "mode" => match PermissionMode::parse(args) {
                Some(PermissionMode::AutoAll) if !allow_auto_all => self.tab_notice(
                    id,
                    NoticeLevel::Error,
                    "auto-all is disabled; restart `ui` without --deny-auto-all to allow it",
                ),
                Some(mode) => {
                    tab.permission = mode;
                    self.sync_tab(id);
                    self.tab_notice(id, NoticeLevel::Info, format!("permission mode: {mode}"));
                }
                None => self.tab_notice(
                    id,
                    NoticeLevel::Error,
                    "usage: /mode <plan|auto-read|ask|auto-all>",
                ),
            },
            "model" => {
                let (target_backend, model, reasoning) =
                    match parse_model_slash_args_with_backend(args) {
                        Ok(parsed) => parsed,
                        Err(msg) => {
                            self.tab_notice(id, NoticeLevel::Error, msg);
                            return;
                        }
                    };
                if let Some(ref backend_name) = target_backend {
                    let Ok(preset) = parse_backend_name(backend_name) else {
                        self.tab_notice(
                            id,
                            NoticeLevel::Error,
                            format!("unknown backend: {backend_name}"),
                        );
                        return;
                    };
                    let current_preset = parse_backend_name(&tab.info.backend).ok();
                    let same_backend = current_preset == Some(preset)
                        || tab.info.backend.eq_ignore_ascii_case(backend_name);
                    if !same_backend {
                        self.switch_tab_backend(
                            id,
                            preset,
                            Some(model.clone()),
                            reasoning,
                            format!("switching to {preset} ({model})..."),
                        );
                        return;
                    }
                }
                match tab.session.clone() {
                    Some(session) if tab.info.models.contains(&model) => {
                        let inbound = self.inbound.clone();
                        let tab_id = id.to_string();
                        let current_model = tab.info.model.clone();
                        tab.tasks.push(tokio::spawn(async move {
                            if current_model.as_deref() != Some(model.as_str())
                                && let Err(err) = session.set_model(&model).await
                            {
                                let _ = inbound
                                    .send(Inbound::event(Event::Tab {
                                        tab: tab_id,
                                        event: TabEvent::Info(Err(format!(
                                            "model switch failed: {err:#}"
                                        ))),
                                    }))
                                    .await;
                                return;
                            }
                            if let Some(level) = reasoning {
                                let (has_reasoning_cfg, after_model_reasoning) = {
                                    let models = session.models();
                                    let guard = models.read().await;
                                    (
                                        guard.reasoning_config_id.is_some(),
                                        guard.current_reasoning.clone(),
                                    )
                                };
                                let skip_default =
                                    level.eq_ignore_ascii_case("default") && !has_reasoning_cfg;
                                if !skip_default
                                    && after_model_reasoning.as_deref() != Some(level.as_str())
                                    && let Err(err) = session.set_reasoning(&level).await
                                {
                                    let info = session_info(&session).await;
                                    let _ = inbound
                                        .send(Inbound::event(Event::Tab {
                                            tab: tab_id.clone(),
                                            event: TabEvent::Info(Ok(info)),
                                        }))
                                        .await;
                                    let _ = inbound
                                        .send(Inbound::event(Event::Tab {
                                            tab: tab_id,
                                            event: TabEvent::Info(Err(format!(
                                                "reasoning switch failed: {err:#}"
                                            ))),
                                        }))
                                        .await;
                                    return;
                                }
                            }
                            let info = session_info(&session).await;
                            let _ = inbound
                                .send(Inbound::event(Event::Tab {
                                    tab: tab_id,
                                    event: TabEvent::Info(Ok(info)),
                                }))
                                .await;
                        }));
                    }
                    Some(_) => self.tab_notice(
                        id,
                        NoticeLevel::Error,
                        "that model is not advertised; run /model to pick one",
                    ),
                    None => self.tab_notice(
                        id,
                        NoticeLevel::Warn,
                        "session is not connected yet; send a prompt first",
                    ),
                }
            }
            "status" | "stats" => {
                let mut lines = vec![format!(
                    "backend {} · model {} · mode {}",
                    tab.info.backend,
                    tab.info.model.as_deref().unwrap_or("default"),
                    tab.permission
                )];
                if name == "stats" {
                    lines.extend(tab.info.usage.iter().cloned());
                }
                self.tab_notice(id, NoticeLevel::Info, lines.join("\n"));
            }
            "thoughts" => {
                tab.show_thoughts = !tab.show_thoughts;
                let state = if tab.show_thoughts { "on" } else { "off" };
                self.tab_notice(id, NoticeLevel::Info, format!("thoughts {state}"));
            }
            "workers" | "fleet" => {
                self.refresh_workers();
                self.push_panel("workers");
            }
            "settings" => {
                self.refresh_settings();
                self.push_panel("settings");
            }
            "exit" | "quit" => {
                self.notify_ui("ui/quit", json!({"tab": id}));
            }
            "ls" => self.slash_ls(id, args),
            "read" => self.slash_read(id, args),
            "primer" => self.slash_primer(id, args),
            "role" => self.slash_role(id, args),
            "compact" => self.slash_compact(id, args),
            "subagent" => self.slash_subagent(id, args),
            "record" => self.slash_record(id, args),
            "history" => self.slash_history(id, args),
            "session" => self.slash_session(id, args),
            other => self.tab_notice(id, NoticeLevel::Error, format!("unknown command: /{other}")),
        }
    }

    // ----- per-tab sessions -------------------------------------------------

    fn connect_tab(&mut self, id: &str) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        if tab.connecting || tab.session.is_some() {
            return;
        }
        let Some(spec) = tab.spec.clone() else {
            return;
        };
        tab.connecting = true;
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        tab.done_tx = Some(done_tx);
        tab.tasks.retain(|t| !t.is_finished());
        tab.tasks.push(tokio::spawn(pump_tab_events(
            id.to_string(),
            events_rx,
            done_rx,
            spec.guard.clone(),
            self.inbound.clone(),
        )));
        let mut config = spec.config.clone();
        config.permission = tab.permission;
        tracing::info!(
            target: "mh::bridge",
            tab = %id,
            backend = %config.backend,
            model = config.model.as_deref().unwrap_or("default"),
            remote = spec.remote_addr.as_deref().unwrap_or("local"),
            "connecting agent session"
        );
        let switcher = SessionSwitcher {
            base_config: config,
            remote_addr: spec.remote_addr,
            remote_token: spec.remote_token,
            remote_tls: spec.remote_tls,
            remote_backend_override: spec.remote_backend_override,
            events_tx,
            interactive: true,
        };
        let inbound = self.inbound.clone();
        let tab_id = id.to_string();
        tab.tasks.push(tokio::spawn(async move {
            let event = match switcher.connect_initial(&spec.guard).await {
                Ok(session) => {
                    let info = session_info(&session).await;
                    TabEvent::Ready(Arc::new(session), info)
                }
                Err(err) => TabEvent::Failed(format!("{err:#}")),
            };
            let event = Event::Tab { tab: tab_id, event };
            let _ = inbound.send(Inbound::event(event)).await;
        }));
        self.emit_tab_status(id);
    }

    fn start_tab_turn(&mut self, id: &str, text: String) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let (Some(session), Some(done)) = (tab.session.clone(), tab.done_tx.clone()) else {
            return;
        };
        let (turn, permission) = (tab.turn, tab.permission);
        tab.turn_started_at = Some(Instant::now());
        tracing::info!(
            target: "mh::bridge",
            tab = %id,
            turn,
            backend = %tab.info.backend,
            model = tab.info.model.as_deref().unwrap_or("default"),
            permission = %permission,
            prompt_bytes = text.len(),
            "starting turn"
        );
        tab.tasks.retain(|t| !t.is_finished());
        let tab_id = id.to_string();
        tab.tasks.push(tokio::spawn(async move {
            *session.permission_mode().write().await = permission;
            tracing::info!(
                target: "mh::bridge",
                tab = %tab_id,
                turn,
                "sending session prompt"
            );
            let result = session.prompt(&text).await.map_err(|e| format!("{e:#}"));
            let _ = done.send((turn, result));
        }));
    }

    fn send_tab_prompt(&mut self, id: &str, text: String) -> Option<SessionEvent> {
        let tab = self.state.tabs.get_mut(id)?;
        tab.turn += 1;
        if tab.spec.is_none() {
            return Some(SessionEvent::Error {
                turn: tab.turn,
                message: "no agent session; restart `ui` without --no-connect".into(),
            });
        }
        if tab.compacting {
            // Sent once the compaction has finished.
            tab.pending_prompt = Some(text);
        } else if tab.session.is_some() {
            self.start_tab_turn(id, text);
        } else {
            tab.pending_prompt = Some(text);
            self.connect_tab(id);
        }
        None
    }

    fn cancel_tab_turn(&mut self, id: &str) -> Option<SessionEvent> {
        let tab = self.state.tabs.get_mut(id)?;
        // A prompt still waiting for the connection was never sent.
        if tab.pending_prompt.take().is_some() {
            return Some(SessionEvent::Interrupted { turn: tab.turn });
        }
        if let Some(session) = tab.session.clone() {
            tab.tasks.push(tokio::spawn(async move {
                let _ = session.cancel().await;
            }));
        }
        None
    }

    /// Mirrors each tab's permission mode into its session, including during a turn.
    async fn apply_tab_permissions(&self) {
        for tab in self.state.tabs.values() {
            if let Some(session) = &tab.session {
                let mode = session.permission_mode();
                if *mode.read().await != tab.permission {
                    *mode.write().await = tab.permission;
                }
            }
        }
    }

    fn handle_tab_event(&mut self, id: &str, event: TabEvent) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            // The tab closed meanwhile; never leave the agent waiting.
            match event {
                TabEvent::Permission { pending, .. } => {
                    let _ = pending.reply.send(PermissionDecision::Reject);
                }
                TabEvent::Ready(session, _) => {
                    self.tasks
                        .push(tokio::spawn(close_session(session, Vec::new(), false)));
                }
                TabEvent::Compacted {
                    result: Ok(Some(c)),
                    ..
                } => {
                    self.tasks
                        .push(tokio::spawn(close_session(c.session, Vec::new(), false)));
                }
                _ => {}
            }
            return;
        };
        let turn = tab.turn;
        match event {
            TabEvent::Ready(session, info) => {
                tab.connecting = false;
                let mut contention = None;
                let resumed = session.resumed_mode();
                let requested = tab
                    .spec
                    .as_mut()
                    .and_then(|s| s.config.resume_session.take());
                // A context seed continues under a new session id, which needs its own lock.
                if requested.is_some_and(|r| r != session.session_id()) {
                    tab.lock = None;
                }
                if tab.lock.is_none() {
                    let url = tab.server().unwrap_or("local").to_string();
                    match SessionLock::try_acquire_as(&url, session.session_id(), "nvim") {
                        Ok(lock) => tab.lock = Some(lock),
                        Err(err) => contention = Some(err.to_string()),
                    }
                }
                let name = session.agent_name().to_string();
                tracing::info!(
                    target: "mh::bridge",
                    tab = %id,
                    backend = %info.backend,
                    session_id = %info.session_id,
                    model = info.model.as_deref().unwrap_or("default"),
                    "agent session ready"
                );
                tab.session = Some(session);
                tab.info = info;
                let prev_status = tab.status.clone();
                let queued = tab.pending_prompt.take();
                self.sync_tab(id);
                if self
                    .state
                    .tabs
                    .get(id)
                    .is_some_and(|t| t.status == prev_status)
                {
                    self.emit_tab_status(id);
                }
                if let Some(warning) = contention {
                    self.tab_notice(id, NoticeLevel::Warn, warning);
                }
                self.tab_notice(id, NoticeLevel::Info, format!("connected to {name}"));
                if let Some(mode) = resumed {
                    self.replay_resumed(id, mode);
                }
                if let Some(text) = queued {
                    self.start_tab_turn(id, text);
                }
            }
            TabEvent::Failed(err) => {
                tab.connecting = false;
                tab.pending_prompt = None;
                let prev_status = tab.status.clone();
                tracing::error!(
                    target: "mh::bridge",
                    tab = %id,
                    error = %err,
                    "agent connection failed"
                );
                let message = format!("agent connection failed: {err} (send a prompt to retry)");
                self.tab_notice(id, NoticeLevel::Error, message.clone());
                self.feed(
                    id,
                    CoreInput::Session(SessionEvent::Error { turn, message }),
                );
                if self
                    .state
                    .tabs
                    .get(id)
                    .is_some_and(|t| t.status == prev_status)
                {
                    self.emit_tab_status(id);
                }
            }
            TabEvent::Harness(event) => self.tab_harness_event(id, event),
            TabEvent::Permission { pending, diff } => self.add_tab_approval(id, pending, diff),
            TabEvent::PromptDone { turn, result } => {
                let elapsed_ms = tab
                    .turn_started_at
                    .take()
                    .map_or(0, |started| started.elapsed().as_millis() as u64);
                let event = match result {
                    Ok(reason) if reason == "cancelled" => {
                        tracing::info!(
                            target: "mh::bridge",
                            tab = %id,
                            turn,
                            stop_reason = %reason,
                            elapsed_ms,
                            "turn finished"
                        );
                        SessionEvent::Interrupted { turn }
                    }
                    Ok(reason) => {
                        tracing::info!(
                            target: "mh::bridge",
                            tab = %id,
                            turn,
                            stop_reason = %reason,
                            elapsed_ms,
                            "turn finished"
                        );
                        SessionEvent::TurnEnd { turn }
                    }
                    Err(message) => {
                        tracing::error!(
                            target: "mh::bridge",
                            tab = %id,
                            turn,
                            elapsed_ms,
                            error = %message,
                            "turn failed"
                        );
                        SessionEvent::Error { turn, message }
                    }
                };
                if let Some(session) = &tab.session {
                    tab.info.usage = session.usage_stats().report_lines();
                }
                self.feed(id, CoreInput::Session(event));
            }
            TabEvent::Info(Ok(info)) => {
                tab.info = info;
                self.sync_tab(id);
            }
            TabEvent::Info(Err(err)) => self.tab_notice(id, NoticeLevel::Error, err),
            TabEvent::Timer(token) => self.feed(id, CoreInput::Timer(token)),
            TabEvent::Output {
                label,
                lang,
                result,
            } => match result {
                Ok(text) => {
                    let body = format!("{label}\n{}", fenced(lang, &text));
                    self.push_block(id, BlockKind::System, &body);
                    self.tab_notice(id, NoticeLevel::Info, format!("{label} finished"));
                }
                Err(err) => {
                    let message = format!("{label} failed: {err}");
                    self.push_block(id, BlockKind::Error, &message);
                    self.tab_notice(id, NoticeLevel::Error, message);
                }
            },
            TabEvent::Compacted {
                generation,
                result,
                done_tx,
            } => self.finish_compact(id, generation, result, done_tx),
        }
    }

    fn tab_harness_event(&mut self, id: &str, event: HarnessEvent) {
        let Some(tab) = self.state.tabs.get(id) else {
            return;
        };
        let turn = tab.turn;
        let finished = |status: &str| match status {
            "completed" => Some(true),
            "failed" => Some(false),
            _ => None,
        };
        let events = match event {
            HarnessEvent::AgentChunk(text) => vec![SessionEvent::TextDelta { turn, text }],
            HarnessEvent::ThoughtChunk(text) if tab.show_thoughts => {
                vec![SessionEvent::ThoughtDelta { turn, text }]
            }
            HarnessEvent::ThoughtChunk(_) => Vec::new(),
            HarnessEvent::ToolCall {
                id: call_id,
                title,
                status,
            } => {
                let mut events = vec![SessionEvent::ToolStart {
                    turn,
                    call_id: call_id.clone(),
                    title,
                }];
                if let Some(ok) = finished(&status) {
                    events.push(SessionEvent::ToolEnd { turn, call_id, ok });
                }
                events
            }
            // Output in an update replaces earlier output, so only the final one is appended.
            HarnessEvent::ToolUpdate {
                id: call_id,
                status,
                output,
                ..
            } => match status.as_deref().and_then(finished) {
                Some(ok) => {
                    let mut events = Vec::new();
                    if let Some(text) = output {
                        events.push(SessionEvent::ToolDelta {
                            turn,
                            call_id: call_id.clone(),
                            text,
                        });
                    }
                    events.push(SessionEvent::ToolEnd { turn, call_id, ok });
                    events
                }
                None => Vec::new(),
            },
            HarnessEvent::BlockedBuiltinTool { title } => {
                tracing::info!(target: "mh::bridge", "blocked built-in tool: {title}");
                Vec::new()
            }
            HarnessEvent::HarnessToolExecuted {
                name,
                summary,
                is_error,
            } => {
                tracing::info!(target: "mh::bridge", is_error, "{name}: {summary}");
                Vec::new()
            }
            HarnessEvent::Status(status) => {
                tracing::info!(target: "mh::bridge", "{status}");
                Vec::new()
            }
            // Not fatal for the turn, so it must not become `SessionEvent::Error`.
            HarnessEvent::Error(err) => {
                self.tab_notice(id, NoticeLevel::Error, err);
                Vec::new()
            }
            // The event pump turns these into `TabEvent::Permission`.
            HarnessEvent::PermissionPrompt(pending) => {
                let diff = DiffData {
                    path: pending.title.clone(),
                    new: pending.summary.clone(),
                    ..DiffData::default()
                };
                self.add_tab_approval(id, pending, diff);
                Vec::new()
            }
        };
        for event in events {
            self.feed(id, CoreInput::Session(event));
        }
    }

    // ----- per-tab approvals ------------------------------------------------

    fn add_tab_approval(&mut self, id: &str, pending: PendingPermission, diff: DiffData) {
        let expires = Instant::now() + self.cfg.approval_ttl;
        let Some(tab) = self.state.tabs.get_mut(id) else {
            let _ = pending.reply.send(PermissionDecision::Reject);
            return;
        };
        if tab.approvals.len() >= MAX_APPROVALS {
            let _ = pending.reply.send(PermissionDecision::Reject);
            self.tab_notice(
                id,
                NoticeLevel::Error,
                "approval queue full; request rejected",
            );
            return;
        }
        tab.next_approval += 1;
        let view = ApprovalView {
            id: tab.next_approval,
            tool: pending.kind.clone().unwrap_or_else(|| "tool".into()),
            summary: pending.title.clone(),
            diff_hash: Some(diff_hash(&diff)),
            diff_path: Some(diff.path.clone()),
        };
        let turn = tab.turn;
        tab.approvals.insert(
            view.id,
            TabApproval {
                view: view.clone(),
                diff,
                pending,
                expires,
            },
        );
        self.state.dirty(Panel::Approvals);
        self.feed(
            id,
            CoreInput::Session(SessionEvent::ApprovalRequested { turn, view }),
        );
    }

    fn reply_approval(&mut self, id: &str, approval: u64, decision: &ApprovalDecision) {
        let Some(a) = self
            .state
            .tabs
            .get_mut(id)
            .and_then(|t| t.approvals.remove(&approval))
        else {
            return;
        };
        let reply = match decision {
            ApprovalDecision::AllowOnce => approve_decision(&a.pending, ApproveScope::Once),
            ApprovalDecision::AllowSession => approve_decision(&a.pending, ApproveScope::Session),
            // Edited content cannot be delivered to the agent; `approval/decide` refuses it.
            ApprovalDecision::AllowEdited { .. } | ApprovalDecision::Deny => {
                PermissionDecision::Reject
            }
        };
        tracing::info!(target: "mh::bridge", tab = id, "approval `{}`: {reply:?}", a.view.summary);
        self.state.dirty(Panel::Approvals);
        if a.pending.reply.send(reply).is_err() {
            self.tab_notice(
                id,
                NoticeLevel::Warn,
                "the agent no longer waits for this approval",
            );
        }
    }

    fn expire_tab_approvals(&mut self) {
        let now = Instant::now();
        let expired: Vec<(String, ApprovalView)> = self
            .state
            .tabs
            .iter()
            .flat_map(|(id, tab)| {
                tab.approvals
                    .values()
                    .filter(|a| a.expires <= now)
                    .map(|a| (id.clone(), a.view.clone()))
            })
            .collect();
        for (tab, view) in expired {
            self.tab_notice(
                &tab,
                NoticeLevel::Warn,
                format!("approval for `{}` expired", view.summary),
            );
            self.feed(
                &tab,
                CoreInput::Cmd(ReplCommand::DecideApproval {
                    id: view.id,
                    shown_hash: view.diff_hash,
                    decision: ApprovalDecision::Deny,
                }),
            );
            // In case the core no longer tracked it.
            self.reply_approval(&tab, view.id, &ApprovalDecision::Deny);
        }
    }

    fn decide(&mut self, id: &str, params: &Value) -> Result<Value, RpcError> {
        let stale = || {
            (
                ERR_STALE_APPROVAL,
                "unknown or expired approval id; refresh the approvals panel".to_string(),
            )
        };
        let raw = params
            .get("id")
            .or_else(|| params.get("approval_id"))
            .ok_or_else(|| invalid_params("missing `id`"))?;
        let approval = raw
            .as_u64()
            .or_else(|| {
                raw.as_str()?
                    .strip_prefix(&format!("ap_{id}_"))?
                    .parse()
                    .ok()
            })
            .ok_or_else(stale)?;
        let shown = match opt_str(params, "shown")? {
            Some(hash) => Some(hash),
            None => opt_str(params, "shown_hash")?,
        };
        let decision = req_str(params, "decision")?;
        self.expire_tab_approvals();
        let tab = self.state.tabs.get_mut(id).ok_or_else(stale)?;
        let pending = tab.approvals.get(&approval).ok_or_else(stale)?;
        let decision = match decision {
            "AllowOnce" | "allow_once" => ApprovalDecision::AllowOnce,
            "AllowSession" | "allow_session" => ApprovalDecision::AllowSession,
            "Deny" | "deny" => ApprovalDecision::Deny,
            "AllowEdited" | "allow_edited" => {
                // The permission reply cannot carry replacement content. Approving would run
                // the original, so only an unchanged "edit" is accepted.
                if req_str(params, "content")? != pending.diff.new {
                    return Err((
                        ERR_DENIED,
                        "this agent cannot apply edited content; deny and describe the change, or allow the original".into(),
                    ));
                }
                ApprovalDecision::AllowOnce
            }
            other => {
                return Err(invalid_params(format!(
                    "unknown decision `{other}`; use AllowOnce, AllowSession, AllowEdited or Deny"
                )));
            }
        };
        let effects = tab.core.handle(CoreInput::Cmd(ReplCommand::DecideApproval {
            id: approval,
            shown_hash: shown.map(str::to_string),
            decision,
        }));
        let accepted = effects
            .iter()
            .any(|e| matches!(e, Effect::ReplyApproval { .. }));
        self.run_effects(id, effects);
        if accepted {
            Ok(json!({"ok": true}))
        } else {
            Err((
                ERR_STALE_HASH,
                "the shown diff does not match the pending request; review it again".into(),
            ))
        }
    }

    // ----- tab methods ------------------------------------------------------

    fn require_tab(&self, params: &Value) -> Result<String, RpcError> {
        let id = req_str(params, "tab")?;
        if self.state.tabs.contains_key(id) {
            Ok(id.to_string())
        } else {
            Err(invalid_params(format!(
                "unknown tab `{id}`; open one with tab/open"
            )))
        }
    }

    fn tab_method(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        if !TAB_METHODS.contains(&method) {
            return Err((ERR_METHOD_NOT_FOUND, format!("method not found: {method}")));
        }
        match method {
            "tab/open" => return self.tab_open(params),
            "panel/action" => return self.panel_action(params),
            m if m.starts_with("log/") => return self.log_method(m, params),
            m if m.starts_with("cast/") => return self.cast_method(m, params),
            m if m.starts_with("shell/") => return self.shell_method(m, params),
            "sessions/list" => return self.sessions_list(params),
            "sessions/preview" => return self.sessions_preview(params),
            "sessions/resume" => return self.sessions_resume(params),
            _ => {}
        }
        let id = self.require_tab(params)?;
        match method {
            "tab/close" => self.tab_close(&id),
            "tab/focus" => {
                self.state.active_tab = id;
                self.state.dirty(Panel::Settings);
                Ok(json!({"ok": true}))
            }
            "repl/submit" => {
                let text = req_str(params, "text")?;
                if text.trim().is_empty() {
                    return Err(invalid_params("prompt is empty"));
                }
                if text.len() > MAX_PROMPT_BYTES {
                    return Err(invalid_params("prompt exceeds 64 KiB; split it"));
                }
                if let Some(tab) = self.state.tabs.get_mut(&id) {
                    tab.slash_alias = text.split_whitespace().next().map(str::to_string);
                }
                self.feed(&id, CoreInput::Cmd(ReplCommand::Submit(text.to_string())));
                Ok(json!({"accepted": true}))
            }
            "repl/cancel" => {
                self.feed(&id, CoreInput::Cmd(ReplCommand::Cancel));
                Ok(json!({"ok": true}))
            }
            "repl/complete" => {
                let line = req_str(params, "line")?;
                let cursor = u64_param(params, &["cursor"])
                    .map_or(line.len(), |c| usize::try_from(c).unwrap_or(usize::MAX));
                let tab = &self.state.tabs[&id];
                let done = tab
                    .core
                    .completer()
                    .complete(line, cursor, tab.core.catalog());
                let items: Vec<Value> = done
                    .items
                    .iter()
                    .map(|i| json!({"word": i.insert, "description": i.description, "takes_arg": i.takes_arg}))
                    .collect();
                Ok(json!({"start": done.start, "end": done.end, "items": items,
                          "path_prefix": done.path_prefix}))
            }
            "approval/decide" => self.decide(&id, params),
            "ui/pick_result" => {
                let pick_id = u64_param(params, &["pick_id", "picker_id"])
                    .ok_or_else(|| invalid_params("missing `pick_id`"))?;
                let cancelled = params.get("cancelled").and_then(Value::as_bool) == Some(true);
                let value = match opt_str(params, "value")? {
                    Some(v) => Some(v),
                    None => opt_str(params, "selected")?,
                }
                .filter(|_| !cancelled)
                .map(str::to_string);
                if let Some(tab) = self.state.tabs.get_mut(&id)
                    && tab.session_pick == Some(pick_id)
                {
                    tab.session_pick = None;
                    tab.pick = None;
                    if let Some(session) = value
                        && let Err(err) = self.resume_in_tab(&id, &session)
                    {
                        self.tab_notice(&id, NoticeLevel::Error, err);
                    }
                    return Ok(json!({"ok": true}));
                }
                if let Some(tab) = self.state.tabs.get_mut(&id)
                    && tab.pick == Some(pick_id)
                {
                    tab.pick = None;
                }
                self.feed(
                    &id,
                    CoreInput::Cmd(ReplCommand::PickResult { pick_id, value }),
                );
                Ok(json!({"ok": true}))
            }
            "view/resync" => {
                self.view_resync(&id);
                Ok(json!({"ok": true}))
            }
            // `TAB_METHODS` and this match list the same names.
            other => Err((ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))),
        }
    }

    fn view_resync(&mut self, id: &str) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        tab.rev += 1;
        let snapshot = tab.core.snapshot();
        let blocks: Vec<Value> = merged_blocks(&snapshot.blocks, &tab.local_blocks)
            .into_iter()
            .map(|b| {
                json!({"id": b.id, "kind": b.kind, "title": b.title, "text": b.text,
                       "status": b.status, "finished": b.status.is_some()})
            })
            .collect();
        let params = json!({
            "tab": id,
            "rev": tab.rev,
            "blocks": blocks,
            "history": tab.history,
            "catalog": catalog_json(id, &snapshot.catalog),
            "status": tab.status_json(),
        });
        self.notify_ui("view/snapshot", params);
        self.announce_tab(id);
    }

    /// Builds the session settings of a new tab from `tab/open` parameters.
    fn tab_spec(&self, params: &Value) -> Result<Option<SessionSpec>, RpcError> {
        let profile = opt_str(params, "profile")?;
        let server = opt_str(params, "server")?;
        let session = opt_str(params, "session")?;
        let cwd = opt_str(params, "cwd")?;
        if opt_str(params, "worker")?.is_some() {
            return Err((
                ERR_DENIED,
                "tabs cannot target a fleet worker yet; use open_shell on that worker".into(),
            ));
        }
        let Some(mut spec) = self.cfg.session.clone() else {
            if profile.or(server).or(session).or(cwd).is_some() {
                return Err((
                    ERR_DENIED,
                    "no agent session; restart `ui` without --no-connect".into(),
                ));
            }
            return Ok(None);
        };
        let normalize = crate::fleet::ctl::normalize_fleet_server_addr;
        match (profile, server) {
            (Some(_), Some(_)) => {
                return Err(invalid_params("give `profile` or `server`, not both"));
            }
            (Some(name), None) => {
                let store = load_profiles(&default_profiles_path())
                    .map_err(|e| invalid_params(format!("{e:#}")))?;
                let p = store.profiles.get(name).ok_or_else(|| {
                    invalid_params(format!(
                        "unknown profile `{name}`; add it with `fleet login`"
                    ))
                })?;
                spec.remote_addr = Some(normalize(&p.server));
                spec.remote_token = p.token.clone();
                let tls = TlsClientOptions {
                    enabled: p.tls,
                    ca_cert: p.ca_cert.clone(),
                    server_name: None,
                    insecure_skip_verify: p.tls_insecure,
                };
                spec.remote_tls = tls.is_enabled().then_some(tls);
            }
            (None, Some(server)) => {
                let addr = normalize(server);
                // The configured token belongs to the configured server only.
                if spec.remote_addr.as_ref() != Some(&addr) {
                    spec.remote_token = None;
                }
                spec.remote_addr = Some(addr);
            }
            (None, None) => {}
        }
        if let Some(cwd) = cwd {
            let allow = spec.config.allow_outside_workspace;
            let guard = spec
                .guard
                .resolve_existing(cwd)
                .and_then(|dir| WorkspaceGuard::new(dir, allow))
                .map_err(|e| invalid_params(format!("bad cwd: {e:#}")))?;
            spec.config.cwd = guard.root().to_path_buf();
            spec.guard = guard;
        }
        spec.config.resume_session = session.map(str::to_string);
        Ok(Some(spec))
    }

    fn tab_open(&mut self, params: &Value) -> Result<Value, RpcError> {
        if self.state.tabs.len() >= MAX_TABS {
            return Err((ERR_DENIED, "too many tabs; close one first".into()));
        }
        let spec = self.tab_spec(params)?;
        let profile = opt_str(params, "profile")?.map(str::to_string);
        let mut tab = TabState::new(spec, profile);
        if let Some(session) = opt_str(params, "session")? {
            let url = tab.server().unwrap_or("local");
            tab.lock = Some(
                SessionLock::try_acquire_as(url, session, "nvim")
                    .map_err(|e| (ERR_DENIED, e.to_string()))?,
            );
        }
        let id = format!("t{}", self.state.next_tab);
        self.state.next_tab += 1;
        let root = tab
            .spec
            .as_ref()
            .map(|s| s.guard.root().display().to_string());
        self.state.tabs.insert(id.clone(), tab);
        self.state.active_tab = id.clone();
        self.announce_tab(&id);
        self.connect_tab(&id);
        Ok(json!({"tab": id, "workspace_root": root}))
    }

    /// Cancels the turn, releases the lock and removes the tab.
    fn tab_close(&mut self, id: &str) -> Result<Value, RpcError> {
        self.feed(id, CoreInput::Cmd(ReplCommand::Cancel));
        if let Some(mut tab) = self.state.tabs.remove(id) {
            for (_, a) in std::mem::take(&mut tab.approvals) {
                let _ = a.pending.reply.send(PermissionDecision::Reject);
            }
            drop(tab.lock.take());
            let recorder = tab.recorder.take();
            if let Some(recorder) = recorder {
                // The tab is gone, so a failure can only be logged.
                if let Err(err) = finish_recording(recorder) {
                    tracing::warn!(target: "mh::bridge", "recording not saved: {err:#}");
                }
            }
            match tab.session.take() {
                // The cancel queued above may be aborted, so `close_session` repeats it.
                Some(session) => {
                    let busy = tab.status.busy;
                    let tasks = std::mem::take(&mut tab.tasks);
                    self.tasks
                        .push(tokio::spawn(close_session(session, tasks, busy)));
                }
                None => tab.tasks.iter().for_each(JoinHandle::abort),
            }
        }
        self.state.casts.retain(|_, c| c.tab.as_deref() != Some(id));
        self.state.shells.retain(|_, s| s.tab != id);
        if self.state.active_tab == id {
            self.state.active_tab = self.state.tabs.keys().next().cloned().unwrap_or_default();
        }
        if self.log_tab.as_deref() == Some(id) {
            self.log_tab = Some(self.state.active_tab.clone());
        }
        self.state.dirty(Panel::Approvals);
        Ok(json!({"ok": true, "active": self.state.active_tab}))
    }

    async fn shutdown_tabs(&mut self) {
        for (_, mut tab) in std::mem::take(&mut self.state.tabs) {
            for (_, a) in std::mem::take(&mut tab.approvals) {
                let _ = a.pending.reply.send(PermissionDecision::Reject);
            }
            let tasks = std::mem::take(&mut tab.tasks);
            if let Some(recorder) = tab.recorder.take()
                && let Err(err) = finish_recording(recorder)
            {
                tracing::warn!(target: "mh::bridge", "recording not saved: {err:#}");
            }
            match tab.session.take() {
                Some(session) => close_session(session, tasks, tab.status.busy).await,
                None => tasks.iter().for_each(JoinHandle::abort),
            }
        }
    }

    // ----- logs -------------------------------------------------------------

    fn push_log(&mut self, method: &str, mut params: Value) {
        if let Some(tab) = &self.log_tab
            && let Some(obj) = params.as_object_mut()
        {
            obj.insert("tab".into(), json!(tab));
        }
        self.notify_ui(method, params);
    }

    /// Logs are the lossy lane: while the writer is behind they stay in the forwarder.
    fn flush_logs(&mut self) {
        if !self.state.initialized
            || !(self.state.native || self.log_tab.is_some())
            || self.outbox.len() >= OUTBOX_PATCH_LIMIT
        {
            return;
        }
        let Some(logs) = self.logs.as_mut() else {
            return;
        };
        logs.drain(Instant::now());
        for (method, params) in logs.take(Instant::now()) {
            self.push_log(method, params);
        }
    }

    fn log_method(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let limit = u64_param(params, &["limit"])
            .and_then(|l| usize::try_from(l).ok())
            .unwrap_or(DEFAULT_LOG_SNAPSHOT);
        let Some(logs) = self.logs.as_mut() else {
            return Err((
                ERR_DENIED,
                "diagnostics are not installed in this process".into(),
            ));
        };
        let snapshot = match method {
            "log/subscribe" => {
                let mut filter = params.clone();
                if let Some(obj) = filter.as_object_mut() {
                    obj.retain(|k, v| {
                        matches!(k.as_str(), "min_level" | "targets" | "grep") && !v.is_null()
                    });
                }
                let subscription: LogSubscription = serde_json::from_value(filter)
                    .map_err(|e| invalid_params(format!("bad log filter: {e}")))?;
                logs.subscribe(subscription);
                self.log_tab = Some(
                    opt_str(params, "tab")?
                        .unwrap_or(&self.state.active_tab)
                        .to_string(),
                );
                Some(logs.snapshot(limit))
            }
            "log/resync" => Some(logs.snapshot(limit)),
            "log/unsubscribe" => {
                logs.unsubscribe();
                None
            }
            "log/clear" => {
                logs.clear();
                Some(logs.snapshot(limit))
            }
            "log/export" => {
                let path = PathBuf::from(req_str(params, "path")?);
                if !path.is_absolute() {
                    return Err(invalid_params("`path` must be absolute"));
                }
                let json = params.get("json").and_then(Value::as_bool) == Some(true);
                let written = logs.export(&path, json).map_err(|e| {
                    (
                        ERR_DENIED,
                        format!("cannot export (choose a new file name): {e}"),
                    )
                })?;
                return Ok(json!({"records": written, "path": path.display().to_string()}));
            }
            "log/get" => {
                let seq =
                    u64_param(params, &["seq"]).ok_or_else(|| invalid_params("missing `seq`"))?;
                let record = logs
                    .get(seq)
                    .ok_or_else(|| invalid_params("that record is no longer retained"))?;
                return Ok(json!({ "record": record.as_ref() }));
            }
            other => return Err((ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))),
        };
        if let Some(snapshot) = snapshot {
            self.push_log("log/snapshot", snapshot);
        }
        Ok(json!({"ok": true}))
    }

    // ----- sidebar panels ---------------------------------------------------

    fn panel_lines(&self, panel: &str) -> Option<Vec<String>> {
        let rendered = |p| self.state.render(p).into_iter().map(|l| l.text).collect();
        Some(match panel {
            "workers" => rendered(Panel::Workers),
            "settings" => {
                let tab = self.state.tabs.get(&self.state.active_tab)?;
                let or_default = |v: &Option<String>| v.clone().unwrap_or_else(|| "default".into());
                let mut lines = vec![
                    format!("backend:    {}", tab.info.backend),
                    format!("model:      {}", or_default(&tab.info.model)),
                    format!("reasoning:  {}", or_default(&tab.info.reasoning)),
                    format!("permission: {}", tab.permission),
                    String::new(),
                    "# usage".into(),
                ];
                lines.extend(tab.info.usage.iter().cloned());
                lines.extend([String::new(), "# settings.json".into()]);
                lines.extend(self.state.settings.iter().cloned());
                lines
            }
            "servers" => server_lines(),
            "recordings" => recording_lines(),
            "approvals" => {
                let mut lines: Vec<String> = self
                    .state
                    .tabs
                    .iter()
                    .flat_map(|(id, tab)| {
                        tab.approvals.values().map(move |a| {
                            format!(
                                "{}  [{}]  {}",
                                approval_wire_id(id, a.view.id),
                                a.view.tool,
                                a.view.summary.replace(['\n', '\r'], " ")
                            )
                        })
                    })
                    .collect();
                lines.extend(
                    self.state
                        .approvals
                        .iter()
                        .map(|a| format!("{}  {}", a.id, a.title.replace(['\n', '\r'], " "))),
                );
                if lines.is_empty() {
                    lines.push("# nothing pending".into());
                }
                lines
            }
            "debug" => match &self.logs {
                Some(logs) => {
                    let stats = logs.stats();
                    vec![format!(
                        "errors {}  warnings {}  records {}",
                        stats["error"], stats["warn"], stats["total"]
                    )]
                }
                None => vec!["# diagnostics are not installed".into()],
            },
            _ => return None,
        })
    }

    fn push_panel(&mut self, panel: &str) {
        if let Some(lines) = self.panel_lines(panel) {
            let tab = self.state.active_tab.clone();
            self.notify_ui(
                "panel/update",
                json!({"tab": tab, "panel": panel, "lines": lines}),
            );
        }
    }

    fn panel_action(&mut self, params: &Value) -> Result<Value, RpcError> {
        let panel = req_str(params, "panel")?;
        match panel {
            "workers" => self.refresh_workers(),
            "settings" => self.refresh_settings(),
            _ => {}
        }
        let lines = self.panel_lines(panel).ok_or_else(|| {
            invalid_params(format!(
                "unknown panel `{panel}`; use workers, servers, approvals, recordings, debug or settings"
            ))
        })?;
        let tab = opt_str(params, "tab")?.map_or_else(|| self.state.active_tab.clone(), Into::into);
        self.notify_ui(
            "panel/update",
            json!({"tab": tab, "panel": panel, "lines": lines}),
        );
        Ok(json!({"panel": panel, "lines": lines}))
    }
}

// ---------------------------------------------------------------------------
// Cast playback and PTY shells
// ---------------------------------------------------------------------------

/// Optional client-chosen id of a cast or shell.
fn media_id(params: &Value) -> Result<Option<&str>, RpcError> {
    let id = opt_str(params, "id")?;
    if let Some(id) = id
        && (id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
    {
        return Err(invalid_params(
            "`id` must be 1-64 characters of letters, digits, `.`, `_` or `-`",
        ));
    }
    Ok(id)
}

fn cast_hud_json(id: &str, entry: &CastPlayerEntry) -> Value {
    let hud = entry.player.hud_state();
    let passed = entry
        .player
        .markers()
        .iter()
        .filter(|m| m.time <= hud.elapsed + 1e-9)
        .count();
    json!({
        "id": id,
        "tab": entry.tab,
        "playing": hud.playing,
        "paused": !hud.playing,
        "position": hud.elapsed,
        "elapsed": hud.elapsed,
        "duration": hud.duration,
        "speed": hud.speed,
        "idle_limit": hud.idle_limit,
        "markers_count": hud.markers_count,
        // 1-based index of the last marker at or before the position; 0 before the first.
        "marker_index": passed,
        "width": hud.width,
        "height": hud.height,
        "clipped": hud.clipped,
    })
}

/// The marker list only changes on open, so periodic HUD updates omit it.
fn with_markers(mut hud: Value, player: &CastPlayer) -> Value {
    hud["markers"] = player
        .markers()
        .iter()
        .take(MAX_CAST_MARKERS)
        .map(|m| json!({"time": m.time, "label": m.label}))
        .collect();
    hud
}

fn cast_frame_json(id: &str, tab: Option<&str>, frame: &CastFrame) -> Value {
    json!({
        "id": id,
        "tab": tab,
        "b64": frame.base64(),
        "position": frame.elapsed,
        "duration": frame.duration,
    })
}

/// Forwards PTY events to the actor. It holds the relay only while polling, so removing
/// the map entry is enough to tear the shell down.
async fn pump_shell(
    relay: Weak<PtyRelay>,
    id: String,
    serial: u64,
    tx: mpsc::Sender<ShellMessage>,
) {
    let message = |event| ShellMessage {
        id: id.clone(),
        serial,
        event,
    };
    loop {
        let Some(strong) = relay.upgrade() else {
            return;
        };
        let mut data = Vec::new();
        let mut exit = None;
        while data.len() < SHELL_CHUNK_BYTES {
            match strong.try_next_output() {
                Some(PtyEvent::Output(bytes)) => data.extend_from_slice(&bytes),
                Some(PtyEvent::Exit(code)) => {
                    exit = Some(code);
                    break;
                }
                None => break,
            }
        }
        drop(strong);
        let idle = data.is_empty() && exit.is_none();
        if !data.is_empty() && tx.send(message(PtyEvent::Output(data))).await.is_err() {
            return;
        }
        if let Some(code) = exit {
            let _ = tx.send(message(PtyEvent::Exit(code))).await;
            return;
        }
        if idle {
            tokio::time::sleep(SHELL_POLL_INTERVAL).await;
        }
    }
}

impl UiActor {
    fn next_media_serial(&mut self) -> u64 {
        self.state.next_media += 1;
        self.state.next_media
    }

    /// Workspace of a tab, falling back to the one the bridge was started with.
    fn workspace_guard(&self, tab: &str) -> Option<&WorkspaceGuard> {
        self.state
            .tabs
            .get(tab)
            .and_then(|t| t.spec.as_ref())
            .or(self.cfg.session.as_ref())
            .map(|s| &s.guard)
    }

    /// Accepts a recording inside the workspace or inside the recording directories.
    /// Relative names are looked up in the workspace first.
    fn resolve_cast(&self, tab: &str, raw: &str) -> Result<PathBuf, RpcError> {
        let stores: Vec<PathBuf> = self
            .cfg
            .data_dir
            .iter()
            .flat_map(|d| [d.join("recordings"), d.join("cache/casts")])
            .filter_map(|d| d.canonicalize().ok())
            .collect();
        let expanded = match (raw.strip_prefix("~/"), std::env::var_os("HOME")) {
            (Some(rest), Some(home)) => PathBuf::from(home)
                .join(rest)
                .to_string_lossy()
                .into_owned(),
            _ => raw.to_string(),
        };
        let workspace = self.workspace_guard(tab).map(|g| g.root().to_path_buf());
        let mut denied = None;
        let mut failure = None;
        for root in workspace.iter().chain(&stores) {
            match PathConfiner::new(root).and_then(|c| c.resolve(&expanded)) {
                Ok(ConfinedPath::InsideWorkspace(path)) => return Ok(path),
                Ok(ConfinedPath::OutsideWorkspace(path)) => {
                    if stores.iter().any(|s| path.starts_with(s)) {
                        return Ok(path);
                    }
                    denied = Some(path);
                }
                Err(err) => failure = Some(err.to_string()),
            }
        }
        if let Some(path) = denied {
            return Err((
                ERR_DENIED,
                format!(
                    "{} is outside the workspace; copy it into ~/.mini_harness/recordings/",
                    path.display()
                ),
            ));
        }
        Err(invalid_params(failure.unwrap_or_else(|| {
            "no recording directory; put the file in ~/.mini_harness/recordings/".into()
        })))
    }

    /// The addressed player, or without `id` the newest one (preferring the tab's own).
    fn target_cast(&self, params: &Value) -> Result<Option<String>, RpcError> {
        if let Some(id) = media_id(params)? {
            return Ok(self.state.casts.contains_key(id).then(|| id.to_string()));
        }
        let tab = opt_str(params, "tab")?;
        Ok(self
            .state
            .casts
            .iter()
            .max_by_key(|(_, c)| (tab.is_some() && c.tab.as_deref() == tab, c.serial))
            .map(|(id, _)| id.clone()))
    }

    fn cast_method(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "cast/open" => self.cast_open(params),
            "cast/ctl" => self.cast_ctl(params),
            "cast/close" => {
                let closed = self
                    .target_cast(params)?
                    .and_then(|id| self.state.casts.remove(&id))
                    .is_some();
                Ok(json!({"ok": true, "closed": closed}))
            }
            other => Err((ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))),
        }
    }

    fn cast_open(&mut self, params: &Value) -> Result<Value, RpcError> {
        let requested = media_id(params)?;
        let tab = opt_str(params, "tab")?.map(str::to_string);
        // Without `path`, the id names a recording.
        let raw = match (opt_str(params, "path")?, requested) {
            (Some(path), _) => path.to_string(),
            (None, Some(id)) if id.ends_with(".cast") => id.to_string(),
            (None, Some(id)) => format!("{id}.cast"),
            (None, None) => return Err(invalid_params("give `path` or the `id` of a recording")),
        };
        if requested.is_some_and(|id| self.state.casts.contains_key(id)) {
            return Err(invalid_params(
                "that cast id is already open; cast/close it first",
            ));
        }
        if self.state.casts.len() >= MAX_CASTS {
            return Err((
                ERR_DENIED,
                "too many open recordings; close one first".into(),
            ));
        }
        let path = self.resolve_cast(tab.as_deref().unwrap_or(&self.state.active_tab), &raw)?;
        let title = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("cast")
            .to_string();
        let mut player = CastPlayer::load(&path).map_err(|e| invalid_params(format!("{e:#}")))?;
        let serial = self.next_media_serial();
        let id = requested.map_or_else(|| format!("c{serial}"), str::to_string);
        player.play();
        let first = player.tick(0.0);
        let now = Instant::now();
        let entry = CastPlayerEntry {
            player,
            tab,
            serial,
            last_tick: now,
            last_hud: now,
        };
        let hud = with_markers(cast_hud_json(&id, &entry), &entry.player);
        // Before `cast/hud`/`cast/frame`, so the client has a player to route them to.
        self.notify_ui(
            "cast/opened",
            json!({
                "id": &id,
                "width": hud["width"].clone(),
                "height": hud["height"].clone(),
                "duration": hud["duration"].clone(),
                "title": title,
            }),
        );
        self.notify_ui("cast/hud", hud.clone());
        if let Some(frame) = first.filter(|f| !f.data.is_empty()) {
            self.notify_ui(
                "cast/frame",
                cast_frame_json(&id, entry.tab.as_deref(), &frame),
            );
        }
        self.state.casts.insert(id, entry);
        Ok(hud)
    }

    /// Accepts `op` and also the `action` names cast.lua emits (`pause`, `seek`, `speed`,
    /// `marker`).
    fn cast_ctl(&mut self, params: &Value) -> Result<Value, RpcError> {
        let op = match opt_str(params, "op")? {
            Some(op) => op,
            None => req_str(params, "action")?,
        };
        let value = params.get("value").filter(|v| !v.is_null());
        let number = |v: Option<&Value>| {
            v.and_then(Value::as_f64)
                .ok_or_else(|| invalid_params(format!("`{op}` needs a numeric `value`")))
        };
        let id = self.target_cast(params)?;
        let Some((id, entry)) = id.and_then(|id| self.state.casts.get_mut(&id).map(|e| (id, e)))
        else {
            return Err(invalid_params("no such cast; open it with cast/open"));
        };
        let player = &mut entry.player;
        let frame = match op {
            "toggle_pause" => {
                player.toggle_pause();
                None
            }
            "play" => {
                player.play();
                None
            }
            "pause" => {
                if value.and_then(Value::as_bool) == Some(false) {
                    player.play();
                } else {
                    player.pause();
                }
                None
            }
            "seek" => Some(player.seek(number(value)?)),
            "seek_relative" => Some(player.seek_relative(number(value)?)),
            // The cast saturates to 0..=100.
            "seek_percent" => Some(player.seek_percent(number(value)?.clamp(0.0, 100.0) as u8)),
            "speed" => {
                player.set_speed(number(value)?);
                None
            }
            "next_marker" => player.next_marker(),
            "prev_marker" => player.prev_marker(),
            "marker" => Some(player.seek(number(value.and_then(|v| v.get("position")))?)),
            _ => {
                return Err(invalid_params(
                    "unknown op; use toggle_pause, play, pause, seek, seek_relative, seek_percent, speed, next_marker or prev_marker",
                ));
            }
        };
        let now = Instant::now();
        entry.last_tick = now;
        entry.last_hud = now;
        let hud = cast_hud_json(&id, entry);
        let frame = frame.map(|f| cast_frame_json(&id, entry.tab.as_deref(), &f));
        if let Some(frame) = frame {
            self.notify_ui("cast/frame", frame);
        }
        self.notify_ui("cast/hud", hud.clone());
        Ok(hud)
    }

    fn tick_casts(&mut self, now: Instant) {
        let mut out = Vec::new();
        for (id, entry) in &mut self.state.casts {
            if !entry.player.is_playing() {
                continue;
            }
            let dt = now.saturating_duration_since(entry.last_tick);
            entry.last_tick = now;
            if let Some(frame) = entry.player.tick(dt.as_secs_f64())
                && !frame.data.is_empty()
            {
                out.push((
                    "cast/frame",
                    cast_frame_json(id, entry.tab.as_deref(), &frame),
                ));
            }
            // The final HUD reports that playback stopped.
            if !entry.player.is_playing()
                || now.saturating_duration_since(entry.last_hud) >= CAST_HUD_INTERVAL
            {
                entry.last_hud = now;
                out.push(("cast/hud", cast_hud_json(id, entry)));
            }
        }
        for (method, params) in out {
            self.notify_ui(method, params);
        }
    }

    fn shell_method(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        if method == "shell/open" {
            return self.shell_open(params);
        }
        let id = media_id(params)?.ok_or_else(|| invalid_params("missing `id`"))?;
        if method == "shell/close" {
            let closed = self.state.shells.remove(id).is_some();
            return Ok(json!({"ok": true, "closed": closed}));
        }
        let shell = self
            .state
            .shells
            .get(id)
            .ok_or_else(|| invalid_params("no such shell; open one with /shell"))?;
        match method {
            "shell/input" => {
                let mut bytes = opt_str(params, "data")?
                    .unwrap_or_default()
                    .as_bytes()
                    .to_vec();
                if let Some(encoded) = opt_str(params, "b64")? {
                    bytes.extend(
                        b64_decode(encoded)
                            .ok_or_else(|| invalid_params("`b64` is not valid base64"))?,
                    );
                }
                if bytes.len() > MAX_SHELL_INPUT_BYTES {
                    return Err(invalid_params("input exceeds 64 KiB; paste it in parts"));
                }
                shell.input.try_send(bytes).map_err(|_| {
                    (
                        ERR_DENIED,
                        "the shell is not reading input; wait, or close it and open a new one"
                            .to_string(),
                    )
                })?;
            }
            "shell/resize" => {
                let size = |key: &str| {
                    u64_param(params, &[key])
                        .map(|v| u16::try_from(v).unwrap_or(u16::MAX))
                        .ok_or_else(|| invalid_params(format!("missing `{key}`")))
                };
                shell
                    .relay
                    .resize(size("cols")?, size("rows")?)
                    .map_err(|e| (ERR_DENIED, format!("{e:#}")))?;
            }
            other => return Err((ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))),
        }
        Ok(json!({"ok": true}))
    }

    /// `record_cast` is `true` or a bare file name; recordings never leave their directory.
    fn shell_recording(&self, params: &Value, serial: u64) -> Result<Option<PathBuf>, RpcError> {
        let name = match params.get("record_cast") {
            None | Some(Value::Null | Value::Bool(false)) => return Ok(None),
            Some(Value::Bool(true)) => {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                format!("shell-{secs}-{}-{serial}.cast", std::process::id())
            }
            Some(Value::String(name))
                if name.ends_with(".cast")
                    && Path::new(name)
                        .file_name()
                        .is_some_and(|f| f == name.as_str()) =>
            {
                name.clone()
            }
            Some(_) => {
                return Err(invalid_params(
                    "`record_cast` must be true or a file name ending in .cast",
                ));
            }
        };
        let dir = self
            .cfg
            .data_dir
            .as_ref()
            .ok_or_else(|| (ERR_DENIED, "HOME is not set; cannot record".to_string()))?
            .join("recordings");
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&dir)
            .map_err(|e| (ERR_DENIED, format!("cannot create {}: {e}", dir.display())))?;
        let path = dir.join(name);
        if path.symlink_metadata().is_ok() {
            return Err((
                ERR_DENIED,
                "that recording exists; choose a new file name".into(),
            ));
        }
        Ok(Some(path))
    }

    fn shell_open(&mut self, params: &Value) -> Result<Value, RpcError> {
        let requested = media_id(params)?;
        let tab = opt_str(params, "tab")?
            .unwrap_or(&self.state.active_tab)
            .to_string();
        let Some(state) = self.state.tabs.get(&tab) else {
            return Err(invalid_params(format!(
                "unknown tab `{tab}`; open one with tab/open"
            )));
        };
        if state.server().is_some() {
            return Err((
                ERR_DENIED,
                "this tab is on a remote server and shells run locally; use a local tab".into(),
            ));
        }
        if requested.is_some_and(|id| self.state.shells.contains_key(id)) {
            return Err(invalid_params(
                "that shell id is in use; shell/close it first",
            ));
        }
        if self.state.shells.len() >= MAX_SHELLS {
            return Err((ERR_DENIED, "too many shells; exit one first".into()));
        }
        let cwd = opt_str(params, "cwd")?;
        let cwd = match (self.workspace_guard(&tab), cwd) {
            (Some(guard), Some(dir)) => guard
                .resolve_existing(dir)
                .map_err(|e| invalid_params(format!("bad cwd: {e:#}")))?,
            (Some(guard), None) => guard.root().to_path_buf(),
            (None, Some(dir)) => PathBuf::from(dir),
            (None, None) => std::env::current_dir()
                .map_err(|e| invalid_params(format!("no working directory; give `cwd`: {e}")))?,
        };
        let size = |key: &str, default| {
            u64_param(params, &[key]).map_or(default, |v| u16::try_from(v).unwrap_or(u16::MAX))
        };
        let cmd = opt_str(params, "cmd")?.filter(|c| !c.trim().is_empty());
        let serial = self.next_media_serial();
        let record = self.shell_recording(params, serial)?;
        let failed = |e: String| (ERR_DENIED, format!("cannot open a shell: {e}"));
        let relay = PtyRelay::spawn(
            cmd,
            &cwd,
            size("cols", 80),
            size("rows", 24),
            record.as_deref(),
        )
        .map(Arc::new)
        .map_err(|e| failed(format!("{e:#}")))?;
        let (input, input_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(SHELL_INPUT_QUEUE);
        let writer = Arc::downgrade(&relay);
        std::thread::Builder::new()
            .name("mh-pty-writer".into())
            .spawn(move || {
                while let Ok(data) = input_rx.recv() {
                    let Some(relay) = writer.upgrade() else {
                        break;
                    };
                    if let Err(err) = relay.write_input(&data) {
                        tracing::warn!(target: "mh::bridge::shell", "shell input failed: {err:#}");
                        break;
                    }
                }
            })
            .map_err(|e| failed(e.to_string()))?;
        let id = requested.map_or_else(|| format!("sh{serial}"), str::to_string);
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(pump_shell(
            Arc::downgrade(&relay),
            id.clone(),
            serial,
            self.shell_tx.clone(),
        )));
        let entry = ShellEntry {
            relay,
            input,
            tab: tab.clone(),
            serial,
        };
        self.state.shells.insert(id.clone(), entry);
        Ok(json!({
            "id": id,
            "tab": tab,
            "record_cast": record.map(|p| p.display().to_string()),
        }))
    }

    /// `/shell [cmd]` and `!cmd`: the UI did not ask by RPC, so tell it to show a terminal.
    fn slash_shell(&mut self, tab: &str, cmd: Option<&str>) {
        match self.shell_open(&json!({"tab": tab, "cmd": cmd})) {
            // Queued ahead of any output, which arrives through the actor loop.
            Ok(opened) => self.notify_ui("shell/opened", opened),
            Err((_, msg)) => self.tab_notice(tab, NoticeLevel::Error, msg),
        }
    }

    /// `/replay [path]`: open the recording through the same path as `cast/open`, which
    /// announces it with `cast/opened`.
    fn slash_replay(&mut self, tab: &str, target: Option<&str>) {
        let Some(target) = target else {
            self.tab_notice(tab, NoticeLevel::Warn, "usage: /replay <recording>");
            return;
        };
        if let Err((_, msg)) = self.cast_open(&json!({"path": target, "tab": tab})) {
            self.tab_notice(tab, NoticeLevel::Error, msg);
        }
    }

    fn handle_shell(&mut self, msg: ShellMessage) {
        let ShellMessage { id, serial, event } = msg;
        let Some(shell) = self.state.shells.get(&id).filter(|s| s.serial == serial) else {
            return;
        };
        let tab = shell.tab.clone();
        match event {
            PtyEvent::Output(bytes) => self.notify_ui(
                "shell/output",
                json!({"id": id, "tab": tab, "b64": encode_base64(&bytes)}),
            ),
            PtyEvent::Exit(code) => {
                self.state.shells.remove(&id);
                self.notify_ui("shell/exit", json!({"id": id, "tab": tab, "code": code}));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Diff construction (runs off the actor)
// ---------------------------------------------------------------------------

async fn pump_events(
    mut events: mpsc::UnboundedReceiver<HarnessEvent>,
    guard: WorkspaceGuard,
    inbound: mpsc::Sender<Inbound>,
) {
    while let Some(ev) = events.recv().await {
        let event = match ev {
            HarnessEvent::PermissionPrompt(pending) => {
                let guard = guard.clone();
                let (title, summary, input) = (
                    pending.title.clone(),
                    pending.summary.clone(),
                    pending.input.clone(),
                );
                let diff = tokio::task::spawn_blocking(move || {
                    build_diff(&guard, &title, &summary, &input)
                })
                .await
                .unwrap_or_default();
                Event::Permission { pending, diff }
            }
            other => Event::Harness(other),
        };
        if inbound.send(Inbound::event(event)).await.is_err() {
            break;
        }
    }
}

fn truncate_diff(mut text: String) -> String {
    if text.len() > MAX_DIFF_BYTES {
        let mut end = MAX_DIFF_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n[truncated by mini-harness: content continues]\n");
    }
    text
}

fn read_current(guard: &WorkspaceGuard, path: &str) -> Option<String> {
    let resolved = guard.resolve_existing(path).ok()?;
    if !std::fs::metadata(&resolved).ok()?.is_file() {
        return None;
    }
    let mut buf = String::new();
    std::fs::File::open(resolved)
        .ok()?
        .take(4 * 1024 * 1024)
        .read_to_string(&mut buf)
        .ok()?;
    Some(buf)
}

fn filetype_for(path: &str) -> &'static str {
    match Path::new(path).extension().and_then(|e| e.to_str()) {
        Some("rs") => "rust",
        Some("lua") => "lua",
        Some("py") => "python",
        Some("js") => "javascript",
        Some("ts") => "typescript",
        Some("json") => "json",
        Some("toml") => "toml",
        Some("md") => "markdown",
        Some("sh") => "sh",
        Some("c" | "h") => "c",
        Some("html") => "html",
        Some("css") => "css",
        Some("yml" | "yaml") => "yaml",
        _ => "",
    }
}

fn str_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str))
}

fn apply_edit(text: &str, edit: &Value) -> Option<String> {
    let old = str_field(edit, &["old_text", "old_string", "oldText"])?;
    let new = str_field(edit, &["new_text", "new_string", "newText"])?;
    if old.is_empty() || !text.contains(old) {
        return None;
    }
    let all = edit.get("replace_all").and_then(Value::as_bool) == Some(true);
    Some(if all {
        text.replace(old, new)
    } else {
        text.replacen(old, new, 1)
    })
}

/// Derives old/new text from an ACP tool call or from harness tool arguments. Falls back to
/// showing the raw request so the user never approves something unseen.
pub fn build_diff(guard: &WorkspaceGuard, title: &str, summary: &str, input: &Value) -> DiffData {
    let make = |path: &str, old: String, new: String| DiffData {
        path: path.to_string(),
        filetype: filetype_for(path).to_string(),
        old: truncate_diff(old),
        new: truncate_diff(new),
    };
    if let Some(block) = input
        .get("content")
        .and_then(Value::as_array)
        .and_then(|c| {
            c.iter()
                .find(|b| b.get("type").and_then(Value::as_str) == Some("diff"))
        })
        && let Some(new) = str_field(block, &["newText"])
    {
        return make(
            str_field(block, &["path"]).unwrap_or(title),
            str_field(block, &["oldText"])
                .unwrap_or_default()
                .to_string(),
            new.to_string(),
        );
    }
    let args = input.get("rawInput").unwrap_or(input);
    if let Some(path) = str_field(args, &["path", "file_path"]) {
        let current = read_current(guard, path);
        let base = current.clone().unwrap_or_default();
        let edited = if let Some(edits) = args.get("edits").and_then(Value::as_array)
            && !edits.is_empty()
        {
            edits
                .iter()
                .try_fold(base.clone(), |text, e| apply_edit(&text, e))
        } else if let Some(applied) = apply_edit(&base, args) {
            Some(applied)
        } else if args.get("overwrite").and_then(Value::as_bool) == Some(true)
            || args.get("content").is_some()
        {
            str_field(args, &["content", "new_text"]).map(str::to_string)
        } else {
            None
        };
        if let Some(new) = edited {
            return make(path, base, new);
        }
    }
    // Not a recognisable file edit: show the full request.
    let full = if args.is_null() {
        summary.to_string()
    } else {
        serde_json::to_string_pretty(args).unwrap_or_else(|_| summary.to_string())
    };
    DiffData {
        path: title.to_string(),
        filetype: "json".to_string(),
        old: String::new(),
        new: truncate_diff(format!("{title}\n{full}")),
    }
}

// ---------------------------------------------------------------------------
// I/O tasks
// ---------------------------------------------------------------------------

/// Reads one newline-terminated line, discarding (and reporting) lines over the cap.
async fn read_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> std::io::Result<Inbound> {
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            // A final line without newline is incomplete; drop it.
            return Ok(Inbound::Eof);
        }
        let newline = chunk.iter().position(|&b| b == b'\n');
        let take = newline.unwrap_or(chunk.len());
        if !oversized {
            if line.len() + take > MAX_LINE_BYTES {
                oversized = true;
                line = Vec::new();
            } else {
                line.extend_from_slice(&chunk[..take]);
            }
        }
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(if oversized {
                Inbound::Oversized
            } else {
                Inbound::Line(line)
            });
        }
    }
}

async fn write_loop<W: AsyncWrite + Unpin>(mut writer: W, mut rx: mpsc::Receiver<Value>) {
    while let Some(msg) = rx.recv().await {
        let Ok(mut bytes) = serde_json::to_vec(&msg) else {
            continue;
        };
        bytes.push(b'\n');
        let mut written = writer.write_all(&bytes).await;
        if written.is_ok() {
            written = writer.flush().await;
        }
        if let Err(err) = written {
            tracing::warn!(target: "mh::bridge::io", "cannot write to the UI: {err}");
            break;
        }
    }
}

pub struct BridgeHandle {
    /// Feeds background events into the actor.
    pub inbound: mpsc::Sender<Inbound>,
    pub task: JoinHandle<ExitReason>,
}

/// Starts the reader, writer and actor tasks over the given streams.
pub fn start<R, W>(reader: R, writer: W, cfg: BridgeConfig) -> anyhow::Result<BridgeHandle>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (inbound_tx, inbound_rx) = mpsc::channel(CHANNEL_CAPACITY);
    let (out_tx, out_rx) = mpsc::channel(CHANNEL_CAPACITY);
    let actor = UiActor::new(cfg, inbound_tx.clone())?;
    let reader_tx = inbound_tx.clone();
    let reader_task = tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        loop {
            let msg = read_line(&mut reader).await.unwrap_or(Inbound::Eof);
            let eof = matches!(msg, Inbound::Eof);
            if reader_tx.send(msg).await.is_err() || eof {
                break;
            }
        }
    });
    let writer_task = tokio::spawn(write_loop(writer, out_rx));
    let task = tokio::spawn(async move {
        let reason = actor.run(inbound_rx, out_tx).await;
        reader_task.abort();
        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, writer_task).await;
        reason
    });
    Ok(BridgeHandle {
        inbound: inbound_tx,
        task,
    })
}

// ---------------------------------------------------------------------------
// CLI entry points
// ---------------------------------------------------------------------------

/// Options accepted by `nvim-bridge` (and by `ui`, which forwards them).
#[derive(Parser, Debug, Clone)]
#[command(name = "nvim-bridge", about = "JSON-RPC bridge used by the Neovim UI")]
pub struct BridgeArgs {
    /// ACP backend (agy, claude, ...)
    #[arg(long)]
    pub backend: Option<String>,
    /// Custom ACP agent command
    #[arg(long)]
    pub cmd: Option<String>,
    #[arg(long)]
    pub model: Option<String>,
    #[arg(long)]
    pub reasoning: Option<String>,
    /// auto-read | plan | ask | auto-all
    #[arg(long, default_value = "auto-read")]
    pub permission: String,
    #[arg(long, default_value = ".")]
    pub cwd: PathBuf,
    /// Remote ACP bridge server (token from MINI_HARNESS_TOKEN)
    #[arg(long)]
    pub server: Option<String>,
    /// Fleet server (defaults to --server, MINI_HARNESS_SERVER, then 127.0.0.1:7878)
    #[arg(long)]
    pub fleet_server: Option<String>,
    #[arg(long)]
    pub allow_agent_tools: bool,
    /// Restrict available harness tools to a named toolset
    #[arg(long, value_enum)]
    pub toolset: Option<Toolset>,
    /// Comma-separated list of harness tools, groups, or toolsets
    #[arg(long, value_name = "SPEC")]
    pub tools: Option<String>,
    #[arg(long)]
    pub allow_outside_workspace: bool,
    #[arg(long)]
    pub show_thoughts: bool,
    #[arg(long)]
    pub no_history: bool,
    /// Do not open an agent session
    #[arg(long)]
    pub no_connect: bool,
    /// Do not contact a fleet server
    #[arg(long)]
    pub no_fleet: bool,
    /// Refuse switching to auto-all from the UI
    #[arg(long)]
    pub deny_auto_all: bool,
    /// Run a line-oriented command shell on a fleet worker instead of the bridge
    #[arg(long, value_name = "WORKER_ID")]
    pub shell: Option<String>,
}

impl BridgeArgs {
    pub fn parse_args(args: &[String]) -> Result<Self, clap::Error> {
        Self::try_parse_from(std::iter::once("nvim-bridge").chain(args.iter().map(String::as_str)))
    }

    fn fleet_target(&self) -> FleetClientTarget {
        resolve_fleet_client_target(
            self.fleet_server.as_deref().or(self.server.as_deref()),
            None,
            None,
        )
    }

    pub fn into_config(self) -> anyhow::Result<BridgeConfig> {
        let permission = PermissionMode::parse(&self.permission).with_context(|| {
            format!(
                "invalid --permission `{}`; use auto-read, plan, ask or auto-all",
                self.permission
            )
        })?;
        if permission == PermissionMode::AutoAll && self.deny_auto_all {
            bail!("--permission auto-all conflicts with --deny-auto-all; drop one of them");
        }
        let allowed_tools = resolve_allowed_tools(
            self.toolset,
            self.tools.as_deref(),
            Toolset::Interactive,
        )?;
        let preset = self
            .backend
            .as_deref()
            .map(parse_backend_name)
            .transpose()?;
        let fleet = (!self.no_fleet).then(|| self.fleet_target());
        let session = if self.no_connect {
            None
        } else {
            let guard = WorkspaceGuard::new(self.cwd, self.allow_outside_workspace)?;
            let backend = if self.cmd.is_some() {
                BackendPreset::Custom
            } else {
                preset.unwrap_or(BackendPreset::Agy)
            };
            let remote = self.server.is_some();
            let config = HarnessConfig {
                backend,
                custom_cmd: self.cmd,
                cwd: guard.root().to_path_buf(),
                model: self.model,
                reasoning: self.reasoning,
                permission,
                allow_agent_tools: self.allow_agent_tools,
                allow_outside_workspace: self.allow_outside_workspace,
                show_thoughts: self.show_thoughts,
                disable_mcp: false,
                resume_session: None,
                persist_history: !self.no_history,
                allowed_tools: Some(allowed_tools),
            };
            Some(SessionSpec {
                config,
                guard,
                remote_addr: self
                    .server
                    .as_deref()
                    .map(crate::fleet::ctl::normalize_fleet_server_addr),
                remote_token: remote
                    .then(|| std::env::var("MINI_HARNESS_TOKEN").ok())
                    .flatten(),
                remote_tls: crate::fleet::ctl::tls_options_from_env(),
                remote_backend_override: preset,
            })
        };
        Ok(BridgeConfig {
            session,
            fleet,
            allow_auto_all: !self.deny_auto_all,
            ..BridgeConfig::default()
        })
    }
}

/// `$XDG_STATE_HOME/mini_harness/bridge-stderr.log`, creating the directory.
#[cfg(unix)]
fn crash_log_path() -> Option<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let dir = absolute("XDG_STATE_HOME")
        .or_else(|| absolute("HOME").map(|h| h.join(".local/state")))?
        .join("mini_harness");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .ok()?;
    Some(dir.join("bridge-stderr.log"))
}

/// Takes exclusive ownership of the process stdout. Stray writes to fd 1 and 2 become log
/// records, and stderr is also appended to the crash log.
#[cfg(unix)]
fn exclusive_stdout() -> anyhow::Result<tokio::fs::File> {
    use harness_diag::stdio_guard;
    let stdout = stdio_guard::take_stdout().context("failed to duplicate stdout")?;
    stdio_guard::redirect_stdout_to_logger().context("failed to redirect stdout")?;
    // An unusable crash log must not stop the bridge.
    if stdio_guard::redirect_stderr_to_logger(crash_log_path()).is_err() {
        stdio_guard::redirect_stderr_to_logger(None).context("failed to redirect stderr")?;
    }
    Ok(tokio::fs::File::from_std(stdout))
}

#[cfg(not(unix))]
fn exclusive_stdout() -> anyhow::Result<tokio::io::Stdout> {
    Ok(tokio::io::stdout())
}

/// Entry point of the `nvim-bridge` subcommand.
pub async fn run_from_args(args: &[String]) -> anyhow::Result<()> {
    let args = BridgeArgs::parse_args(args).unwrap_or_else(|e| e.exit());
    if let Some(worker) = args.shell.clone() {
        return run_worker_shell(&args.fleet_target(), &worker).await;
    }
    let mut cfg = args.into_config()?;
    // The subscriber must exist before output is redirected into it.
    let diag = crate::diag::init_global();
    let stdout = exclusive_stdout()?;
    if let Some(diag) = diag {
        harness_diag::install_panic_hook(diag.store.clone(), || {});
        cfg.capture = Some(diag.capture);
        cfg.logs = Some(diag.store);
    }
    let handle = start(tokio::io::stdin(), stdout, cfg)?;
    let reason = handle.task.await.context("bridge actor failed")?;
    if reason == ExitReason::WriterClosed {
        // The blocking stdin read cannot be cancelled; do not wait for it.
        std::process::exit(0);
    }
    Ok(())
}

/// Minimal remote command loop over `fleet/exec` (not a PTY: no state between commands).
#[allow(clippy::print_stdout)]
async fn run_worker_shell(target: &FleetClientTarget, worker: &str) -> anyhow::Result<()> {
    validate_worker_id(worker)?;
    println!("{worker}: one command per line (no PTY, `cd` does not persist). `exit` quits.");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("{worker}$ ");
        std::io::Write::flush(&mut std::io::stdout())?;
        let Some(line) = lines.next_line().await? else {
            break;
        };
        match line.trim() {
            "" => continue,
            "exit" | "quit" => break,
            command => {
                run_fleet_exec(
                    &target.server,
                    target.token.clone(),
                    target.tls.clone(),
                    worker.to_string(),
                    command.to_string(),
                    None,
                    60_000,
                    1,
                    OutputFormat::Block,
                )
                .await;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Slash commands and saved sessions
// ---------------------------------------------------------------------------

fn record_event(tab: &mut TabState, event: &ReplEvent) {
    if let Some(rec) = tab.recorder.as_mut()
        && let Err(err) = rec.recorder.record(event)
    {
        tracing::warn!(target: "mh::bridge", "recording stopped: {err:#}");
        tab.recorder = None;
    }
}

/// Closes a recording and renders it as an asciicast next to it.
fn finish_recording(rec: TabRecorder) -> anyhow::Result<(PathBuf, PathBuf)> {
    use std::io::Write as _;
    let TabRecorder { recorder, path } = rec;
    recorder.finish()?;
    let events = read_recording(std::io::BufReader::new(std::fs::File::open(&path)?))?;
    let name = path.to_string_lossy();
    let cast = PathBuf::from(format!(
        "{}.cast",
        name.strip_suffix(".mhrec.jsonl").unwrap_or(&name)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = std::io::BufWriter::new(options.open(&cast)?);
    export_cast(&events, 100, 30, &mut out)?;
    out.flush()?;
    Ok((path, cast))
}

/// Core blocks with the bridge's own blocks placed where they were added.
fn merged_blocks<'a>(
    core: &'a [TranscriptBlock],
    local: &'a [(Option<u64>, TranscriptBlock)],
) -> Vec<&'a TranscriptBlock> {
    let known = |anchor: u64| core.iter().any(|b| b.id.0 == anchor);
    let mut out: Vec<&TranscriptBlock> = local
        .iter()
        .filter(|(anchor, _)| !anchor.is_some_and(known))
        .map(|(_, b)| b)
        .collect();
    for block in core {
        out.push(block);
        out.extend(
            local
                .iter()
                .filter(|(anchor, _)| *anchor == Some(block.id.0))
                .map(|(_, b)| b),
        );
    }
    out
}

/// A Markdown fence longer than any backtick run in `text`, with oversized output cut.
fn fenced(lang: &str, text: &str) -> String {
    let mut end = text.len().min(MAX_OUTPUT_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let clean = repl_core::reducer::strip_controls(&text[..end]);
    let longest = clean.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    let cut = if end < text.len() {
        "\n… [output truncated]"
    } else {
        ""
    };
    format!(
        "{fence}{lang}\n{}{cut}\n{fence}\n",
        clean.trim_end_matches('\n')
    )
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn relative_time(then: u64, now: u64) -> String {
    match now.saturating_sub(then) {
        0..60 => "just now".into(),
        s @ 60..3600 => format!("{}m ago", s / 60),
        s @ 3600..86400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86400),
    }
}

/// `YYYY-MM-DD HH:MM UTC` (Howard Hinnant's civil-from-days).
fn utc_time(secs: u64) -> String {
    let z = secs / 86400 + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    let rem = secs % 86400;
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60
    )
}

/// Whether any frontend, this one included, holds the session.
fn session_locked(url: &str, session_id: &str) -> bool {
    matches!(
        SessionLock::try_acquire_as(url, session_id, "nvim"),
        Err(LockError::AlreadyLocked { .. })
    )
}

fn session_json(s: &SessionSummary, url: &str, now: u64) -> Value {
    let locked = session_locked(url, &s.session_id);
    let model = s.model.as_deref().filter(|m| !m.is_empty());
    let first_prompt = compact_preview(&s.preview, 80);
    let marker = if locked { "🔒 " } else { "" };
    json!({
        "id": s.session_id,
        "label": format!(
            "{marker}{}  {}",
            relative_time(s.updated_at_secs, now),
            if first_prompt.is_empty() { s.session_id.as_str() } else { first_prompt.as_str() }
        ),
        "detail": format!(
            "{}/{} · {} messages · {}",
            s.backend,
            model.unwrap_or("default"),
            s.turn_count,
            s.session_id
        ),
        "backend": s.backend,
        "model": model,
        "message_count": s.turn_count,
        "updated_at": s.updated_at_secs,
        "locked": locked,
        "first_prompt": first_prompt,
    })
}

/// Splits `/subagent` arguments; without a leading backend or role the whole text is the task.
fn parse_subagent_slash(args: &str) -> Result<SubagentArgs, &'static str> {
    let first = args.split_whitespace().next().unwrap_or("");
    let head = first.split('/').next().unwrap_or("");
    let names_target = parse_backend_name(head).is_ok()
        || matches!(head, "coder" | "designer" | "fast" | "custom");
    if names_target || first.is_empty() {
        return crate::repl::parse_subagent_args(args);
    }
    Ok(SubagentArgs {
        prompt: args.trim().to_string(),
        ..Default::default()
    })
}

impl UiActor {
    /// Adds a finished block to a tab's transcript outside any agent turn.
    fn push_block(&mut self, id: &str, kind: BlockKind, text: &str) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let block_id = BlockId(LOCAL_ID_BASE + tab.next_local);
        tab.next_local += 1;
        let anchor = tab.core.snapshot().blocks.last().map(|b| b.id.0);
        let block = TranscriptBlock {
            id: block_id,
            kind,
            title: None,
            text: text.to_string(),
            status: Some(FinishStatus::Complete),
        };
        let ops = [
            TranscriptOp::Append {
                block: TranscriptBlock {
                    status: None,
                    ..block.clone()
                },
            },
            TranscriptOp::Finish {
                id: block_id,
                status: FinishStatus::Complete,
            },
        ];
        for op in &ops {
            record_event(tab, &ReplEvent::Transcript(op.clone()));
        }
        if tab.local_blocks.len() >= MAX_LOCAL_BLOCKS {
            tab.local_blocks.remove(0);
        }
        tab.local_blocks.push((anchor, block));
        let mut wire: Vec<Value> = ops.into_iter().map(wire_op).collect();
        self.push_patch(id, &mut wire);
    }

    fn history_store(&self) -> HistoryStore {
        self.cfg
            .history_dir
            .clone()
            .map_or_else(HistoryStore::default_store, HistoryStore::new)
    }

    /// The tab's workspace, or a notice saying how to get one.
    fn require_workspace(&mut self, id: &str) -> Option<WorkspaceGuard> {
        let guard = self.workspace_guard(id).cloned();
        if guard.is_none() {
            self.tab_notice(
                id,
                NoticeLevel::Error,
                "no workspace; restart `ui` without --no-connect",
            );
        }
        guard
    }

    fn show_result(&mut self, id: &str, label: &str, lang: &str, result: anyhow::Result<String>) {
        match result {
            Ok(text) => {
                let body = format!("{label}\n{}", fenced(lang, &text));
                self.push_block(id, BlockKind::System, &body);
            }
            Err(err) => self.tab_notice(id, NoticeLevel::Error, format!("{label}: {err:#}")),
        }
    }

    fn slash_ls(&mut self, id: &str, args: &str) {
        let Some(guard) = self.require_workspace(id) else {
            return;
        };
        let path = (!args.trim().is_empty()).then(|| args.trim().to_string());
        let label = format!("/ls {}", path.as_deref().unwrap_or("."));
        let result = run_ls(
            &guard,
            LsArgs {
                path,
                ..Default::default()
            },
        );
        self.show_result(id, &label, "", result);
    }

    /// `/read <path> [offset] [limit]`.
    fn slash_read(&mut self, id: &str, args: &str) {
        let mut words = args.split_whitespace();
        let Some(path) = words.next() else {
            self.tab_notice(
                id,
                NoticeLevel::Warn,
                "usage: /read <path> [offset] [limit]",
            );
            return;
        };
        let mut numbers = [None, None];
        for (slot, word) in numbers.iter_mut().zip(words) {
            let Ok(n) = word.parse::<usize>() else {
                self.tab_notice(
                    id,
                    NoticeLevel::Error,
                    format!("/read: not a number: {word}"),
                );
                return;
            };
            *slot = Some(n);
        }
        let Some(guard) = self.require_workspace(id) else {
            return;
        };
        let result = run_read(
            &guard,
            ReadArgs {
                path: path.to_string(),
                offset: numbers[0],
                limit: numbers[1],
                ..Default::default()
            },
        );
        // The numbered listing is not source code, so it gets no language.
        self.show_result(id, &format!("/read {path}"), "", result);
    }

    fn slash_diff(&mut self, id: &str, path: &str) {
        let Some(guard) = self.require_workspace(id) else {
            return;
        };
        let resolved = match guard.resolve_existing(path) {
            Ok(resolved) => resolved,
            Err(err) => {
                self.tab_notice(id, NoticeLevel::Error, format!("/diff: {err:#}"));
                return;
            }
        };
        let label = format!("/diff {path}");
        let inbound = self.inbound.clone();
        let tab = id.to_string();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            // Repository configuration must not be able to run programs from here.
            let output = tokio::process::Command::new("git")
                .args(["-c", "core.fsmonitor=false", "-C"])
                .arg(guard.root())
                .args(["diff", "--no-color", "--no-ext-diff", "--no-textconv", "--"])
                .arg(resolved)
                .kill_on_drop(true)
                .output()
                .await;
            let result = match output {
                Ok(o) if o.status.success() && o.stdout.is_empty() => {
                    Ok("(no unstaged changes)".to_string())
                }
                Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
                Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                Err(err) => Err(format!("cannot run git: {err}")),
            };
            let event = TabEvent::Output {
                label,
                lang: "diff",
                result,
            };
            let _ = inbound
                .send(Inbound::event(Event::Tab { tab, event }))
                .await;
        }));
    }

    fn slash_primer(&mut self, id: &str, args: &str) {
        let Some(guard) = self.require_workspace(id) else {
            return;
        };
        let result = harness_agent::primer::command(guard.root(), args);
        let label = format!("/primer {}", args.trim());
        self.show_result(id, label.trim_end(), "markdown", result);
    }

    fn slash_role(&mut self, id: &str, args: &str) {
        let path = self
            .cfg
            .settings_path
            .clone()
            .unwrap_or_else(default_settings_path);
        let mut settings = load_settings_from(&path);
        if args.trim().is_empty() {
            let table = format_roles_setting(&settings).join("\n");
            self.show_result(id, "/role", "", Ok(table));
            return;
        }
        let applied = apply_role_command(&mut settings, args)
            .and_then(|msg| save_settings_to(&path, &settings).map(|()| msg));
        match applied {
            Ok(msg) => {
                self.tab_notice(
                    id,
                    NoticeLevel::Info,
                    format!("{msg} (saved to {})", path.display()),
                );
                self.refresh_settings();
            }
            Err(err) => self.tab_notice(id, NoticeLevel::Error, format!("{err:#}")),
        }
    }

    fn slash_debug(&mut self, id: &str, args: &str) {
        if args.trim().is_empty() {
            self.push_panel("debug");
            self.tab_notice(id, NoticeLevel::Info, "press <Space>5 for the debug panel");
            return;
        }
        let result = DebugCommand::parse(args).and_then(|command| {
            if matches!(command, DebugCommand::Console(_)) {
                bail!("the Neovim UI has no console; use /debug tail or the debug panel");
            }
            let (Some(store), Some(capture)) = (self.cfg.logs.clone(), self.cfg.capture.clone())
            else {
                bail!("diagnostics are not installed in this process");
            };
            let diag = Diag { store, capture };
            command.execute(&diag, &mut ConsoleThreshold::Off, 0)
        });
        self.show_result(id, &format!("/debug {}", args.trim()), "", result);
    }

    fn slash_record(&mut self, id: &str, args: &str) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let start = match args.trim() {
            "" => tab.recorder.is_none(),
            "on" | "start" => true,
            "off" | "stop" => false,
            _ => {
                self.tab_notice(id, NoticeLevel::Warn, "usage: /record [start|stop]");
                return;
            }
        };
        if !start {
            let (level, message) = match tab.recorder.take().map(finish_recording) {
                Some(Ok((log, cast))) => (
                    NoticeLevel::Info,
                    format!("recording saved: {} and {}", log.display(), cast.display()),
                ),
                Some(Err(err)) => (NoticeLevel::Error, format!("recording failed: {err:#}")),
                None => (NoticeLevel::Warn, "not recording".to_string()),
            };
            self.tab_notice(id, level, message);
            return;
        }
        if let Some(rec) = &tab.recorder {
            let message = format!("already recording to {}", rec.path.display());
            self.tab_notice(id, NoticeLevel::Warn, message);
            return;
        }
        let serial = self.next_media_serial();
        let created = self
            .cfg
            .data_dir
            .as_ref()
            .context("HOME is not set; cannot record")
            .and_then(|data| {
                let dir = data.join("recordings");
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
                builder
                    .create(&dir)
                    .with_context(|| format!("cannot create {}", dir.display()))?;
                let path = dir.join(format!(
                    "chat-{}-{}-{serial}.mhrec.jsonl",
                    now_secs(),
                    std::process::id()
                ));
                let recorder = EventRecorder::create(&path)?;
                Ok(TabRecorder { recorder, path })
            });
        match created {
            Ok(rec) => {
                let message = format!("recording to {}", rec.path.display());
                if let Some(tab) = self.state.tabs.get_mut(id) {
                    tab.recorder = Some(rec);
                }
                self.tab_notice(id, NoticeLevel::Info, message);
            }
            Err(err) => self.tab_notice(id, NoticeLevel::Error, format!("{err:#}")),
        }
    }

    fn slash_subagent(&mut self, id: &str, args: &str) {
        let parsed = match parse_subagent_slash(args) {
            Ok(parsed) => parsed,
            Err(usage) => {
                self.tab_notice(id, NoticeLevel::Warn, usage);
                return;
            }
        };
        let Some(guard) = self.require_workspace(id) else {
            return;
        };
        let label = format!(
            "[subagent:{}] {}",
            parsed.backend.as_deref().unwrap_or("default"),
            compact_preview(&parsed.prompt, 60)
        );
        self.tab_notice(id, NoticeLevel::Info, format!("{label} running..."));
        let inbound = self.inbound.clone();
        let tab = id.to_string();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            let result = run_subagent(&guard, parsed)
                .await
                .map_err(|e| format!("{e:#}"));
            let event = TabEvent::Output {
                label,
                lang: "",
                result,
            };
            let _ = inbound
                .send(Inbound::event(Event::Tab { tab, event }))
                .await;
        }));
    }

    fn slash_compact(&mut self, id: &str, args: &str) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let (Some(session), Some(spec)) = (tab.session.clone(), tab.spec.clone()) else {
            self.tab_notice(
                id,
                NoticeLevel::Warn,
                "nothing to compact; the session is not connected",
            );
            return;
        };
        if tab.compacting {
            self.tab_notice(id, NoticeLevel::Warn, "already compacting");
            return;
        }
        tab.compacting = true;
        let generation = tab.generation;
        let focus = (!args.trim().is_empty()).then(|| args.trim().to_string());
        let turns: Vec<(String, String)> = tab
            .core
            .snapshot()
            .blocks
            .into_iter()
            .filter_map(|b| match b.kind {
                BlockKind::User => Some(("user".to_string(), b.text)),
                BlockKind::Assistant => Some(("assistant".to_string(), b.text)),
                _ => None,
            })
            .collect();
        // A summarizing compact opens a new session, which needs its own event pump.
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        tab.tasks.retain(|t| !t.is_finished());
        tab.tasks.push(tokio::spawn(pump_tab_events(
            id.to_string(),
            events_rx,
            done_rx,
            spec.guard.clone(),
            self.inbound.clone(),
        )));
        let mut config = spec.config.clone();
        config.permission = tab.permission;
        config.resume_session = None;
        let switcher = SessionSwitcher {
            base_config: config,
            remote_addr: spec.remote_addr,
            remote_token: spec.remote_token,
            remote_tls: spec.remote_tls,
            remote_backend_override: spec.remote_backend_override,
            events_tx,
            interactive: true,
        };
        let guard = spec.guard;
        let inbound = self.inbound.clone();
        let tab_id = id.to_string();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            let settings = load_settings();
            let focus = focus.as_deref();
            let native = try_native_compact(&session, &settings, focus).await;
            let result = if matches!(native, Some(Ok(()))) {
                Ok(None)
            } else {
                if let Some(Err(err)) = native {
                    tracing::warn!(
                        target: "mh::bridge",
                        "native compact failed, using summarizer: {err:#}"
                    );
                }
                match compact_active_session(&session, &switcher, &guard, &turns, focus).await {
                    Ok(done) => {
                        let info = session_info(&done.new_session).await;
                        Ok(Some(Box::new(Compacted {
                            session: Arc::new(done.new_session),
                            info,
                            turn_count: done.turn_count,
                            summarizer: done.summarizer_label,
                            summary: done.summary,
                        })))
                    }
                    Err(err) => Err(format!("{err:#}")),
                }
            };
            // The actor must be the last owner so it can shut the old session down.
            drop(session);
            let event = TabEvent::Compacted {
                generation,
                result,
                done_tx,
            };
            let _ = inbound
                .send(Inbound::event(Event::Tab { tab: tab_id, event }))
                .await;
        }));
        self.tab_notice(id, NoticeLevel::Info, "compacting...");
    }

    fn finish_compact(
        &mut self,
        id: &str,
        generation: u64,
        result: Result<Option<Box<Compacted>>, String>,
        done_tx: mpsc::UnboundedSender<(u64, Result<String, String>)>,
    ) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        if tab.generation != generation {
            if let Ok(Some(stale)) = result {
                self.tasks.push(tokio::spawn(close_session(
                    stale.session,
                    Vec::new(),
                    false,
                )));
            }
            return;
        }
        tab.compacting = false;
        let queued = tab.pending_prompt.take();
        match result {
            Ok(None) => {
                let message = format!(
                    "compacted natively; session {} continues",
                    tab.info.session_id
                );
                self.tab_notice(id, NoticeLevel::Info, message);
            }
            Ok(Some(done)) => {
                let url = tab.server().unwrap_or("local").to_string();
                let lock = SessionLock::try_acquire_as(&url, &done.info.session_id, "nvim");
                let warning = lock.as_ref().err().map(ToString::to_string);
                tab.lock = lock.ok();
                tab.done_tx = Some(done_tx);
                tab.generation += 1;
                let message = format!(
                    "compacted {} turns via {} -> new session {}",
                    done.turn_count, done.summarizer, done.info.session_id
                );
                tab.info = done.info;
                if let Some(old) = tab.session.replace(done.session) {
                    self.tasks
                        .push(tokio::spawn(close_session(old, Vec::new(), false)));
                }
                self.sync_tab(id);
                let summary = format!("{message}\n\n{}", done.summary.trim());
                self.push_block(id, BlockKind::System, &summary);
                self.tab_notice(id, NoticeLevel::Info, message);
                if let Some(warning) = warning {
                    self.tab_notice(id, NoticeLevel::Warn, warning);
                }
            }
            Err(err) => self.tab_notice(id, NoticeLevel::Error, format!("compact failed: {err}")),
        }
        if let Some(text) = queued {
            self.start_tab_turn(id, text);
        }
    }

    /// Why the tab's session cannot be replaced right now, if it cannot.
    fn check_replaceable(&self, id: &str) -> Result<(), String> {
        let tab = self.state.tabs.get(id).ok_or("unknown tab")?;
        if tab.spec.is_none() {
            return Err("no agent session; restart `ui` without --no-connect".into());
        }
        if tab.core.state() != CoreState::Idle {
            return Err("a turn is running; wait for it or cancel it first".into());
        }
        if tab.connecting {
            return Err("still connecting; try again in a moment".into());
        }
        Ok(())
    }

    /// Releases the tab's session and connects a new one, resuming `resume` under `lock`.
    fn replace_session(&mut self, id: &str, resume: Option<String>, lock: Option<SessionLock>) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        tab.generation += 1;
        tab.compacting = false;
        tab.pending_prompt = None;
        tab.done_tx = None;
        tab.lock = lock;
        match tab.session.take() {
            Some(session) => {
                let tasks = std::mem::take(&mut tab.tasks);
                self.tasks
                    .push(tokio::spawn(close_session(session, tasks, false)));
            }
            None => tab.tasks.drain(..).for_each(|t| t.abort()),
        }
        if let Some(spec) = tab.spec.as_mut() {
            spec.config.resume_session = resume;
            if let Ok(preset) = parse_backend_name(&tab.info.backend) {
                spec.config.backend = preset;
            }
            spec.config.model = tab.info.model.clone();
            spec.config.reasoning = tab.info.reasoning.clone();
        }
        tab.info = SessionInfo {
            backend: std::mem::take(&mut tab.info.backend),
            model: tab.info.model.take(),
            reasoning: tab.info.reasoning.take(),
            ..SessionInfo::default()
        };
        self.feed(id, CoreInput::Cmd(ReplCommand::Clear));
        self.sync_tab(id);
        self.connect_tab(id);
    }

    fn resume_in_tab(&mut self, id: &str, target: &str) -> Result<(), String> {
        self.check_replaceable(id)?;
        let session_id =
            resolve_session_target(&self.history_store(), target).map_err(|e| format!("{e:#}"))?;
        let tab = &self.state.tabs[id];
        if tab.info.session_id == session_id {
            return Err(format!("session {session_id} is already open in this tab"));
        }
        let url = tab.server().unwrap_or("local");
        let lock = SessionLock::try_acquire_as(url, &session_id, "nvim")
            .map_err(|e| format!("cannot resume {session_id}: {e}"))?;
        self.replace_session(id, Some(session_id.clone()), Some(lock));
        self.tab_notice(id, NoticeLevel::Info, format!("resuming {session_id}..."));
        Ok(())
    }

    /// Shows the restored conversation once a resumed session is connected.
    fn replay_resumed(&mut self, id: &str, mode: &str) {
        let Some(session) = self.state.tabs.get(id).and_then(|t| t.session.clone()) else {
            return;
        };
        let turns: Vec<(BlockKind, &str)> = session
            .restored_entries()
            .iter()
            .filter_map(|entry| match entry {
                HistoryEntry::Turn { role, text, .. } if !text.trim().is_empty() => {
                    let kind = match role.as_str() {
                        "user" => BlockKind::User,
                        "assistant" => BlockKind::Assistant,
                        _ => BlockKind::System,
                    };
                    Some((kind, text.as_str()))
                }
                _ => None,
            })
            .collect();
        let skipped = turns.len().saturating_sub(MAX_REPLAY_TURNS);
        if skipped > 0 {
            let note = format!("... ({skipped} earlier turns omitted)");
            self.push_block(id, BlockKind::System, &note);
        }
        for (kind, text) in &turns[skipped..] {
            self.push_block(id, *kind, &repl_core::reducer::strip_controls(text));
        }
        let how = if mode == "native session/load" {
            "natively (session/load)"
        } else {
            "via context seed (sent with your next prompt)"
        };
        let message = format!("resumed session {} {how}", session.session_id());
        self.tab_notice(id, NoticeLevel::Info, message);
    }

    fn open_session_picker(&mut self, id: &str, limit: usize) {
        let sessions = match self.history_store().list_sessions(None, limit) {
            Ok(sessions) => sessions,
            Err(err) => {
                self.tab_notice(id, NoticeLevel::Error, format!("{err:#}"));
                return;
            }
        };
        if sessions.is_empty() {
            self.tab_notice(id, NoticeLevel::Info, "no saved sessions found");
            return;
        }
        let serial = self.next_media_serial();
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let pick_id = LOCAL_ID_BASE + serial;
        tab.pick = Some(pick_id);
        tab.session_pick = Some(pick_id);
        let url = tab.server().unwrap_or("local").to_string();
        let now = now_secs();
        let items: Vec<Value> = sessions
            .iter()
            .map(|s| {
                let mut item = session_json(s, &url, now);
                item["value"] = item["id"].clone();
                item["description"] = item["detail"].clone();
                item
            })
            .collect();
        let payload = json!({
            "tab": id,
            "intent": "open_picker",
            "pick_id": pick_id,
            "picker_id": pick_id,
            "kind": "session",
            "command": "session",
            "title": "session",
            "items": items,
        });
        self.notify_ui("ui/intent", payload);
    }

    fn slash_history(&mut self, id: &str, args: &str) {
        let limit = match args.trim() {
            "" => Some(DEFAULT_SESSION_LIMIT),
            raw => raw.parse::<usize>().ok().filter(|n| *n > 0),
        };
        match limit {
            Some(limit) => self.open_session_picker(id, limit.min(MAX_SESSION_LIMIT)),
            None => self.tab_notice(id, NoticeLevel::Warn, "usage: /history [limit]"),
        }
    }

    /// `/session`, `/sessions` and `/resume`.
    fn slash_session(&mut self, id: &str, args: &str) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let alias = tab.slash_alias.take().unwrap_or_default();
        let args = args.trim();
        let mut words = args.split_whitespace();
        let first = words.next().unwrap_or("");
        if first.eq_ignore_ascii_case("list") {
            let rest = words.next().unwrap_or("");
            self.slash_history(id, rest);
        } else if first.eq_ignore_ascii_case("new") {
            match self.check_replaceable(id) {
                Ok(()) => {
                    self.replace_session(id, None, None);
                    self.tab_notice(id, NoticeLevel::Info, "starting a new session...");
                }
                Err(err) => self.tab_notice(id, NoticeLevel::Warn, err),
            }
        } else if !args.is_empty() {
            if let Err(err) = self.resume_in_tab(id, args) {
                self.tab_notice(id, NoticeLevel::Error, err);
            }
        } else if alias == "/resume" {
            self.resume_latest(id);
        } else if alias == "/sessions" {
            self.open_session_picker(id, DEFAULT_SESSION_LIMIT);
        } else {
            self.show_session_info(id);
        }
    }

    fn resume_latest(&mut self, id: &str) {
        if let Err(err) = self.check_replaceable(id) {
            self.tab_notice(id, NoticeLevel::Warn, err);
            return;
        }
        let tab = &self.state.tabs[id];
        let current = tab.info.session_id.clone();
        let url = tab.server().unwrap_or("local").to_string();
        let latest = self
            .history_store()
            .list_sessions(None, MAX_SESSION_LIMIT)
            .map(|all| {
                all.into_iter().find(|s| {
                    s.session_id != current
                        && s.turn_count > 0
                        && !session_locked(&url, &s.session_id)
                })
            });
        let outcome = match latest {
            Ok(Some(s)) => self.resume_in_tab(id, &s.session_id),
            Ok(None) => Err("no unlocked saved session to resume".into()),
            Err(err) => Err(format!("{err:#}")),
        };
        if let Err(err) = outcome {
            self.tab_notice(id, NoticeLevel::Warn, err);
        }
    }

    fn show_session_info(&mut self, id: &str) {
        let Some(tab) = self.state.tabs.get(id) else {
            return;
        };
        let session_id = tab.info.session_id.as_str();
        let path = if session_id.is_empty() {
            "-".to_string()
        } else {
            self.history_store()
                .session_path(session_id)
                .display()
                .to_string()
        };
        let text = format!(
            "session:  {}\nbackend:  {}\nmodel:    {}\nmode:     {}\nhistory:  {path}",
            if session_id.is_empty() {
                "not connected"
            } else {
                session_id
            },
            tab.info.backend,
            tab.info.model.as_deref().unwrap_or("default"),
            tab.permission,
        );
        self.show_result(id, "/session", "", Ok(text));
    }

    // ----- session RPCs -----------------------------------------------------

    fn sessions_list(&mut self, params: &Value) -> Result<Value, RpcError> {
        let tab = match opt_str(params, "tab")? {
            Some(_) => self.require_tab(params)?,
            None => self.state.active_tab.clone(),
        };
        let url = self
            .state
            .tabs
            .get(&tab)
            .and_then(TabState::server)
            .unwrap_or("local");
        let limit = u64_param(params, &["limit"])
            .and_then(|l| usize::try_from(l).ok())
            .unwrap_or(DEFAULT_SESSION_LIMIT)
            .min(MAX_SESSION_LIMIT);
        let now = now_secs();
        let sessions: Vec<Value> = self
            .history_store()
            .list_sessions(None, limit)
            .map_err(|e| (ERR_DENIED, format!("{e:#}")))?
            .iter()
            .map(|s| session_json(s, url, now))
            .collect();
        Ok(json!({ "sessions": sessions }))
    }

    fn sessions_preview(&mut self, params: &Value) -> Result<Value, RpcError> {
        let store = self.history_store();
        let id = store
            .resolve_session_id(req_str(params, "id")?)
            .map_err(|e| invalid_params(format!("{e:#}")))?;
        let entries = store
            .load_entries(&id)
            .map_err(|e| (ERR_DENIED, format!("{e:#}")))?;
        let mut lines = vec![format!("session  {id}")];
        let mut updated = 0;
        let mut turns = Vec::new();
        for entry in &entries {
            match entry {
                HistoryEntry::Meta {
                    backend,
                    cwd,
                    model,
                    created_at_secs,
                    ..
                } => {
                    updated = updated.max(*created_at_secs);
                    lines.push(format!("created  {}", utc_time(*created_at_secs)));
                    lines.push(format!("cwd      {cwd}"));
                    lines.push(format!(
                        "backend  {backend}/{}",
                        model.as_deref().unwrap_or("default")
                    ));
                }
                HistoryEntry::Turn {
                    role,
                    text,
                    ts_secs,
                    ..
                } => {
                    updated = updated.max(*ts_secs);
                    turns.push((role, text));
                }
                _ => {}
            }
        }
        lines.push(format!("updated  {}", utc_time(updated)));
        lines.push(String::new());
        let start = turns.len().saturating_sub(6);
        if start > 0 {
            lines.push(format!("... ({start} earlier turns omitted)"));
        }
        for (role, text) in &turns[start..] {
            let text = repl_core::reducer::strip_controls(text);
            lines.push(format!("{role}: {}", compact_preview(&text, 160)));
        }
        Ok(json!({"id": id, "lines": lines}))
    }

    fn sessions_resume(&mut self, params: &Value) -> Result<Value, RpcError> {
        let target = req_str(params, "id")?;
        let session = resolve_session_target(&self.history_store(), target)
            .map_err(|e| invalid_params(format!("{e:#}")))?;
        if params.get("new_tab").and_then(Value::as_bool) == Some(true) {
            if self.cfg.session.is_none() {
                return Err((
                    ERR_DENIED,
                    "no agent session; restart `ui` without --no-connect".into(),
                ));
            }
            return self.tab_open(&json!({ "session": session }));
        }
        let tab = self.require_tab(params)?;
        self.resume_in_tab(&tab, &session)
            .map_err(|e| (ERR_DENIED, e))?;
        Ok(json!({"tab": tab}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::types::PermissionOption;
    use tokio::io::{DuplexStream, Lines, ReadHalf, WriteHalf};
    use tokio::sync::oneshot;

    struct Ui {
        lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
        writer: WriteHalf<DuplexStream>,
        handle: BridgeHandle,
        next_id: u64,
        notifications: VecDeque<Value>,
    }

    impl Ui {
        fn new(cfg: BridgeConfig) -> Self {
            let (ui, bridge) = tokio::io::duplex(4 * 1024 * 1024);
            let (br, bw) = tokio::io::split(bridge);
            let handle = start(br, bw, cfg).expect("start bridge");
            let (r, writer) = tokio::io::split(ui);
            Self {
                lines: BufReader::new(r).lines(),
                writer,
                handle,
                next_id: 0,
                notifications: VecDeque::new(),
            }
        }

        async fn recv(&mut self) -> Value {
            let line = tokio::time::timeout(Duration::from_secs(5), self.lines.next_line())
                .await
                .expect("timed out waiting for bridge")
                .expect("read")
                .expect("bridge closed");
            serde_json::from_str(&line).expect("valid json line")
        }

        async fn send_raw(&mut self, line: &str) {
            self.writer.write_all(line.as_bytes()).await.expect("write");
            self.writer.write_all(b"\n").await.expect("write");
        }

        async fn response(&mut self) -> Value {
            loop {
                let msg = self.recv().await;
                if msg.get("method").is_none() {
                    return msg;
                }
                self.notifications.push_back(msg);
            }
        }

        async fn request(&mut self, method: &str, params: Value) -> Value {
            self.next_id += 1;
            let id = self.next_id;
            let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            self.send_raw(&req.to_string()).await;
            let res = self.response().await;
            assert_eq!(res["id"], id);
            assert_eq!(res["jsonrpc"], "2.0");
            res
        }

        async fn action(&mut self, action: &str, args: Value) -> Value {
            self.request("ui/action", json!({"action": action, "args": args}))
                .await
        }

        async fn notification(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
            if let Some(pos) = self.notifications.iter().position(&pred) {
                return self.notifications.remove(pos).expect("present");
            }
            loop {
                let msg = self.recv().await;
                if pred(&msg) {
                    return msg;
                }
                self.notifications.push_back(msg);
            }
        }

        async fn patch(&mut self, panel: &str) -> Value {
            self.notification(|m| m["method"] == "view/patch" && m["params"]["panel"] == panel)
                .await["params"]
                .clone()
        }

        async fn init(&mut self) -> Value {
            self.request("ui/init", json!({"protocol": 1})).await
        }

        async fn inject(&self, event: Event) {
            self.handle
                .inbound
                .send(Inbound::event(event))
                .await
                .expect("inject");
        }

        async fn approval(&mut self) -> (String, oneshot::Receiver<PermissionDecision>) {
            let (tx, rx) = oneshot::channel();
            let option = |id: &str| PermissionOption {
                option_id: id.into(),
                name: id.into(),
                kind: id.into(),
            };
            let pending = PendingPermission {
                title: "edit a.rs".into(),
                kind: Some("edit".into()),
                summary: String::new(),
                options: vec![option("allow_once"), option("allow_always")],
                input: json!({"toolCallId": "t1"}),
                reply: tx,
            };
            let diff = DiffData {
                path: "a.rs".into(),
                filetype: "rust".into(),
                old: "a".into(),
                new: "b".into(),
            };
            self.inject(Event::Permission { pending, diff }).await;
            let msg = self.notification(|m| m["method"] == "view/open_diff").await;
            assert_eq!(msg["params"]["old"], "a");
            assert_eq!(msg["params"]["new"], "b");
            let id = msg["params"]["approval_id"]
                .as_str()
                .expect("id")
                .to_string();
            (id, rx)
        }
    }

    #[tokio::test]
    async fn init_and_action_round_trip() {
        let mut ui = Ui::new(BridgeConfig::default());
        let early = ui.action("refresh", json!({})).await;
        assert_eq!(early["error"]["code"], ERR_INVALID_REQUEST);
        let res = ui.init().await;
        assert_eq!(res["result"]["protocol"], 1);
        assert_eq!(res["result"]["session_id"], UI_SESSION_ID);
        assert_eq!(res["result"]["session_token"].as_str().unwrap().len(), 32);
        assert_eq!(ui.patch("chat").await["start"], 0);
        let res = ui.action("toggle_panel", json!({"panel": "logs"})).await;
        assert_eq!(res["result"]["panel"], "logs");
        let res = ui.request("ui/action", json!({"action": "refresh"})).await;
        assert_eq!(res["result"]["ok"], true);
        let res = ui
            .action("switch_mode", json!({"session_id": "s1", "mode": "plan"}))
            .await;
        assert_eq!(res["result"]["mode"], "plan");
    }

    #[tokio::test]
    async fn protocol_errors_use_the_right_codes() {
        let cfg = BridgeConfig {
            allow_auto_all: false,
            ..BridgeConfig::default()
        };
        let mut ui = Ui::new(cfg);
        ui.send_raw("{nope").await;
        assert_eq!(ui.response().await["error"]["code"], ERR_PARSE);
        ui.send_raw("[1]").await;
        assert_eq!(ui.response().await["error"]["code"], ERR_INVALID_REQUEST);
        ui.init().await;
        for (action, args, code) in [
            ("bogus", json!({}), ERR_INVALID_PARAMS),
            (
                "cancel",
                json!({"session_id": "s1", "x": 1}),
                ERR_INVALID_PARAMS,
            ),
            ("cancel", json!({"session_id": "zz"}), ERR_INVALID_PARAMS),
            (
                "switch_model",
                json!({"session_id": "s1", "model": "m"}),
                ERR_INVALID_PARAMS,
            ),
            (
                "switch_mode",
                json!({"session_id": "s1", "mode": "auto-all"}),
                ERR_DENIED,
            ),
            (
                "open_shell",
                json!({"worker_id": "all"}),
                ERR_INVALID_PARAMS,
            ),
            (
                "open_shell",
                json!({"worker_id": "w-1"}),
                ERR_INVALID_PARAMS,
            ),
        ] {
            let res = ui.action(action, args).await;
            assert_eq!(res["error"]["code"], code, "{action}: {res}");
        }
        let res = ui.request("ui/nope", json!({})).await;
        assert_eq!(res["error"]["code"], ERR_METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn oversized_line_is_rejected_and_stream_recovers() {
        let mut ui = Ui::new(BridgeConfig::default());
        ui.send_raw(&"x".repeat(MAX_LINE_BYTES + 1)).await;
        assert_eq!(ui.response().await["error"]["code"], ERR_INVALID_REQUEST);
        assert_eq!(ui.init().await["result"]["protocol"], 1);
    }

    #[tokio::test]
    async fn patch_revs_increase_and_send_only_changes() {
        let mut ui = Ui::new(BridgeConfig::default());
        ui.init().await;
        let first = ui.patch("chat").await;
        ui.inject(Event::Harness(HarnessEvent::AgentChunk("hel".into())))
            .await;
        let second = ui.patch("chat").await;
        ui.inject(Event::Harness(HarnessEvent::AgentChunk("lo\nworld".into())))
            .await;
        let third = ui.patch("chat").await;
        let rev = |p: &Value| p["rev"].as_u64().unwrap();
        assert_eq!(rev(&second), rev(&first) + 1);
        assert_eq!(rev(&third), rev(&second) + 1);
        assert_eq!(third["start"], 1, "unchanged header is not resent");
        assert_eq!(third["lines"], json!(["hello", "world", ""]));

        ui.action("refresh", json!({"panel": "chat"})).await;
        let full = ui.patch("chat").await;
        assert_eq!(full["start"], 0);
        assert!(rev(&full) > rev(&third));
        assert_eq!(full["extmarks"]["marks"][0]["hl"], "MhAssistant");
    }

    #[tokio::test]
    async fn approval_is_one_shot() {
        let mut ui = Ui::new(BridgeConfig::default());
        ui.init().await;
        let (id, rx) = ui.approval().await;
        let res = ui
            .action("approve", json!({"approval_id": id, "scope": "once"}))
            .await;
        assert_eq!(res["result"]["ok"], true);
        assert_eq!(
            rx.await.unwrap(),
            PermissionDecision::SelectOption("allow_once".into())
        );
        let res = ui
            .action("approve", json!({"approval_id": id, "scope": "once"}))
            .await;
        assert_eq!(res["error"]["code"], ERR_STALE_APPROVAL);
        let res = ui
            .action("reject", json!({"approval_id": "ap_unknown"}))
            .await;
        assert_eq!(res["error"]["code"], ERR_STALE_APPROVAL);

        let (id2, rx) = ui.approval().await;
        assert_ne!(id, id2);
        ui.action("approve", json!({"approval_id": id2, "scope": "session"}))
            .await;
        assert_eq!(
            rx.await.unwrap(),
            PermissionDecision::AllowAlways("allow_always".into())
        );

        let (id3, rx) = ui.approval().await;
        ui.action("reject", json!({"approval_id": id3, "reason": "no"}))
            .await;
        assert_eq!(rx.await.unwrap(), PermissionDecision::Reject);
    }

    #[tokio::test]
    async fn approval_expires_and_eof_rejects_pending() {
        let cfg = BridgeConfig {
            approval_ttl: Duration::from_millis(150),
            ..BridgeConfig::default()
        };
        let mut ui = Ui::new(cfg);
        ui.init().await;
        let (id, rx) = ui.approval().await;
        assert_eq!(rx.await.unwrap(), PermissionDecision::Reject);
        let res = ui
            .action("approve", json!({"approval_id": id, "scope": "once"}))
            .await;
        assert_eq!(res["error"]["code"], ERR_STALE_APPROVAL);

        let mut ui = Ui::new(BridgeConfig::default());
        ui.init().await;
        let (_, rx) = ui.approval().await;
        ui.writer.shutdown().await.unwrap();
        assert_eq!(rx.await.unwrap(), PermissionDecision::Reject);
        assert_eq!(ui.handle.task.await.unwrap(), ExitReason::Eof);
    }

    #[tokio::test]
    async fn worker_actions_require_inventory_and_open_term_uses_argv() {
        let cfg = BridgeConfig {
            harness_bin: "/abs/mini-harness".into(),
            fleet: Some(resolve_fleet_client_target(Some("127.0.0.1:1"), None, None)),
            ..BridgeConfig::default()
        };
        let mut ui = Ui::new(cfg);
        ui.init().await;
        // Wait for the initial (failing) fetch so it cannot overwrite the injected list.
        loop {
            let patch = ui.patch("workers").await;
            if patch["lines"].to_string().contains("fleet unavailable") {
                break;
            }
        }
        let worker = serde_json::from_value(json!({
            "id": "w-12", "hostname": "h", "os": "linux", "arch": "x86_64", "version": "1",
            "cwd": "/", "tags": [], "permission": "plan", "allow_outside_workspace": false,
            "prompt": false, "peer": "p", "connected_secs": 1, "rtt_ms": null,
            "status": "online", "active_tasks": 0, "inflight": 0
        }))
        .unwrap();
        ui.inject(Event::Workers(Ok(FleetListSnapshot {
            workers: vec![worker],
            acp_active: 0,
            acp_max: 1,
        })))
        .await;
        let res = ui.action("open_shell", json!({"worker_id": "w-12"})).await;
        assert_eq!(res["result"]["ok"], true);
        let term = ui.notification(|m| m["method"] == "view/open_term").await;
        assert_eq!(
            term["params"]["cmd"],
            json!([
                "/abs/mini-harness",
                "nvim-bridge",
                "--shell",
                "w-12",
                "--fleet-server",
                "127.0.0.1:1"
            ])
        );
        let res = ui
            .action(
                "worker_control",
                json!({"worker_id": "w-12", "op": "drain"}),
            )
            .await;
        assert_eq!(res["error"]["code"], ERR_DENIED);
    }

    impl Ui {
        async fn init_native(&mut self) -> Value {
            self.request("ui/init", json!({"protocol": 1, "panels": []}))
                .await
        }

        async fn next(&mut self, method: &str, tab: &str) -> Value {
            self.notification(|m| m["method"] == method && m["params"]["tab"] == tab)
                .await["params"]
                .clone()
        }
    }

    #[tokio::test]
    async fn tabs_open_submit_and_close() {
        let mut ui = Ui::new(BridgeConfig::default());
        let early = ui.request("tab/open", json!({})).await;
        assert_eq!(early["error"]["code"], ERR_INVALID_REQUEST);
        assert_eq!(ui.init_native().await["result"]["tab"], DEFAULT_TAB);

        let res = ui.request("tab/open", json!({})).await;
        assert_eq!(res["result"]["tab"], "t2");
        assert!(
            !ui.notifications.iter().any(|m| m["params"]["tab"] == "t2"),
            "the response comes first"
        );
        let catalog = ui.next("catalog/update", "t2").await;
        assert!(!catalog["commands"].as_array().unwrap().is_empty());
        assert_eq!(catalog["modes"][1]["value"], "plan");

        let res = ui
            .request("repl/submit", json!({"tab": "t2", "text": "hello"}))
            .await;
        assert_eq!(res["result"]["accepted"], true);
        assert_eq!(ui.next("history/append", "t2").await["entry"], "hello");
        let patch = ui.next("view/patch", "t2").await;
        assert_eq!(patch["ops"][0]["op"], "begin");
        assert_eq!(patch["ops"][0]["block_kind"], "user");

        // A mode change goes through the core and back out as status.
        ui.request("repl/submit", json!({"tab": "t2", "text": "/mode plan"}))
            .await;
        ui.notification(|m| {
            m["method"] == "status/update"
                && m["params"]["tab"] == "t2"
                && m["params"]["status"]["mode"] == "plan"
        })
        .await;

        // Each tab has its own transcript.
        ui.request("view/resync", json!({"tab": "t1"})).await;
        assert_eq!(ui.next("view/snapshot", "t1").await["blocks"], json!([]));

        let res = ui
            .request(
                "repl/complete",
                json!({"tab": "t2", "line": "/mo", "cursor": 3}),
            )
            .await;
        assert_eq!(res["result"]["items"][0]["word"], "/model");

        let res = ui.request("tab/focus", json!({"tab": "t1"})).await;
        assert_eq!(res["result"]["ok"], true);
        let res = ui.request("tab/close", json!({"tab": "t2"})).await;
        assert_eq!(res["result"]["active"], "t1");
        let res = ui
            .request("repl/submit", json!({"tab": "t2", "text": "x"}))
            .await;
        assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);
        let res = ui.request("tab/open", json!({"worker": "w-1"})).await;
        assert_eq!(res["error"]["code"], ERR_DENIED);
        let res = ui.request("panel/action", json!({"panel": "nope"})).await;
        assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);
    }

    #[tokio::test]
    async fn tab_approval_rejects_stale_hash_and_unapplied_edits() {
        let (inbound, _rx) = mpsc::channel(8);
        let mut actor = UiActor::new(BridgeConfig::default(), inbound).unwrap();
        actor.state.initialized = true;
        // Start a turn without a driver so it stays open.
        let tab = actor.state.tabs.get_mut(DEFAULT_TAB).unwrap();
        tab.core
            .handle(CoreInput::Cmd(ReplCommand::Submit("go".into())));
        tab.turn = 1;

        let (reply, mut rx) = oneshot::channel();
        let pending = PendingPermission {
            title: "edit a.rs".into(),
            kind: Some("edit".into()),
            summary: String::new(),
            options: vec![PermissionOption {
                option_id: "yes".into(),
                name: "yes".into(),
                kind: "allow_once".into(),
            }],
            input: json!({}),
            reply,
        };
        let diff = DiffData {
            path: "a.rs".into(),
            new: "b".into(),
            ..DiffData::default()
        };
        actor.handle(Inbound::event(Event::Tab {
            tab: DEFAULT_TAB.into(),
            event: TabEvent::Permission { pending, diff },
        }));
        let requested = actor
            .outbox
            .iter()
            .find(|m| m["method"] == "approval/requested")
            .unwrap()["params"]
            .clone();
        let id = requested["approval_id"].clone();
        let hash = requested["hash"].clone();

        let mut decide = |extra: Value| {
            let mut params = json!({"tab": DEFAULT_TAB, "id": id});
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            actor.tab_method("approval/decide", &params)
        };
        for shown in [json!("deadbeef"), Value::Null] {
            let err = decide(json!({"decision": "AllowOnce", "shown": shown})).unwrap_err();
            assert_eq!(err.0, ERR_STALE_HASH);
        }
        let err =
            decide(json!({"decision": "AllowEdited", "content": "c", "shown": hash})).unwrap_err();
        assert_eq!(err.0, ERR_DENIED);
        assert!(rx.try_recv().is_err(), "still pending");

        decide(json!({"decision": "AllowOnce", "shown": hash})).unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            PermissionDecision::SelectOption("yes".into())
        );
        let err = decide(json!({"decision": "Deny", "shown": hash})).unwrap_err();
        assert_eq!(err.0, ERR_STALE_APPROVAL);
    }

    #[tokio::test]
    async fn log_subscribe_snapshot_get_and_clear() {
        use tracing_subscriber::layer::SubscriberExt;
        let (layer, diag) = harness_diag::build_layer(harness_diag::DiagConfig::default()).unwrap();
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || tracing::warn!("bridge test record"));
        let mut ui = Ui::new(BridgeConfig {
            logs: Some(diag.store),
            ..BridgeConfig::default()
        });
        ui.init().await;
        let res = ui
            .request("log/subscribe", json!({"tab": "t1", "min_level": "warn"}))
            .await;
        assert_eq!(res["result"]["ok"], true);
        let snap = ui.next("log/snapshot", "t1").await;
        assert_eq!(snap["records"][0]["message"], "bridge test record");
        let seq = snap["seq"].clone();
        let res = ui.request("log/get", json!({"seq": seq})).await;
        assert_eq!(res["result"]["record"]["level"], "warn");
        ui.request("log/clear", json!({"tab": "t1"})).await;
        assert_eq!(ui.next("log/snapshot", "t1").await["records"], json!([]));
        let res = ui.request("log/get", json!({"seq": seq})).await;
        assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);
    }

    #[test]
    fn diff_is_built_from_edit_arguments() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "let a = 1;\n").unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let d = build_diff(
            &guard,
            "edit",
            "",
            &json!({"path": "a.rs", "old_text": "1", "new_text": "2"}),
        );
        assert_eq!(
            (d.old.as_str(), d.new.as_str()),
            ("let a = 1;\n", "let a = 2;\n")
        );
        assert_eq!(d.filetype, "rust");
        let d = build_diff(&guard, "shell", "", &json!({"rawInput": {"command": "ls"}}));
        assert!(d.old.is_empty() && d.new.contains("\"command\": \"ls\""));
        let d = build_diff(
            &guard,
            "edit",
            "",
            &json!({"path": "../outside", "content": "x"}),
        );
        assert!(d.old.is_empty(), "never reads outside the workspace");
    }

    fn media_ui(data_dir: &Path) -> Ui {
        Ui::new(BridgeConfig {
            data_dir: Some(data_dir.to_path_buf()),
            ..BridgeConfig::default()
        })
    }

    impl Ui {
        async fn method(&mut self, method: &str) -> Value {
            self.notification(|m| m["method"] == method).await["params"].clone()
        }

        /// Collects shell output until the shell exits.
        async fn shell_transcript(&mut self, id: &str) -> (String, i64) {
            let mut out = Vec::new();
            loop {
                let msg = self
                    .notification(|m| m["method"] == "shell/output" || m["method"] == "shell/exit")
                    .await;
                assert_eq!(msg["params"]["id"], id);
                if msg["method"] == "shell/exit" {
                    let code = msg["params"]["code"].as_i64().expect("code");
                    return (String::from_utf8_lossy(&out).into_owned(), code);
                }
                let b64 = msg["params"]["b64"].as_str().expect("b64");
                out.extend(b64_decode(b64).expect("base64"));
            }
        }
    }

    #[tokio::test]
    async fn cast_open_ctl_close() {
        let dir = tempfile::tempdir().expect("tempdir");
        let recordings = dir.path().join("recordings");
        std::fs::create_dir_all(&recordings).expect("mkdir");
        std::fs::write(
            recordings.join("demo.cast"),
            "{\"version\":2,\"width\":80,\"height\":24}\n[0.0,\"o\",\"first\"]\n\
             [50.0,\"m\",\"mid\"]\n[100.0,\"o\",\"last\"]\n",
        )
        .expect("write cast");
        let mut ui = media_ui(dir.path());
        ui.init_native().await;

        let res = ui.request("cast/open", json!({"path": "demo.cast"})).await;
        let id = res["result"]["id"].as_str().expect("id").to_string();
        let hud = ui.method("cast/hud").await;
        assert_eq!(hud["id"], id.as_str());
        assert_eq!(hud["duration"], 100.0);
        assert_eq!(hud["paused"], false);
        assert_eq!(hud["markers"][0]["time"], 50.0);
        let frame = ui.method("cast/frame").await;
        assert_eq!(frame["b64"], encode_base64(b"first").as_str());

        let ctl = |op: &str, value: Value| json!({"id": id, "op": op, "value": value});
        let res = ui
            .request("cast/ctl", ctl("toggle_pause", Value::Null))
            .await;
        assert_eq!(res["result"]["paused"], true);
        let res = ui.request("cast/ctl", ctl("seek_percent", json!(50))).await;
        assert_eq!(res["result"]["position"], 50.0);
        assert_eq!(res["result"]["marker_index"], 1);
        ui.notification(|m| m["method"] == "cast/frame" && m["params"]["position"] == 50.0)
            .await;
        let res = ui.request("cast/ctl", ctl("speed", json!(4))).await;
        assert_eq!(res["result"]["speed"], 4.0);
        ui.notification(|m| m["method"] == "cast/hud" && m["params"]["speed"] == 4.0)
            .await;

        // The shape cast.lua sends: `action` and no id.
        let res = ui
            .request("cast/ctl", json!({"action": "pause", "value": false}))
            .await;
        assert_eq!(res["result"]["paused"], false);
        // The tick advances playback on its own.
        ui.notification(|m| {
            m["method"] == "cast/hud" && m["params"]["position"].as_f64() > Some(50.0)
        })
        .await;

        let res = ui.request("cast/close", json!({"id": id})).await;
        assert_eq!(res["result"]["closed"], true);
        let res = ui.request("cast/ctl", ctl("play", Value::Null)).await;
        assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);
    }

    #[tokio::test]
    async fn cast_open_is_confined() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("recordings")).expect("mkdir");
        let outside = dir.path().join("outside.cast");
        std::fs::write(&outside, "{\"version\":2,\"width\":80,\"height\":24}\n").expect("write");
        let mut ui = media_ui(dir.path());
        ui.init_native().await;
        for path in [outside.to_str().expect("utf8"), "../outside.cast"] {
            let res = ui.request("cast/open", json!({"path": path})).await;
            assert_eq!(res["error"]["code"], ERR_DENIED, "{path}: {res}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_open_streams_output_and_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ui = media_ui(dir.path());
        ui.init_native().await;
        let res = ui
            .request(
                "shell/open",
                json!({"cmd": "echo bridge_pty_ok", "record_cast": "run.cast"}),
            )
            .await;
        let id = res["result"]["id"].as_str().expect("id").to_string();
        let (text, code) = ui.shell_transcript(&id).await;
        assert!(text.contains("bridge_pty_ok"), "{text}");
        assert_eq!(code, 0);
        assert!(dir.path().join("recordings/run.cast").is_file());
        let res = ui
            .request("shell/open", json!({"record_cast": "../x.cast"}))
            .await;
        assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_input_resize_and_close() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ui = media_ui(dir.path());
        ui.init_native().await;
        let res = ui
            .request(
                "shell/open",
                json!({"id": "a", "cmd": "read x; stty size; echo got_$x"}),
            )
            .await;
        assert_eq!(res["result"]["id"], "a");
        let res = ui
            .request("shell/resize", json!({"id": "a", "cols": 100, "rows": 30}))
            .await;
        assert_eq!(res["result"]["ok"], true);
        ui.request("shell/input", json!({"id": "a", "data": "he"}))
            .await;
        ui.request(
            "shell/input",
            json!({"id": "a", "b64": encode_base64(b"y\n")}),
        )
        .await;
        let (text, code) = ui.shell_transcript("a").await;
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("30 100"), "{text}");
        assert!(text.contains("got_hey"), "{text}");

        ui.request(
            "shell/open",
            json!({"id": "b", "cmd": "echo $$; exec sleep 60"}),
        )
        .await;
        let out = ui.method("shell/output").await;
        let pid = String::from_utf8(b64_decode(out["b64"].as_str().expect("b64")).expect("base64"))
            .expect("utf8")
            .trim()
            .parse::<i32>()
            .expect("pid");
        let res = ui.request("shell/close", json!({"id": "b"})).await;
        assert_eq!(res["result"]["closed"], true);
        // SAFETY: signal 0 only checks that the process still exists.
        let alive = || unsafe { libc::kill(pid, 0) } == 0;
        for _ in 0..200 {
            if !alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!alive(), "shell/close left the child running");
        let res = ui
            .request("shell/input", json!({"id": "b", "data": "x"}))
            .await;
        assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn slash_shell_opens_a_terminal_in_native_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ui = media_ui(dir.path());
        ui.init_native().await;
        ui.request(
            "repl/submit",
            json!({"tab": "t1", "text": "/shell echo slash_ok"}),
        )
        .await;
        let opened = ui.method("shell/opened").await;
        assert_eq!(opened["tab"], "t1");
        let (text, code) = ui
            .shell_transcript(opened["id"].as_str().expect("id"))
            .await;
        assert!(text.contains("slash_ok"), "{text}");
        assert_eq!(code, 0);
    }

    #[tokio::test]
    async fn slash_replay_opens_a_cast_in_native_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let recordings = dir.path().join("recordings");
        std::fs::create_dir_all(&recordings).expect("mkdir");
        std::fs::write(
            recordings.join("demo.cast"),
            "{\"version\":2,\"width\":80,\"height\":24}\n[0.0,\"o\",\"first\"]\n",
        )
        .expect("write cast");
        let mut ui = media_ui(dir.path());
        ui.init_native().await;
        let res = ui
            .request(
                "repl/submit",
                json!({"tab": "t1", "text": "/replay demo.cast"}),
            )
            .await;
        assert_eq!(res["result"]["accepted"], true);
        let opened = ui.method("cast/opened").await;
        assert_eq!(opened["id"], "c1");
        assert_eq!(opened["title"], "demo");
        assert_eq!(opened["width"], 80);
        assert_eq!(opened["height"], 24);
        assert_eq!(opened["duration"], 0.0);
    }

    #[tokio::test]
    async fn catalog_backends_populated_and_backend_picker_switches_backend() {
        let mut ui = Ui::new(BridgeConfig::default());
        ui.init_native().await;

        let res = ui.request("tab/open", json!({})).await;
        assert_eq!(res["result"]["tab"], "t2");
        let catalog = ui.next("catalog/update", "t2").await;
        let backends = catalog["backends"].as_array().expect("backends array");
        let ids: Vec<&str> = backends.iter().filter_map(|b| b["id"].as_str()).collect();
        assert_eq!(ids, vec!["agy", "claude", "opencode"]);
        assert!(
            backends
                .iter()
                .all(|b| b["description"].as_str().is_some_and(|d| !d.is_empty())),
            "every backend catalog item should carry a description: {backends:?}"
        );

        let submit = ui
            .request("repl/submit", json!({"tab": "t2", "text": "/backend"}))
            .await;
        assert_eq!(submit["result"]["accepted"], true);

        let intent = ui.next("ui/intent", "t2").await;
        assert_eq!(intent["intent"], "open_picker");
        assert_eq!(intent["kind"], "backend");
        assert_eq!(intent["command"], "backend");
        let items = intent["items"].as_array().expect("picker items");
        let item_ids: Vec<&str> = items.iter().filter_map(|i| i["id"].as_str()).collect();
        assert_eq!(item_ids, vec!["agy", "claude", "opencode"]);

        // Picking a backend routes through ReplCore and reaches run_slash("backend", "claude").
        let pick_id = intent["pick_id"].as_u64().expect("pick_id");
        let pick = ui
            .request(
                "ui/pick_result",
                json!({"tab": "t2", "picker_id": pick_id, "selected": "claude"}),
            )
            .await;
        assert_eq!(pick["result"]["ok"], true);
        let notice = ui.next("notify", "t2").await;
        assert!(
            notice["message"]
                .as_str()
                .is_some_and(|m| m.contains("no agent session")),
            "expected --no-connect notice after picking backend: {notice}"
        );

        // Verify /backend switching updates spec.config.backend and clears session/lock.
        let dir = tempfile::tempdir().expect("tempdir");
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let spec = SessionSpec {
            config: HarnessConfig {
                cwd: dir.path().to_path_buf(),
                ..HarnessConfig::default()
            },
            guard,
            remote_addr: None,
            remote_token: None,
            remote_tls: None,
            remote_backend_override: None,
        };
        let (inbound, _rx) = mpsc::channel(8);
        let mut actor = UiActor::new(
            BridgeConfig {
                session: Some(spec),
                ..BridgeConfig::default()
            },
            inbound,
        )
        .unwrap();
        actor.state.initialized = true;
        actor.run_slash(DEFAULT_TAB, "backend", "claude");
        let tab = &actor.state.tabs[DEFAULT_TAB];
        assert_eq!(
            tab.spec.as_ref().unwrap().config.backend,
            BackendPreset::Claude
        );
        assert_eq!(tab.info.backend, "claude");
        assert!(tab.session.is_none());
        assert!(tab.lock.is_none());
        assert!(tab.connecting, "connect_tab should start reconnecting");
    }

    #[tokio::test]
    async fn slash_exit_and_quit_emit_ui_quit() {
        let mut ui = Ui::new(BridgeConfig::default());
        ui.init_native().await;

        for cmd in ["/exit", "/quit"] {
            let res = ui
                .request("repl/submit", json!({"tab": DEFAULT_TAB, "text": cmd}))
                .await;
            assert_eq!(res["result"]["accepted"], true);
            let quit = ui.next("ui/quit", DEFAULT_TAB).await;
            assert_eq!(quit["tab"], DEFAULT_TAB);
        }
    }

    #[tokio::test]
    async fn connect_tab_emits_connecting_status_and_failed_clears_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let spec = SessionSpec {
            config: HarnessConfig {
                cwd: dir.path().to_path_buf(),
                ..HarnessConfig::default()
            },
            guard,
            remote_addr: None,
            remote_token: None,
            remote_tls: None,
            remote_backend_override: None,
        };
        let (inbound, _rx) = mpsc::channel(8);
        let mut actor = UiActor::new(
            BridgeConfig {
                session: Some(spec),
                ..BridgeConfig::default()
            },
            inbound,
        )
        .unwrap();
        actor.state.initialized = true;

        actor.connect_tab(DEFAULT_TAB);
        let connecting_status = actor
            .outbox
            .iter()
            .rev()
            .find(|m| m["method"] == "status/update" && m["params"]["tab"] == DEFAULT_TAB)
            .expect("connect_tab must emit status/update");
        assert_eq!(connecting_status["params"]["status"]["connecting"], true);

        actor.outbox.clear();
        actor.handle(Inbound::event(Event::Tab {
            tab: DEFAULT_TAB.into(),
            event: TabEvent::Failed("boom".into()),
        }));
        let failed_status = actor
            .outbox
            .iter()
            .rev()
            .find(|m| m["method"] == "status/update" && m["params"]["tab"] == DEFAULT_TAB)
            .expect("TabEvent::Failed must emit status/update");
        assert_eq!(failed_status["params"]["status"]["connecting"], false);
        assert_eq!(failed_status["params"]["status"]["busy"], false);
    }

    #[test]
    fn parse_model_slash_args_splits_model_and_reasoning() {
        assert_eq!(
            parse_model_slash_args("gemini-4-hydrogen high"),
            Ok(("gemini-4-hydrogen".to_string(), Some("high".to_string())))
        );
        assert_eq!(
            parse_model_slash_args("deepseek/deepseek-flash medium"),
            Ok((
                "deepseek/deepseek-flash".to_string(),
                Some("medium".to_string())
            ))
        );
        assert_eq!(
            parse_model_slash_args("opus"),
            Ok(("opus".to_string(), None))
        );
        assert!(parse_model_slash_args("a b c").is_err());
    }

    #[tokio::test]
    async fn model_picker_intent_includes_backend_and_reasoning_and_pick_result_parses() {
        let (inbound, _rx) = mpsc::channel(8);
        let mut actor = UiActor::new(BridgeConfig::default(), inbound).unwrap();
        actor.state.initialized = true;

        {
            let tab = actor.state.tabs.get_mut(DEFAULT_TAB).expect("default tab");
            tab.info = SessionInfo {
                backend: "agy".into(),
                model: Some("gemini-4-neon".into()),
                reasoning: Some("high".into()),
                models: vec!["gemini-4-neon".into(), "gemini-4-hydrogen".into()],
                reasoning_levels: vec![
                    "low".into(),
                    "medium".into(),
                    "high".into(),
                    "xhigh".into(),
                ],
                ..SessionInfo::default()
            };
        }
        actor.sync_tab(DEFAULT_TAB);
        actor.outbox.clear();

        actor.feed(
            DEFAULT_TAB,
            CoreInput::Cmd(ReplCommand::Submit("/model".into())),
        );
        let intent = actor
            .outbox
            .iter()
            .find(|m| m["method"] == "ui/intent")
            .expect("ui/intent for /model")
            .clone();
        let params = &intent["params"];
        assert_eq!(params["command"], "model");
        assert_eq!(params["backend"], "agy");
        assert_eq!(params["current"], "gemini-4-neon");
        assert_eq!(params["current_reasoning"], "high");
        assert_eq!(
            params["reasoning_levels"],
            json!(["low", "medium", "high", "xhigh"])
        );

        let pick_id = params["pick_id"].as_u64().expect("pick_id");
        actor.outbox.clear();
        let res = actor
            .tab_method(
                "ui/pick_result",
                &json!({
                    "tab": DEFAULT_TAB,
                    "picker_id": pick_id,
                    "value": "gemini-4-hydrogen high"
                }),
            )
            .expect("ui/pick_result ok");
        assert_eq!(res["ok"], true);
        assert!(actor.state.tabs[DEFAULT_TAB].pick.is_none());

        // Verify the combined "<model> <reasoning>" value was dispatched through ReplCore
        // to run_slash("model", "gemini-4-hydrogen high") (and not rejected as bad usage).
        let notice = actor
            .outbox
            .iter()
            .find(|m| m["method"] == "notify")
            .expect("expected --no-connect notice from run_slash(model)");
        assert!(
            notice["params"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("session is not connected yet")),
            "unexpected notice: {notice}"
        );

        // When reasoning_levels is empty, /model ui/intent falls back to default/low/medium/high.
        {
            let tab = actor.state.tabs.get_mut(DEFAULT_TAB).expect("default tab");
            tab.info.backend = "claude".into();
            tab.info.reasoning = None;
            tab.info.reasoning_levels.clear();
        }
        actor.sync_tab(DEFAULT_TAB);
        actor.outbox.clear();
        actor.feed(
            DEFAULT_TAB,
            CoreInput::Cmd(ReplCommand::Submit("/model".into())),
        );
        let fallback_intent = actor
            .outbox
            .iter()
            .find(|m| m["method"] == "ui/intent")
            .expect("fallback ui/intent");
        assert_eq!(fallback_intent["params"]["backend"], "claude");
        assert!(fallback_intent["params"]["current_reasoning"].is_null());
        assert_eq!(
            fallback_intent["params"]["reasoning_levels"],
            json!(["default", "low", "medium", "high"])
        );
    }

    #[tokio::test]
    async fn grouped_model_picker_includes_all_backends_and_switches_backend_on_pick() {
        let dir = tempfile::tempdir().expect("tempdir");
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let spec = SessionSpec {
            config: HarnessConfig {
                cwd: dir.path().to_path_buf(),
                ..HarnessConfig::default()
            },
            guard,
            remote_addr: None,
            remote_token: None,
            remote_tls: None,
            remote_backend_override: None,
        };
        let (inbound, _rx) = mpsc::channel(8);
        let mut actor = UiActor::new(
            BridgeConfig {
                session: Some(spec),
                ..BridgeConfig::default()
            },
            inbound,
        )
        .unwrap();
        actor.state.initialized = true;
        {
            let tab = actor.state.tabs.get_mut(DEFAULT_TAB).expect("default tab");
            tab.info = SessionInfo {
                backend: "agy".into(),
                model: Some("gemini-4-neon".into()),
                reasoning: Some("high".into()),
                models: vec!["gemini-4-neon".into(), "gemini-4-hydrogen".into()],
                reasoning_levels: vec!["low".into(), "medium".into(), "high".into()],
                ..SessionInfo::default()
            };
        }
        actor.sync_tab(DEFAULT_TAB);
        actor.outbox.clear();

        actor.feed(
            DEFAULT_TAB,
            CoreInput::Cmd(ReplCommand::Submit("/model".into())),
        );
        let intent = actor
            .outbox
            .iter()
            .find(|m| m["method"] == "ui/intent")
            .expect("ui/intent for /model");
        let items = intent["params"]["items"]
            .as_array()
            .expect("grouped items array");
        let headers: Vec<&str> = items
            .iter()
            .filter(|i| i["header"].as_bool() == Some(true))
            .filter_map(|i| i["backend"].as_str())
            .collect();
        assert_eq!(headers, vec!["agy", "claude", "opencode"]);
        assert!(
            items.iter().any(|i| {
                i["id"].as_str() == Some("deepseek/deepseek-flash")
                    && i["backend"].as_str() == Some("opencode")
            }),
            "opencode section should include deepseek/deepseek-flash: {items:?}"
        );

        actor.outbox.clear();
        actor.run_slash(
            DEFAULT_TAB,
            "model",
            "backend:opencode deepseek/deepseek-flash medium",
        );
        let tab = &actor.state.tabs[DEFAULT_TAB];
        assert_eq!(
            tab.spec.as_ref().unwrap().config.backend,
            BackendPreset::OpenCode
        );
        assert_eq!(
            tab.spec.as_ref().unwrap().config.model.as_deref(),
            Some("deepseek/deepseek-flash")
        );
        assert_eq!(
            tab.spec.as_ref().unwrap().config.reasoning.as_deref(),
            Some("medium")
        );
        assert_eq!(tab.info.backend, "opencode");
        assert_eq!(tab.info.model.as_deref(), Some("deepseek/deepseek-flash"));
        assert_eq!(tab.info.reasoning.as_deref(), Some("medium"));
        assert!(tab.session.is_none());
        assert!(tab.lock.is_none());
        assert!(tab.connecting, "cross-backend /model pick must reconnect");

        // Same-backend prefix strips backend:<id> and takes the same-backend path.
        actor.outbox.clear();
        actor.run_slash(
            DEFAULT_TAB,
            "model",
            "backend:opencode opencode/big-pickle high",
        );
        let notice = actor
            .outbox
            .iter()
            .find(|m| m["method"] == "notify")
            .expect("same-backend path notice when session is not ready yet");
        assert!(
            notice["params"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("session is not connected yet")),
            "unexpected notice: {notice}"
        );
    }

    fn slash_spec(dir: &Path, custom_cmd: &str) -> SessionSpec {
        SessionSpec {
            config: HarnessConfig {
                backend: BackendPreset::Custom,
                custom_cmd: Some(custom_cmd.to_string()),
                cwd: dir.to_path_buf(),
                disable_mcp: true,
                persist_history: false,
                ..HarnessConfig::default()
            },
            guard: WorkspaceGuard::new(dir.to_path_buf(), false).unwrap(),
            remote_addr: None,
            remote_token: None,
            remote_tls: None,
            remote_backend_override: None,
        }
    }

    fn slash_config(dir: &Path, custom_cmd: &str) -> BridgeConfig {
        let workspace = dir.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        BridgeConfig {
            session: Some(slash_spec(&workspace, custom_cmd)),
            data_dir: Some(dir.join("data")),
            history_dir: Some(dir.join("history")),
            settings_path: Some(dir.join("settings.json")),
            ..BridgeConfig::default()
        }
    }

    /// A saved session with an id unique to this process, as lock files are shared.
    fn saved_session(dir: &Path, name: &str) -> String {
        let id = format!("{name}-{}", random_hex_secure(8).unwrap());
        let store = HistoryStore::new(dir.join("history"));
        store.init_session(&id, "agy", "fake", dir, None).unwrap();
        store
            .append_turn(&id, "user", "first prompt here", None)
            .unwrap();
        store
            .append_turn(&id, "assistant", "an answer", None)
            .unwrap();
        id
    }

    impl Ui {
        async fn submit(&mut self, text: &str) {
            let res = self
                .request("repl/submit", json!({"tab": "t1", "text": text}))
                .await;
            assert_eq!(res["result"]["accepted"], true, "{text}");
        }

        /// Reads until a message containing `needle`, rejecting any unwired command.
        async fn expect_text(&mut self, needle: &str) -> Value {
            let msg = self.notification(|m| m.to_string().contains(needle)).await;
            assert!(!msg.to_string().contains("not available"), "{msg}");
            msg
        }
    }

    #[tokio::test]
    async fn slash_commands_are_all_wired_in_native_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_layer, diag) = harness_diag::build_layer(Default::default()).unwrap();
        let mut cfg = slash_config(dir.path(), "false");
        cfg.logs = Some(diag.store);
        cfg.capture = Some(diag.capture);
        std::fs::write(dir.path().join("ws/hello.txt"), "```\nmarker_line\n```\n").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "outside").unwrap();
        let mut ui = Ui::new(cfg);
        ui.init_native().await;

        for (command, expected) in [
            ("/ls", "hello.txt"),
            ("/read hello.txt", "marker_line"),
            ("/open hello.txt", "marker_line"),
            ("/read ../secret.txt", "/read ../secret.txt:"),
            ("/read missing.txt", "/read missing.txt:"),
            ("/primer status", "primer o"),
            ("/role", "coder/claude ="),
            ("/role fast agy test-model", "fast/agy = test-model"),
            ("/role wizard agy x", "unknown or non-configurable role"),
            ("/debug tail 5", "/debug tail 5"),
            ("/debug clear", "/debug clear"),
            ("/debug nonsense", "Usage: /debug"),
            ("/debug", "debug panel"),
            ("/session", "session:  not connected"),
            ("/history", "no saved sessions"),
            ("/compact", "nothing to compact"),
            ("/subagent", "Usage: /subagent"),
        ] {
            ui.submit(command).await;
            ui.expect_text(expected).await;
        }
        let settings = std::fs::read_to_string(dir.path().join("settings.json")).unwrap();
        assert!(settings.contains("test-model"));
        assert!(
            !ui.notifications
                .iter()
                .any(|m| m.to_string().contains("not available"))
        );

        // Output added by the bridge survives a resync, and /clear drops it.
        ui.request("view/resync", json!({"tab": "t1"})).await;
        let snapshot = ui.next("view/snapshot", "t1").await;
        assert!(snapshot["blocks"].to_string().contains("marker_line"));
        ui.submit("/clear").await;
        ui.notifications.clear();
        ui.request("view/resync", json!({"tab": "t1"})).await;
        assert_eq!(ui.next("view/snapshot", "t1").await["blocks"], json!([]));
    }

    #[tokio::test]
    async fn slash_record_writes_a_recording_and_a_cast() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ui = Ui::new(slash_config(dir.path(), "false"));
        ui.init_native().await;
        ui.submit("/record start").await;
        ui.expect_text("recording to ").await;
        ui.submit("/ls").await;
        ui.submit("/record stop").await;
        ui.expect_text("recording saved: ").await;

        let files: Vec<PathBuf> = std::fs::read_dir(dir.path().join("data/recordings"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        let find = |suffix: &str| {
            let path = files
                .iter()
                .find(|p| p.to_string_lossy().ends_with(suffix))
                .expect(suffix);
            std::fs::read_to_string(path).unwrap()
        };
        assert!(find(".mhrec.jsonl").contains("/ls ."));
        assert!(find(".cast").starts_with('{'));
        ui.submit("/record stop").await;
        ui.expect_text("not recording").await;
    }

    #[tokio::test]
    async fn sessions_list_preview_picker_and_lock_refusal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let free = saved_session(dir.path(), "free");
        let held = saved_session(dir.path(), "held");
        let _lock = SessionLock::try_acquire_as("local", &held, "terminal").unwrap();
        let mut ui = Ui::new(slash_config(dir.path(), "false"));
        ui.init_native().await;
        // `ui/init` connects the first tab, and a session cannot be replaced meanwhile.
        ui.expect_text("agent connection failed").await;

        let res = ui.request("sessions/list", json!({"tab": "t1"})).await;
        let sessions = res["result"]["sessions"].as_array().unwrap().clone();
        assert_eq!(sessions.len(), 2);
        let find = |id: &str| sessions.iter().find(|s| s["id"] == id).unwrap();
        assert_eq!(find(&free)["locked"], false);
        assert_eq!(find(&free)["message_count"], 2);
        assert_eq!(find(&free)["first_prompt"], "first prompt here");
        assert_eq!(find(&held)["locked"], true);
        assert!(find(&held)["label"].as_str().unwrap().starts_with("🔒"));
        let res = ui.request("sessions/list", json!({"limit": 1})).await;
        assert_eq!(res["result"]["sessions"].as_array().unwrap().len(), 1);

        let res = ui.request("sessions/preview", json!({"id": free})).await;
        let lines = res["result"]["lines"].to_string();
        assert!(lines.contains("user: first prompt here"), "{lines}");
        assert!(lines.contains("backend  agy/default"), "{lines}");
        let res = ui.request("sessions/preview", json!({"id": "nope"})).await;
        assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);

        let res = ui
            .request("sessions/resume", json!({"tab": "t1", "id": held}))
            .await;
        assert_eq!(res["error"]["code"], ERR_DENIED);
        assert!(
            res["error"]["message"]
                .as_str()
                .unwrap()
                .contains("already open")
        );
        ui.submit(&format!("/resume {held}")).await;
        ui.expect_text("cannot resume").await;

        ui.submit("/sessions").await;
        let picker = ui.method("ui/intent").await;
        assert_eq!(picker["kind"], "session");
        assert_eq!(picker["items"].as_array().unwrap().len(), 2);
        ui.request(
            "ui/pick_result",
            json!({"tab": "t1", "pick_id": picker["pick_id"], "value": held}),
        )
        .await;
        ui.expect_text("cannot resume").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resume_new_and_latest_reconnect_the_tab() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent = dir.path().join("agent.sh");
        std::fs::write(
            &agent,
            r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"initialize"'*) r='{"protocolVersion":1,"agentCapabilities":{}}' ;;
    *'"session/new"'*) r="{\"sessionId\":\"new-$$-$id\"}" ;;
    *) r='{}' ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done
"#,
        )
        .unwrap();
        let saved = saved_session(dir.path(), "seed");
        let cmd = format!("sh {}", agent.display());
        let mut ui = Ui::new(slash_config(dir.path(), &cmd));
        ui.init_native().await;
        ui.expect_text("connected to ").await;
        ui.notifications.clear();

        ui.submit(&format!("/resume {saved}")).await;
        ui.expect_text("via context seed").await;
        // The seeded session has a new id; the requested one is free again.
        assert!(!session_locked("local", &saved));

        ui.notifications.clear();
        ui.submit("/session new").await;
        ui.expect_text("connected to ").await;

        ui.notifications.clear();
        ui.submit("/resume").await;
        ui.expect_text(&format!("resuming {saved}")).await;
        ui.expect_text("via context seed").await;

        let res = ui
            .request("sessions/resume", json!({"id": saved, "new_tab": true}))
            .await;
        assert_eq!(res["result"]["tab"], "t2");
    }

    #[test]
    fn session_times_and_subagent_arguments() {
        assert_eq!(utc_time(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_time(1_709_208_000), "2024-02-29 12:00 UTC");
        assert_eq!(relative_time(100, 130), "just now");
        assert_eq!(relative_time(0, 7200), "2h ago");

        let args = parse_subagent_slash("claude fix it").unwrap();
        assert_eq!(args.backend.as_deref(), Some("claude"));
        assert_eq!(args.prompt, "fix it");
        let args = parse_subagent_slash("explain the build").unwrap();
        assert_eq!(args.backend, None);
        assert_eq!(args.prompt, "explain the build");
        assert!(parse_subagent_slash("").is_err());
    }

    #[test]
    fn bridge_args_into_config_wires_toolsets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = dir.path().to_string_lossy().into_owned();

        // Default is Toolset::Interactive.
        let cfg = BridgeArgs::parse_args(&["--cwd".into(), cwd.clone()])
            .unwrap()
            .into_config()
            .unwrap();
        assert_eq!(
            cfg.session.unwrap().config.allowed_tools,
            Some(Toolset::Interactive.harness_tools())
        );

        // Explicit --toolset read-only.
        let cfg = BridgeArgs::parse_args(&[
            "--cwd".into(),
            cwd.clone(),
            "--toolset".into(),
            "read-only".into(),
        ])
        .unwrap()
        .into_config()
        .unwrap();
        assert_eq!(
            cfg.session.unwrap().config.allowed_tools,
            Some(vec!["ls".into(), "read".into(), "search".into()])
        );

        // Explicit --tools group spec.
        let cfg = BridgeArgs::parse_args(&[
            "--cwd".into(),
            cwd.clone(),
            "--tools".into(),
            "workspace-read,exec".into(),
        ])
        .unwrap()
        .into_config()
        .unwrap();
        assert_eq!(
            cfg.session.unwrap().config.allowed_tools,
            Some(vec![
                "ls".into(),
                "read".into(),
                "shell".into(),
                "search".into(),
            ])
        );

        // Combining --toolset and --tools fails.
        let err = BridgeArgs::parse_args(&[
            "--cwd".into(),
            cwd,
            "--toolset".into(),
            "read-only".into(),
            "--tools".into(),
            "read".into(),
        ])
        .unwrap()
        .into_config()
        .err()
        .expect("combining --toolset and --tools must fail");
        assert!(
            err.to_string()
                .contains("--toolset and --tools cannot be combined")
        );
    }
}
