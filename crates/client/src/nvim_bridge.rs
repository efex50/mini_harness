//! NDJSON JSON-RPC 2.0 bridge between the embedded Neovim runtime and the harness client.
//!
//! One [`UiActor`] task solely owns [`AppState`]. A stdin reader task, background tasks
//! (ACP session, fleet) and the actor talk over channels; only the writer task writes to
//! stdout. The actor never awaits network I/O.
#![deny(clippy::print_stdout)]

use std::collections::{HashMap, VecDeque};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use clap::Parser;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::acp::AcpSession;
use crate::acp::callbacks::{HarnessEvent, PendingPermission, PermissionDecision};
use crate::config::{BackendPreset, HarnessConfig, PermissionMode, parse_backend_name};
use crate::fleet::ctl::{
    FleetClientTarget, FleetListSnapshot, OutputFormat, fetch_fleet_list,
    resolve_fleet_client_target, run_fleet_exec,
};
use crate::fleet::proto::{random_hex_secure, validate_worker_id};
use crate::session::SessionSwitcher;
use crate::settings::load_settings;
use crate::tls::TlsClientOptions;
use crate::tools::WorkspaceGuard;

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
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            harness_bin: current_exe_string(),
            session: None,
            fleet: None,
            allow_auto_all: true,
            approval_ttl: APPROVAL_TTL,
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

/// Everything the UI shows. Owned exclusively by [`UiActor`].
struct AppState {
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
}

impl AppState {
    fn new(cfg: &BridgeConfig) -> Self {
        let spec = cfg.session.as_ref().map(|s| &s.config);
        Self {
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
}

impl UiActor {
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
        let msg = notification(
            "view/open_diff",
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
        let result = match method {
            "ui/init" => self.ui_init(&params),
            "ui/action" if !self.state.initialized => {
                Err((ERR_INVALID_REQUEST, "call ui/init first".into()))
            }
            "ui/action" => parse_action(params).and_then(|a| self.action(a)),
            other => Err((ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))),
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
        let pos = if method == "ui/init" {
            0
        } else {
            self.outbox.len()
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
        self.connect_session();
        if self.cfg.fleet.is_some() {
            self.refresh_workers();
        }
        self.refresh_settings();

        let mut flush = tokio::time::interval(FLUSH_INTERVAL);
        flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut fleet_tick = tokio::time::interval(FLEET_REFRESH_INTERVAL);
        fleet_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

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
                        self.start_queued_prompt();
                        if session_event {
                            self.sync_session_info().await;
                        }
                    }
                },
                _ = flush.tick() => {
                    self.expire_approvals();
                    self.flush_panels();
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
        if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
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
    let actor = UiActor {
        state: AppState::new(&cfg),
        cfg,
        inbound: inbound_tx.clone(),
        outbox: VecDeque::new(),
        session_token: random_hex_secure(16)?,
        tasks: Vec::new(),
    };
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

/// Takes exclusive ownership of the process stdout: stray writes to fd 1 go to stderr.
#[cfg(unix)]
fn exclusive_stdout() -> anyhow::Result<tokio::fs::File> {
    use std::os::fd::{AsFd, AsRawFd};
    let owned = std::io::stdout().as_fd().try_clone_to_owned()?;
    // SAFETY: both descriptors are the process's standard streams and stay open.
    if unsafe { libc::dup2(std::io::stderr().as_raw_fd(), libc::STDOUT_FILENO) } < 0 {
        return Err(std::io::Error::last_os_error()).context("failed to redirect stdout");
    }
    Ok(tokio::fs::File::from_std(std::fs::File::from(owned)))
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
    let cfg = args.into_config()?;
    let handle = start(tokio::io::stdin(), exclusive_stdout()?, cfg)?;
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
}
