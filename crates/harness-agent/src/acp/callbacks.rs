use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify, RwLock, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::acp::permission_class::{
    ADVISOR_DISABLED_DENIAL, AllowReason, AskScope, CachedToolCall, ClassifyInput, DenyReason,
    PermissionClass, Target, cached_lookup_id, classify, resolve_permission_request,
};
use crate::acp::types::{
    PermissionOption, SessionModels, SessionUpdateEvent, UsageStats, parse_session_update,
    parse_usage_update,
};
use crate::config::PermissionMode;
use crate::fleet::proto::AdvisorPolicy;
use crate::history::HistoryStore;
use crate::rpc::{IncomingNotification, IncomingRequest};
use crate::skills::{SkillIndex, SkillSession};
use crate::tools::browser::{BROWSER_TOOL, BrowserSlot};
use crate::tools::bug_report::{BugSink, run_bug_report, with_bug_sink};
use crate::tools::container::{CONTAINER_RUN_TOOL, run_container_tool, workspace_project_id};
use crate::tools::design::DesignCapture;
use crate::tools::edit::{EditArgs, run_edit_skill, write_atomic, write_atomic_skill};
use crate::tools::inbox::{MessageMode, run_inbox, with_inbox};
use crate::tools::knowledge::{run_knowledge, with_knowledge_sink};
use crate::tools::read::read_raw_slice;
use crate::tools::scope::run_scope_request_for;
use crate::tools::shell::TerminalManager;
use crate::tools::subagent_broker::{self, EscalationBinding, EscalationContext};
use crate::tools::tg_reply::{run_tg_reply, with_tg_reply};
use crate::tools::web::{WEB_FETCH_TOOL, WEB_SEARCH_TOOL, run_web_tool};
use crate::tools::{
    AdvisorRuntime, BUG_REPORT_TOOL, EXTRA_TOOL_NAMES, HARNESS_TOOL_NAMES, INBOX_TOOL,
    KNOWLEDGE_TOOL, KnowledgeSink, RemoteSubagentTarget, SCOPE_REQUEST_TOOL, SKILL_READ_TOOL,
    TELEGRAM_REPLY_TOOL, TgReplySink, ToolResult, WorkspaceGuard, execute_tool_with_allowed,
};
use harness_core::fleet::proto::FleetSteerMode;
use harness_core::inbox::{
    AgentInbox, InboxKind, format_merged_prompt, format_redacted_preview, format_steer_injection,
    render_message_body,
};
use harness_core::sync::lock_or_recover;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionDecision {
    SelectOption(String),
    AllowAlways(String),
    Reject,
}

#[derive(Debug)]
pub struct PendingPermission {
    pub title: String,
    pub kind: Option<String>,
    pub summary: String,
    pub options: Vec<PermissionOption>,
    /// Raw tool input (the ACP `toolCall` object, or the local action's arguments) so
    /// front-ends can render diffs. `Value::Null` when unavailable.
    pub input: Value,
    pub reply: oneshot::Sender<PermissionDecision>,
}

#[derive(Debug)]
pub enum HarnessEvent {
    AgentChunk(String),
    ThoughtChunk(String),
    ToolCall {
        id: String,
        title: String,
        status: String,
    },
    ToolUpdate {
        id: String,
        title: Option<String>,
        status: Option<String>,
        output: Option<String>,
    },
    BlockedBuiltinTool {
        title: String,
    },
    HarnessToolExecuted {
        name: String,
        summary: String,
        is_error: bool,
    },
    PermissionPrompt(PendingPermission),
    Status(String),
    Error(String),
}

/// Error text returned to the agent when plan mode refuses a modifying/executing action.
pub const PLAN_MODE_DENIAL: &str = "Plan mode: modifications and command execution are disabled. Finish the plan and ask the user to switch modes (/mode auto-read|ask|auto-all) to execute it.";

/// How long an ACP-level approval counts as a one-shot pre-approval for the
/// matching local tool action (D7).
const PREAPPROVAL_TTL: Duration = Duration::from_secs(60);

const STRICT_BLOCKED_CLIENT_METHODS: &[&str] = &[
    "fs/read_text_file",
    "fs/write_text_file",
    "terminal/create",
    "terminal/output",
    "terminal/wait_for_exit",
    "terminal/kill",
    "terminal/release",
];

#[derive(Default)]
struct InboxTurn {
    interrupt: Weak<Notify>,
    pending_interrupts: Vec<u64>,
}

pub struct CallbackHandler {
    guard: WorkspaceGuard,
    terminals: Arc<TerminalManager>,
    permission_mode: Arc<RwLock<PermissionMode>>,
    models: Arc<RwLock<SessionModels>>,
    allow_agent_tools: bool,
    allowed_tools: Option<HashSet<String>>,
    always_allowed: Arc<Mutex<HashSet<String>>>,
    /// One-shot ACP approvals keyed by (tool name, canonical args digest). Consumed by
    /// `authorize_local_action` so an approved harness MCP call is not prompted twice.
    preapproved: StdMutex<HashMap<(String, String), Instant>>,
    events: mpsc::UnboundedSender<HarnessEvent>,
    interactive: AtomicBool,
    /// Opt-in tools served to this session (`scope_request`, design tools, `skill_read`).
    extra_tools: HashSet<&'static str>,
    skills: StdMutex<SkillSession>,
    context: Option<EscalationContext>,
    /// This session's isolated browser; empty until the first `browser` call.
    browser: BrowserSlot,
    /// Escalation route of the running subagent task; `None` for top-level sessions.
    escalation: StdMutex<Option<EscalationBinding>>,
    design: StdMutex<Option<Arc<DesignCapture>>>,
    tg_reply: Option<Arc<dyn TgReplySink>>,
    knowledge: Option<Arc<dyn KnowledgeSink>>,
    /// Replaceable: a parked subagent session is rebound to its new run's task.
    bug_sink: StdMutex<Option<Arc<dyn BugSink>>>,
    inbox: StdMutex<Option<Arc<AgentInbox>>>,
    inbox_turn: StdMutex<InboxTurn>,
    inbox_interrupt_enabled: AtomicBool,
    turn_assistant_buf: Arc<Mutex<String>>,
    history_recorder: Option<(HistoryStore, Arc<RwLock<String>>)>,
    subagent_depth: usize,
    remote_target: Option<RemoteSubagentTarget>,
    advisor_runtime: Option<Arc<AdvisorRuntime>>,
    suppress_replay: Arc<AtomicBool>,
    usage: Option<Arc<std::sync::Mutex<UsageStats>>>,
    /// Account name this session is running under, shared with `AcpSession` for live
    /// `harness/account` updates on remote sessions and propagated to child subagent calls.
    account: Arc<std::sync::Mutex<Option<String>>>,
    /// Broker task of the session (0 = top level).
    broker_task: std::sync::atomic::AtomicU64,
    /// Title, input and `_meta` of recent `tool_call` updates by `toolCallId`, for agents whose
    /// `session/request_permission` carries only the id (codex-acp). Bounded.
    tool_call_info: StdMutex<HashMap<String, CachedToolCall>>,
}

/// Upper bound on remembered tool calls; the map is cleared when it is reached.
const MAX_TOOL_CALL_INFO: usize = 256;

impl CallbackHandler {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        guard: WorkspaceGuard,
        permission_mode: Arc<RwLock<PermissionMode>>,
        models: Arc<RwLock<SessionModels>>,
        allow_agent_tools: bool,
        events: mpsc::UnboundedSender<HarnessEvent>,
        interactive: bool,
        turn_assistant_buf: Arc<Mutex<String>>,
        history_recorder: Option<(HistoryStore, Arc<RwLock<String>>)>,
        subagent_depth: usize,
    ) -> Self {
        let terminals = Arc::new(TerminalManager::new(guard.clone()));
        Self {
            guard,
            terminals,
            permission_mode,
            models,
            allow_agent_tools,
            allowed_tools: None,
            always_allowed: Arc::new(Mutex::new(HashSet::new())),
            preapproved: StdMutex::new(HashMap::new()),
            events,
            interactive: AtomicBool::new(interactive),
            extra_tools: HashSet::new(),
            skills: StdMutex::new(SkillSession::default()),
            context: None,
            browser: BrowserSlot::new(),
            escalation: StdMutex::new(None),
            design: StdMutex::new(None),
            tg_reply: None,
            knowledge: None,
            bug_sink: StdMutex::new(None),
            inbox: StdMutex::new(None),
            inbox_turn: StdMutex::default(),
            inbox_interrupt_enabled: AtomicBool::new(false),
            turn_assistant_buf,
            history_recorder,
            subagent_depth,
            remote_target: None,
            advisor_runtime: None,
            suppress_replay: Arc::new(AtomicBool::new(false)),
            usage: None,
            account: Arc::new(std::sync::Mutex::new(None)),
            broker_task: std::sync::atomic::AtomicU64::new(0),
            tool_call_info: StdMutex::new(HashMap::new()),
        }
    }

    /// Records title/input/meta of a `tool_call` update so a later id-only permission request
    /// can be classified.
    fn remember_tool_call(&self, params: &Value) {
        let Some(update) = params.get("update") else {
            return;
        };
        if update.get("sessionUpdate").and_then(Value::as_str) != Some("tool_call") {
            return;
        }
        let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
            return;
        };
        let info = CachedToolCall {
            title: update
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string(),
            raw_input: update.get("rawInput").cloned().unwrap_or(Value::Null),
            meta: update.get("_meta").cloned().unwrap_or(Value::Null),
        };
        let mut map = self
            .tool_call_info
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_TOOL_CALL_INFO {
            map.clear();
        }
        map.insert(id.to_string(), info);
    }

    pub fn with_account(self, account: Option<String>) -> Self {
        *self.account.lock().unwrap_or_else(|e| e.into_inner()) = account;
        self
    }

    /// Shared handle to the active account name (`harness/account` updates it live).
    pub fn account_handle(&self) -> Arc<std::sync::Mutex<Option<String>>> {
        Arc::clone(&self.account)
    }

    pub fn with_usage_stats(mut self, usage: Arc<std::sync::Mutex<UsageStats>>) -> Self {
        self.usage = Some(usage);
        self
    }

    pub fn with_remote_target(mut self, target: Option<RemoteSubagentTarget>) -> Self {
        self.remote_target = target;
        self
    }

    pub fn with_advisor_policy(mut self, policy: Option<AdvisorPolicy>) -> Self {
        self.advisor_runtime = policy
            .filter(|p| p.enabled)
            .map(|p| Arc::new(AdvisorRuntime::new(p)));
        self
    }

    pub fn with_allowed_tools(mut self, tools: Option<Vec<String>>) -> Self {
        self.allowed_tools = tools.map(|list| {
            list.into_iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        });
        self
    }

    pub fn with_extra_tools(mut self, tools: &[&'static str]) -> Self {
        self.extra_tools = tools.iter().copied().collect();
        self
    }

    /// Attaches an explicit Telegram reply sink to this session handler (`None` disables it).
    pub fn with_tg_reply(mut self, sink: Option<Arc<dyn TgReplySink>>) -> Self {
        if sink.is_some() {
            self.extra_tools.insert(TELEGRAM_REPLY_TOOL);
        } else {
            self.extra_tools.remove(TELEGRAM_REPLY_TOOL);
        }
        self.tg_reply = sink;
        self
    }

    pub fn has_tg_reply(&self) -> bool {
        self.tg_reply.is_some()
    }

    /// Attaches an explicit server-scoped knowledge sink (`None` disables `knowledge`).
    pub fn with_knowledge(mut self, sink: Option<Arc<dyn KnowledgeSink>>) -> Self {
        if sink.is_some() {
            self.extra_tools.insert(KNOWLEDGE_TOOL);
        } else {
            self.extra_tools.remove(KNOWLEDGE_TOOL);
        }
        self.knowledge = sink;
        self
    }

    pub fn has_knowledge(&self) -> bool {
        self.knowledge.is_some()
    }

    /// Attaches the task's bug sink (`None` disables `bug_report`).
    pub fn with_bug_report(mut self, sink: Option<Arc<dyn BugSink>>) -> Self {
        if sink.is_some() {
            self.extra_tools.insert(BUG_REPORT_TOOL);
        } else {
            self.extra_tools.remove(BUG_REPORT_TOOL);
        }
        self.set_bug_sink(sink);
        self
    }

    pub fn has_bug_report(&self) -> bool {
        self.bug_sink().is_some()
    }

    /// Rebinds the sink without changing which tools the session was offered.
    pub(crate) fn set_bug_sink(&self, sink: Option<Arc<dyn BugSink>>) {
        *self.bug_sink.lock().unwrap_or_else(|e| e.into_inner()) = sink;
    }

    fn bug_sink(&self) -> Option<Arc<dyn BugSink>> {
        self.bug_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Attaches an explicit session [`AgentInbox`] (`None` disables `inbox` and mid-turn steer
    /// injection).
    pub fn with_inbox(self, inbox: Option<Arc<AgentInbox>>) -> Self {
        self.with_session_inbox(inbox, true)
    }

    pub(super) fn with_session_inbox(
        mut self,
        inbox: Option<Arc<AgentInbox>>,
        offer_tool: bool,
    ) -> Self {
        if inbox.is_some() && offer_tool {
            self.extra_tools.insert(INBOX_TOOL);
        } else {
            self.extra_tools.remove(INBOX_TOOL);
        }
        *lock_or_recover(&self.inbox, "acp-inbox") = inbox;
        self
    }

    pub fn has_inbox(&self) -> bool {
        lock_or_recover(&self.inbox, "acp-inbox").is_some()
    }

    pub fn inbox(&self) -> Option<Arc<AgentInbox>> {
        lock_or_recover(&self.inbox, "acp-inbox").clone()
    }

    pub(crate) fn enable_inbox_interrupt(&self) {
        self.inbox_interrupt_enabled.store(true, Ordering::Release);
    }

    pub(crate) fn disable_inbox_interrupt(&self) {
        self.inbox_interrupt_enabled.store(false, Ordering::Release);
    }

    /// Detaches the session inbox and resets interrupt state before shutdown or pooling.
    pub(crate) fn clear_session_inbox(&self) {
        self.inbox_interrupt_enabled.store(false, Ordering::Release);
        {
            let mut turn = lock_or_recover(&self.inbox_turn, "acp-inbox-turn");
            turn.interrupt = Weak::new();
            turn.pending_interrupts.clear();
        }
        *lock_or_recover(&self.inbox, "acp-inbox") = None;
    }

    pub(super) fn open_inbox_turn(&self) -> Option<Arc<Notify>> {
        if !self.has_inbox() {
            return None;
        }
        if self.broker_task.load(Ordering::SeqCst) == 0
            && !self.inbox_interrupt_enabled.load(Ordering::Acquire)
        {
            return None;
        }
        let interrupt = Arc::new(Notify::new());
        lock_or_recover(&self.inbox_turn, "acp-inbox-turn").interrupt = Arc::downgrade(&interrupt);
        Some(interrupt)
    }

    fn deliver_to_inbox(
        &self,
        inbox: &AgentInbox,
        turn: &mut InboxTurn,
        mode: FleetSteerMode,
        from: &str,
        text: &str,
        promote_unattached_interrupt: bool,
    ) -> anyhow::Result<(u64, usize, FleetSteerMode)> {
        match mode {
            FleetSteerMode::Queue => {
                let msg = inbox.push(from, InboxKind::Queued, text)?;
                Ok((msg.id, inbox.len(), FleetSteerMode::Queue))
            }
            FleetSteerMode::Steer => {
                let msg = inbox.push(from, InboxKind::Steer, text)?;
                Ok((msg.id, inbox.len(), FleetSteerMode::Steer))
            }
            FleetSteerMode::Interrupt => {
                if let Some(interrupt) = turn.interrupt.upgrade() {
                    let msg = inbox.push(from, InboxKind::Steer, text)?;
                    inbox.promote_to_front(msg.id);
                    turn.pending_interrupts.push(msg.id);
                    if turn.pending_interrupts.len() == 1 {
                        interrupt.notify_one();
                    }
                    return Ok((msg.id, inbox.len(), FleetSteerMode::Interrupt));
                }
                if promote_unattached_interrupt {
                    let msg = inbox.push(from, InboxKind::Steer, text)?;
                    inbox.promote_to_front(msg.id);
                    Ok((msg.id, inbox.len(), FleetSteerMode::Steer))
                } else {
                    let msg = inbox.push(from, InboxKind::Queued, text)?;
                    Ok((msg.id, inbox.len(), FleetSteerMode::Queue))
                }
            }
        }
    }

    pub(crate) fn deliver_inbox_message(
        &self,
        task_id: u64,
        mode: MessageMode,
        from: &str,
        text: &str,
    ) -> anyhow::Result<(u64, usize, MessageMode)> {
        let inbox = self
            .inbox()
            .ok_or_else(|| anyhow::anyhow!("session inbox is disabled"))?;
        let mut turn = lock_or_recover(&self.inbox_turn, "acp-inbox-turn");
        if self.broker_task.load(Ordering::SeqCst) != task_id {
            anyhow::bail!("subagent task `{task_id}` no longer owns this session");
        }
        let fleet_mode = match mode {
            MessageMode::Normal(InboxKind::Queued) => FleetSteerMode::Queue,
            MessageMode::Normal(InboxKind::Steer) => FleetSteerMode::Steer,
            MessageMode::Interrupt => FleetSteerMode::Interrupt,
        };
        let (id, len, eff) =
            self.deliver_to_inbox(&inbox, &mut turn, fleet_mode, from, text, false)?;
        let eff_mode = match eff {
            FleetSteerMode::Queue => MessageMode::Normal(InboxKind::Queued),
            FleetSteerMode::Steer => MessageMode::Normal(InboxKind::Steer),
            FleetSteerMode::Interrupt => MessageMode::Interrupt,
        };
        Ok((id, len, eff_mode))
    }

    /// Delivers a steer/queue/interrupt message to a top-level session whose inbox interrupt
    /// delivery has been explicitly enabled via `AcpSession::enable_inbox_interrupt`.
    pub fn deliver_session_inbox_message(
        &self,
        mode: FleetSteerMode,
        from: &str,
        text: &str,
    ) -> anyhow::Result<(u64, usize, FleetSteerMode)> {
        if !self.inbox_interrupt_enabled.load(Ordering::Acquire) {
            anyhow::bail!("session inbox delivery is disabled");
        }
        let inbox = self
            .inbox()
            .ok_or_else(|| anyhow::anyhow!("session inbox is disabled"))?;
        let mut turn = lock_or_recover(&self.inbox_turn, "acp-inbox-turn");
        if !self.inbox_interrupt_enabled.load(Ordering::Acquire) {
            anyhow::bail!("session inbox delivery is disabled");
        }
        self.deliver_to_inbox(&inbox, &mut turn, mode, from, text, true)
    }

    pub(super) fn take_inbox_follow_up(&self, allow_queued: bool) -> Option<String> {
        let inbox = self.inbox()?;
        let (items, interrupts) = {
            let mut turn = lock_or_recover(&self.inbox_turn, "acp-inbox-turn");
            if !allow_queued && turn.pending_interrupts.is_empty() {
                return None;
            }
            (
                inbox.read_all(),
                std::mem::take(&mut turn.pending_interrupts),
            )
        };
        if items.is_empty() {
            return None;
        }
        if interrupts.is_empty() {
            return Some(format_merged_prompt(&items));
        }
        let (urgent, queued): (Vec<_>, Vec<_>) = items
            .into_iter()
            .partition(|msg| interrupts.contains(&msg.id));
        let mut parts: Vec<_> = urgent
            .iter()
            .map(|msg| {
                format!(
                    "[interrupt from={}]\n{}",
                    msg.from,
                    render_message_body(msg)
                )
            })
            .collect();
        if !queued.is_empty() {
            parts.push(format_merged_prompt(&queued));
        }
        Some(parts.join("\n\n"))
    }

    /// Skills `skill_read` serves; only reachable when the tool is among the extra tools.
    pub fn set_skill_index(&self, index: Arc<SkillIndex>) {
        self.skills
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_index(index);
    }

    /// Provenance: ids of the skills this session has loaded.
    pub fn skills_read(&self) -> Vec<String> {
        self.skills
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .skills_read()
            .to_vec()
    }

    pub fn with_escalation_context(mut self, context: Option<EscalationContext>) -> Self {
        self.context = context;
        self
    }

    pub fn guard(&self) -> &WorkspaceGuard {
        &self.guard
    }

    /// Stops this session's browser container, if one is running.
    pub async fn close_browser(&self) {
        self.browser.close().await;
    }

    /// Routes this session's escalations as a subagent task. Permission prompts are emitted
    /// only if a root decider can answer them.
    pub fn set_escalation(&self, binding: EscalationBinding) {
        self.interactive
            .store(binding.context.is_some(), Ordering::SeqCst);
        *self.escalation.lock().unwrap_or_else(|e| e.into_inner()) = Some(binding);
    }

    pub fn set_design_capture(&self, capture: Option<Arc<DesignCapture>>) {
        *self.design.lock().unwrap_or_else(|e| e.into_inner()) = capture;
    }

    fn escalation_binding(&self) -> EscalationBinding {
        self.escalation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| {
                EscalationBinding::top_level(self.guard.clone(), self.context.clone())
            })
    }

    /// Decider inherited by the subagents this session starts.
    fn child_context(&self) -> Option<EscalationContext> {
        match &*self.escalation.lock().unwrap_or_else(|e| e.into_inner()) {
            Some(binding) => binding.context.clone(),
            None => self.context.clone(),
        }
    }

    /// True when this session is itself a subagent child attached to an escalation binding.
    fn is_child_session(&self) -> bool {
        self.escalation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// True when the parent enabled `subagent(action="advise")` for this session.
    fn advisor_enabled(&self) -> bool {
        self.advisor_runtime
            .as_ref()
            .is_some_and(|rt| rt.policy.enabled)
    }

    fn is_tool_allowed(&self, name: &str) -> bool {
        if name == TELEGRAM_REPLY_TOOL {
            return self.tg_reply.is_some() && self.extra_tools.contains(name);
        }
        if name == KNOWLEDGE_TOOL {
            return self.knowledge.is_some() && self.extra_tools.contains(name);
        }
        if name == BUG_REPORT_TOOL {
            return self.has_bug_report() && self.extra_tools.contains(name);
        }
        if name == INBOX_TOOL {
            return self.has_inbox() && self.extra_tools.contains(name);
        }
        if EXTRA_TOOL_NAMES.contains(&name) {
            return self.extra_tools.contains(name);
        }
        match &self.allowed_tools {
            None => true,
            Some(set) => set.contains(name),
        }
    }

    fn allowed_tools_vec(&self) -> Option<Vec<String>> {
        self.allowed_tools.as_ref().map(|set| {
            HARNESS_TOOL_NAMES
                .iter()
                .copied()
                .filter(|t| set.contains(*t))
                .map(str::to_string)
                .collect()
        })
    }

    pub fn advisor_runtime(&self) -> Option<Arc<AdvisorRuntime>> {
        self.advisor_runtime.clone()
    }

    pub fn set_broker_task(&self, id: u64) {
        let mut turn = lock_or_recover(&self.inbox_turn, "acp-inbox-turn");
        turn.interrupt = Weak::new();
        self.broker_task.store(id, Ordering::SeqCst);
    }

    pub fn set_suppress_replay(&self, suppress: bool) {
        self.suppress_replay.store(suppress, Ordering::SeqCst);
    }

    fn emit(&self, event: HarnessEvent) {
        let _ = self.events.send(event);
    }

    fn remember_preapproval(&self, tool: &str, input: &Value) {
        let now = Instant::now();
        let mut map = self
            .preapproved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.retain(|_, expiry| *expiry > now);
        map.insert(
            (tool.to_string(), canonical_args_digest(input)),
            now + PREAPPROVAL_TTL,
        );
    }

    fn consume_preapproval(&self, tool: &str, input: &Value) -> bool {
        let key = (tool.to_string(), canonical_args_digest(input));
        let mut map = self
            .preapproved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match map.remove(&key) {
            Some(expiry) if expiry > Instant::now() => true,
            _ => false,
        }
    }

    fn handle_account_notification(&self, params: &Value) {
        if self.remote_target.is_none() {
            return;
        }
        let Some(raw_account) = params.get("account") else {
            return;
        };
        let next = match raw_account {
            Value::String(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                    return;
                }
                Some(trimmed.to_string())
            }
            Value::Null => None,
            _ => return,
        };
        let prev = {
            let mut guard = self.account.lock().unwrap_or_else(|e| e.into_inner());
            let prev = guard.clone();
            *guard = next.clone();
            prev
        };
        if let Some(old) = prev.as_deref()
            && prev.as_deref() != next.as_deref()
        {
            match next.as_deref() {
                Some(new) => {
                    let backend_suffix = params
                        .get("backend")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                        .map(|b| format!(" ({b})"))
                        .unwrap_or_default();
                    self.emit(HarnessEvent::Status(format!(
                        "Remote account switched from `{old}` to `{new}`{backend_suffix}"
                    )));
                }
                None => {
                    self.emit(HarnessEvent::Status(format!(
                        "Remote account `{old}` cleared"
                    )));
                }
            }
        }
    }

    pub(crate) async fn handle_notification(&self, notif: IncomingNotification) {
        if notif.method == "harness/account" {
            self.handle_account_notification(&notif.params);
            return;
        }
        if notif.method != "session/update" {
            return;
        }
        self.remember_tool_call(&notif.params);
        if let Some(u) = parse_usage_update(&notif.params) {
            if let Some(ref stats) = self.usage {
                stats
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .record_usage_update(u.used, u.size, u.cost_usd);
            }
            return;
        }
        match parse_session_update(&notif.params) {
            SessionUpdateEvent::AgentMessageChunk(text) => {
                if !self.suppress_replay.load(Ordering::SeqCst) && !text.is_empty() {
                    self.turn_assistant_buf.lock().await.push_str(&text);
                    self.emit(HarnessEvent::AgentChunk(text));
                }
            }
            SessionUpdateEvent::AgentThoughtChunk(text) => {
                if !self.suppress_replay.load(Ordering::SeqCst) && !text.is_empty() {
                    self.emit(HarnessEvent::ThoughtChunk(text));
                }
            }
            SessionUpdateEvent::ToolCall {
                id,
                title,
                kind: _,
                status,
            } => {
                self.emit(HarnessEvent::ToolCall { id, title, status });
            }
            SessionUpdateEvent::ToolCallUpdate {
                id,
                title,
                status,
                output,
            } => {
                self.emit(HarnessEvent::ToolUpdate {
                    id,
                    title,
                    status,
                    output,
                });
            }
            SessionUpdateEvent::Plan(plan) => {
                if !plan.is_empty() {
                    self.emit(HarnessEvent::Status(format!("Plan:\n{plan}")));
                }
            }
            SessionUpdateEvent::ConfigOptionsUpdated(updated) => {
                if updated.has_config_options
                    || updated.config_id.is_some()
                    || updated.current_model.is_some()
                    || !updated.available.is_empty()
                    || updated.reasoning_config_id.is_some()
                    || updated.current_reasoning.is_some()
                    || !updated.available_reasoning.is_empty()
                {
                    let (changed_model, changed_reasoning) = {
                        let mut guard = self.models.write().await;
                        let prev_model = guard.current_model.clone();
                        let prev_reasoning = guard.current_reasoning.clone();
                        guard.apply_update(updated, None);
                        let cm = guard
                            .current_model
                            .clone()
                            .filter(|m| prev_model.as_deref() != Some(m.as_str()));
                        let cr = if guard.current_reasoning != prev_reasoning {
                            Some(guard.current_reasoning.clone())
                        } else {
                            None
                        };
                        (cm, cr)
                    };
                    if let Some(model) = changed_model {
                        self.emit(HarnessEvent::Status(format!("Model changed to {model}")));
                    }
                    if let Some(reasoning_opt) = changed_reasoning {
                        match reasoning_opt {
                            Some(reasoning) => {
                                self.emit(HarnessEvent::Status(format!(
                                    "Reasoning changed to {reasoning}"
                                )));
                            }
                            None => {
                                self.emit(HarnessEvent::Status("Reasoning cleared".to_string()));
                            }
                        }
                    }
                }
            }
            SessionUpdateEvent::Unknown(_) => {}
        }
    }

    fn strict_block_client_method(&self, method: &str) -> Option<(i64, String)> {
        if !self.allow_agent_tools && STRICT_BLOCKED_CLIENT_METHODS.contains(&method) {
            self.emit(HarnessEvent::BlockedBuiltinTool {
                title: method.to_string(),
            });
            return Some((
                -32000,
                format!(
                    "{method} is disabled: built-in agent tools are blocked in strict mode (allow_agent_tools=false); use the mini-harness MCP tools (read/edit/shell/...) instead"
                ),
            ));
        }
        None
    }

    async fn dispatch_client_request(
        &self,
        method: &str,
        params: &Value,
    ) -> Result<Value, (i64, String)> {
        if let Some(err) = self.strict_block_client_method(method) {
            return Err(err);
        }
        match method {
            "session/request_permission" => self.handle_request_permission(params).await,
            "fs/read_text_file" => self.handle_fs_read(params).await,
            "fs/write_text_file" => self.handle_fs_write(params).await,
            "terminal/create" => self.handle_terminal_create(params).await,
            "terminal/output" => self.handle_terminal_output(params).await,
            "terminal/wait_for_exit" => self.handle_terminal_wait(params).await,
            "terminal/kill" => self.handle_terminal_kill(params).await,
            "terminal/release" => self.handle_terminal_release(params).await,
            "harness/tool_call" => self.handle_harness_tool_call(params).await,
            other => Err((-32601, format!("method not found: {other}"))),
        }
    }

    pub(crate) async fn handle_request(&self, req: IncomingRequest) {
        let result = self.dispatch_client_request(&req.method, &req.params).await;

        match result {
            Ok(val) => {
                if let Err(err) = req.responder.ok(val).await {
                    self.emit(HarnessEvent::Error(format!("rpc respond error: {err}")));
                }
            }
            Err((code, msg)) => {
                if let Err(err) = req.responder.err(code, msg).await {
                    self.emit(HarnessEvent::Error(format!(
                        "rpc error response failed: {err}"
                    )));
                }
            }
        }
    }

    async fn handle_request_permission(&self, params: &Value) -> Result<Value, (i64, String)> {
        let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
        // Some agents (codex-acp) send only `toolCallId` here; the title and input were in the
        // preceding `tool_call` session update. Fill them in from that record.
        let cached = cached_lookup_id(tool_call).and_then(|id| {
            self.tool_call_info
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(id)
                .cloned()
        });
        let resolved = resolve_permission_request(tool_call, cached.as_ref());
        let options: Vec<PermissionOption> = params
            .get("options")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        let mode = *self.permission_mode.read().await;
        let tool_key = resolved.harness.unwrap_or(resolved.title).to_string();
        let skill_edit_rel = extract_skill_edit_target(
            resolved.title,
            resolved.kind,
            resolved.harness,
            resolved.args,
            tool_call,
            self.guard.root(),
        );
        let is_skill_edit = skill_edit_rel.is_some();
        let always_granted = self.always_allowed.lock().await.contains(&tool_key);
        let target = match resolved.harness {
            Some(name) => Target::Harness {
                name,
                registered: true,
                enabled: self.is_tool_allowed(name),
            },
            None => Target::Builtin {
                kind: resolved.kind,
            },
        };

        let class = classify(&ClassifyInput {
            target,
            args: resolved.args,
            mode,
            allow_agent_tools: self.allow_agent_tools,
            skill_edit: is_skill_edit,
            always_granted,
            child_session: self.is_child_session(),
            advisor_enabled: self.advisor_enabled(),
        });

        let (scope, preapproval_eligible) = match class {
            PermissionClass::Allow(_) | PermissionClass::PlanReadOnly { .. } => {
                return Ok(allow_permission_response(&options));
            }
            PermissionClass::Deny(
                DenyReason::BuiltinDisabled | DenyReason::UnknownTool | DenyReason::ToolNotEnabled,
            ) => {
                self.emit(HarnessEvent::BlockedBuiltinTool {
                    title: resolved.title.to_string(),
                });
                return Ok(reject_permission_response(&options));
            }
            PermissionClass::Deny(
                DenyReason::PlanMode
                | DenyReason::AdvisorDisabled
                | DenyReason::InvalidPermission(_),
            ) => {
                return Ok(reject_permission_response(&options));
            }
            PermissionClass::Ask {
                scope,
                preapproval_eligible,
            } => (scope, preapproval_eligible),
        };

        if !self.interactive.load(Ordering::SeqCst) {
            return Ok(reject_permission_response(&options));
        }

        let (tx, rx) = oneshot::channel();
        let prompt_title = match &skill_edit_rel {
            Some(rel) => format!("Edit skill file: {rel}"),
            None => resolved.title.to_string(),
        };
        let prompt_kind = if scope == AskScope::SkillEdit && resolved.kind.is_none() {
            Some("edit".to_string())
        } else {
            resolved.kind.map(ToString::to_string)
        };
        let summary = summarize_json(resolved.args);
        let prompt = PendingPermission {
            title: prompt_title,
            kind: prompt_kind,
            summary,
            options: options.clone(),
            input: tool_call.clone(),
            reply: tx,
        };
        if self
            .events
            .send(HarnessEvent::PermissionPrompt(prompt))
            .is_err()
        {
            return Ok(reject_permission_response(&options));
        }

        match rx.await {
            Ok(PermissionDecision::AllowAlways(opt_id)) => {
                if scope != AskScope::SkillEdit {
                    self.always_allowed.lock().await.insert(tool_key);
                }
                if preapproval_eligible && let Some(name) = resolved.harness {
                    self.remember_preapproval(name, resolved.args);
                }
                Ok(selected_response(&opt_id))
            }
            Ok(PermissionDecision::SelectOption(opt_id)) => {
                if preapproval_eligible
                    && !opt_id.starts_with("reject")
                    && let Some(name) = resolved.harness
                {
                    self.remember_preapproval(name, resolved.args);
                }
                Ok(selected_response(&opt_id))
            }
            Ok(PermissionDecision::Reject) | Err(_) => Ok(reject_permission_response(&options)),
        }
    }

    async fn authorize_local_action(
        &self,
        tool_key: &str,
        title: &str,
        kind: Option<&str>,
        summary: String,
        input: &Value,
        is_read_only: bool,
    ) -> Result<(), (i64, String)> {
        self.authorize_local_action_gated(
            tool_key,
            title,
            kind,
            summary,
            input,
            is_read_only,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn authorize_local_action_gated(
        &self,
        tool_key: &str,
        title: &str,
        kind: Option<&str>,
        summary: String,
        input: &Value,
        is_read_only: bool,
        force_ask: bool,
    ) -> Result<(), (i64, String)> {
        let mode = *self.permission_mode.read().await;
        let always_granted = self.always_allowed.lock().await.contains(tool_key);
        let class = classify(&ClassifyInput {
            target: Target::Builtin {
                kind: if is_read_only {
                    Some("read")
                } else {
                    Some("edit")
                },
            },
            args: input,
            mode,
            allow_agent_tools: true,
            skill_edit: force_ask,
            always_granted,
            child_session: self.is_child_session(),
            advisor_enabled: self.advisor_enabled(),
        });
        match class {
            PermissionClass::Allow(_) | PermissionClass::PlanReadOnly { .. } => Ok(()),
            PermissionClass::Deny(reason) => Err((-32000, denial_message(&reason))),
            PermissionClass::Ask {
                scope,
                preapproval_eligible,
            } => {
                self.prompt_local_action(
                    tool_key,
                    title,
                    kind,
                    summary,
                    input,
                    scope == AskScope::SkillEdit,
                    preapproval_eligible,
                )
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn prompt_local_action(
        &self,
        tool_key: &str,
        title: &str,
        kind: Option<&str>,
        summary: String,
        input: &Value,
        force_ask: bool,
        preapproval_eligible: bool,
    ) -> Result<(), (i64, String)> {
        // D7: an ACP `session/request_permission` approval for the same harness tool and
        // arguments is a one-shot pre-approval; consume it instead of prompting again.
        if preapproval_eligible && self.consume_preapproval(tool_key, input) {
            return Ok(());
        }

        if !self.interactive.load(Ordering::SeqCst) {
            return Err((
                -32000,
                format!("permission denied for {tool_key} in non-interactive mode"),
            ));
        }

        let options = if force_ask {
            skill_permission_options()
        } else {
            synthetic_permission_options()
        };
        let (tx, rx) = oneshot::channel();
        let prompt = PendingPermission {
            title: title.to_string(),
            kind: kind.map(ToString::to_string),
            summary,
            options,
            input: input.clone(),
            reply: tx,
        };
        if self
            .events
            .send(HarnessEvent::PermissionPrompt(prompt))
            .is_err()
        {
            return Err((-32000, "permission prompt channel closed".to_string()));
        }

        match rx.await {
            Ok(PermissionDecision::AllowAlways(_)) => {
                if !force_ask {
                    self.always_allowed
                        .lock()
                        .await
                        .insert(tool_key.to_string());
                }
                Ok(())
            }
            Ok(PermissionDecision::SelectOption(opt_id)) if opt_id == "allow_always" => {
                if !force_ask {
                    self.always_allowed
                        .lock()
                        .await
                        .insert(tool_key.to_string());
                }
                Ok(())
            }
            Ok(PermissionDecision::SelectOption(opt_id)) if !opt_id.starts_with("reject") => Ok(()),
            _ => Err((-32000, format!("permission rejected for {tool_key}"))),
        }
    }

    async fn handle_fs_read(&self, params: &Value) -> Result<Value, (i64, String)> {
        let path = params
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "missing 'path' parameter".to_string()))?;
        let line = params
            .get("line")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize);

        let content =
            read_raw_slice(&self.guard, path, line, limit).map_err(|e| (-32000, e.to_string()))?;
        Ok(json!({ "content": content }))
    }

    async fn handle_fs_write(&self, params: &Value) -> Result<Value, (i64, String)> {
        let path = params
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "missing 'path' parameter".to_string()))?;
        let content = params
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "missing 'content' parameter".to_string()))?;

        let is_skill = is_skill_file_path(Path::new(path), self.guard.root());
        let title = if is_skill {
            format!(
                "Edit skill file: {}",
                skill_file_display_rel(Path::new(path), self.guard.root())
            )
        } else {
            format!("fs/write_text_file: {path}")
        };

        self.authorize_local_action_gated(
            "edit",
            &title,
            Some("edit"),
            format!("Write {} bytes to {path}", content.len()),
            params,
            false,
            is_skill,
        )
        .await?;

        if is_skill {
            let written = write_atomic_skill(&self.guard, path, content)
                .map_err(|e| (-32000, e.to_string()))?;
            self.refresh_skill_index_for_path(&written);
        } else {
            write_atomic(&self.guard, path, content).map_err(|e| (-32000, e.to_string()))?;
        }
        Ok(json!({}))
    }

    async fn handle_terminal_create(&self, params: &Value) -> Result<Value, (i64, String)> {
        let command = params
            .get("command")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "missing 'command' parameter".to_string()))?;
        let args: Vec<String> = params
            .get("args")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let cwd = params.get("cwd").and_then(Value::as_str);
        let env: Vec<(String, String)> = params
            .get("env")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let name = item.get("name").and_then(Value::as_str)?;
                        let value = item.get("value").and_then(Value::as_str)?;
                        Some((name.to_string(), value.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let output_byte_limit = params
            .get("outputByteLimit")
            .and_then(Value::as_u64)
            .map(|n| n as usize);

        let full_cmd = if args.is_empty() {
            command.to_string()
        } else {
            format!("{command} {}", args.join(" "))
        };
        self.authorize_local_action(
            "shell",
            &format!("terminal/create: {full_cmd}"),
            Some("execute"),
            full_cmd,
            params,
            false,
        )
        .await?;

        let id = self
            .terminals
            .create(
                command.to_string(),
                args,
                cwd.map(ToString::to_string),
                env,
                output_byte_limit,
            )
            .await
            .map_err(|e| (-32000, e.to_string()))?;
        Ok(json!({ "terminalId": id }))
    }

    async fn handle_terminal_output(&self, params: &Value) -> Result<Value, (i64, String)> {
        let id = params
            .get("terminalId")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "missing 'terminalId' parameter".to_string()))?;
        let out = self
            .terminals
            .output(id)
            .await
            .map_err(|e| (-32000, e.to_string()))?;
        serde_json::to_value(out).map_err(|e| (-32000, e.to_string()))
    }

    async fn handle_terminal_wait(&self, params: &Value) -> Result<Value, (i64, String)> {
        let id = params
            .get("terminalId")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "missing 'terminalId' parameter".to_string()))?;
        let status = self
            .terminals
            .wait_for_exit(id)
            .await
            .map_err(|e| (-32000, e.to_string()))?;
        serde_json::to_value(status).map_err(|e| (-32000, e.to_string()))
    }

    async fn handle_terminal_kill(&self, params: &Value) -> Result<Value, (i64, String)> {
        let id = params
            .get("terminalId")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "missing 'terminalId' parameter".to_string()))?;
        self.terminals
            .kill(id)
            .await
            .map_err(|e| (-32000, e.to_string()))?;
        Ok(json!({}))
    }

    async fn handle_terminal_release(&self, params: &Value) -> Result<Value, (i64, String)> {
        let id = params
            .get("terminalId")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "missing 'terminalId' parameter".to_string()))?;
        self.terminals
            .release(id)
            .await
            .map_err(|e| (-32000, e.to_string()))?;
        Ok(json!({}))
    }

    pub async fn handle_harness_tool_call(&self, params: &Value) -> Result<Value, (i64, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "missing 'name' parameter".to_string()))?
            .to_string();
        let registered =
            HARNESS_TOOL_NAMES.contains(&name.as_str()) || self.extra_tools.contains(name.as_str());
        let enabled = self.is_tool_allowed(&name);
        let mut arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let mode = *self.permission_mode.read().await;
        let skill_rel = if name == "edit" {
            arguments
                .get("path")
                .and_then(Value::as_str)
                .filter(|p| is_skill_file_path(Path::new(p), self.guard.root()))
                .map(|p| skill_file_display_rel(Path::new(p), self.guard.root()))
        } else {
            None
        };
        let is_skill_edit = skill_rel.is_some();
        let always_granted = self.always_allowed.lock().await.contains(&name);

        let class = classify(&ClassifyInput {
            target: Target::Harness {
                name: &name,
                registered,
                enabled,
            },
            args: &arguments,
            mode,
            allow_agent_tools: self.allow_agent_tools,
            skill_edit: is_skill_edit,
            always_granted,
            child_session: self.is_child_session(),
            advisor_enabled: self.advisor_enabled(),
        });

        let summary = summarize_json(&arguments);
        match class {
            PermissionClass::Deny(DenyReason::UnknownTool) => {
                return Err((-32602, format!("unknown harness tool: {name}")));
            }
            PermissionClass::Deny(DenyReason::ToolNotEnabled) => {
                return Err((
                    -32602,
                    format!("tool `{name}` is not enabled in the active toolset"),
                ));
            }
            PermissionClass::Deny(reason) => {
                let denial = denial_message(&reason);
                self.emit(HarnessEvent::HarnessToolExecuted {
                    name,
                    summary: denial.clone(),
                    is_error: true,
                });
                return Ok(json!({
                    "output": denial,
                    "isError": true
                }));
            }
            PermissionClass::Allow(AllowReason::ExtraTool) => {
                let mut payload = self
                    .handle_extra_tool(name.clone(), arguments, mode == PermissionMode::Plan)
                    .await;
                self.attach_pending_steers(&name, &mut payload);
                return Ok(payload);
            }
            PermissionClass::PlanReadOnly { force_child_plan } => {
                if force_child_plan && let Some(obj) = arguments.as_object_mut() {
                    // A child session can never hold more permission than plan.
                    obj.insert("permission".to_string(), json!("plan"));
                }
            }
            PermissionClass::Allow(
                AllowReason::AlwaysGranted | AllowReason::AutoAll | AllowReason::AutoRead,
            ) => {}
            PermissionClass::Ask {
                scope,
                preapproval_eligible,
            } => {
                let perm_title = match &skill_rel {
                    Some(rel) => format!("Edit skill file: {rel}"),
                    None => format!("mini-harness/{name}"),
                };
                let kind = match scope {
                    AskScope::Read => Some("read"),
                    AskScope::Mutating | AskScope::SkillEdit => Some("edit"),
                };
                if let Err((_, denial)) = self
                    .prompt_local_action(
                        &name,
                        &perm_title,
                        kind,
                        summary.clone(),
                        &arguments,
                        scope == AskScope::SkillEdit,
                        preapproval_eligible,
                    )
                    .await
                {
                    self.emit(HarnessEvent::HarnessToolExecuted {
                        name,
                        summary: denial.clone(),
                        is_error: true,
                    });
                    return Ok(json!({
                        "output": denial,
                        "isError": true
                    }));
                }
            }
        }

        let res = if is_skill_edit {
            let edited_path = arguments
                .get("path")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let res = execute_approved_skill_edit(&self.guard, arguments.clone());
            if !res.is_error
                && let Some(raw_path) = edited_path
                && let Ok(resolved) = self.guard.resolve_existing(&raw_path)
            {
                self.refresh_skill_index_for_path(&resolved);
            }
            res
        } else {
            let task = Some(self.broker_task.load(Ordering::SeqCst)).filter(|t| *t != 0);
            let parent_allowed_tools = self.allowed_tools_vec();
            let current_account = self
                .account
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let mut remote_target = self.remote_target.clone();
            if let Some(ref mut target) = remote_target
                && current_account.is_some()
            {
                target.parent_account = current_account.clone();
            }
            crate::accounts::with_parent_account(
                current_account,
                subagent_broker::with_escalation_context(
                    self.child_context(),
                    subagent_broker::CURRENT_TASK.scope(
                        task,
                        with_tg_reply(
                            None,
                            with_knowledge_sink(
                                None,
                                with_bug_sink(
                                    self.bug_sink(),
                                    with_inbox(
                                        None,
                                        Box::pin(execute_tool_with_allowed(
                                            &self.guard,
                                            &name,
                                            arguments.clone(),
                                            self.subagent_depth,
                                            remote_target,
                                            self.advisor_runtime.clone(),
                                            parent_allowed_tools,
                                        )),
                                    ),
                                ),
                            ),
                        ),
                    ),
                ),
            )
            .await
        };
        let exec_summary = if summary.is_empty() {
            truncate_chars(&res.output, 120)
        } else {
            summary
        };
        if let Some((store, sid_lock)) = &self.history_recorder {
            let sid = sid_lock.read().await.clone();
            if !sid.is_empty() {
                let _ = store.append_tool(&sid, &name, &exec_summary, res.is_error);
                if name == "subagent" && !res.is_error {
                    record_parent_subagent_metadata(store, &sid, &arguments, &res.output);
                }
            }
        }
        let exit_code = if name == "shell" && !res.is_error {
            crate::fleet::proto::parse_shell_exit_code(&res.output)
        } else {
            None
        };
        self.emit(HarnessEvent::HarnessToolExecuted {
            name: name.clone(),
            summary: exec_summary,
            is_error: res.is_error,
        });

        let mut payload = json!({
            "output": res.output,
            "isError": res.is_error
        });
        if let Some(code) = exit_code
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("exitCode".to_string(), json!(code));
        }
        self.attach_pending_steers(&name, &mut payload);
        Ok(payload)
    }
}

impl CallbackHandler {
    /// Updates the session's `SkillIndex` entry when an approved edit modifies a repo skill.
    fn refresh_skill_index_for_path(&self, path: &Path) {
        if let Err(err) = self
            .skills
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .refresh_repo_entry(path)
        {
            tracing::warn!(
                target: "mh::skills",
                "failed to refresh skill index for {}: {err:#}",
                path.display()
            );
        }
    }

    /// `skill_read`. The emitted summary carries only the id, so skill text never reaches
    /// progress streams or event logs.
    fn handle_skill_read(&self, name: String, arguments: &Value) -> Value {
        let result = self
            .skills
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .call(arguments);
        let (output, summary, is_error) = match result {
            Ok(read) => match serde_json::to_string(&read) {
                Ok(out) => (out, read.id, false),
                Err(e) => (e.to_string(), read.id, true),
            },
            Err(err) => (err, "skill_read failed".to_string(), true),
        };
        self.emit(HarnessEvent::HarnessToolExecuted {
            name,
            summary,
            is_error,
        });
        json!({ "output": output, "isError": is_error })
    }

    /// `web_search`, `web_fetch` and `browser`. The emitted summary never carries page content,
    /// typed text or images.
    async fn handle_web_tool(&self, name: String, arguments: Value, plan_mode: bool) -> Value {
        let mut images = Vec::new();
        let subject = ["query", "url", "action"]
            .iter()
            .find_map(|k| arguments.get(*k).and_then(Value::as_str))
            .map(|s| truncate_chars(&harness_core::fleet::redact::redact_secrets(s), 120))
            .unwrap_or_default();
        let res = if name == BROWSER_TOOL {
            if plan_mode {
                ToolResult::err(PLAN_MODE_DENIAL)
            } else {
                // The grant is the approval: no second prompt.
                match Box::pin(self.browser.run(self.guard.scope(), &arguments)).await {
                    Ok(out) => {
                        images = out.images;
                        ToolResult::ok(out.text)
                    }
                    Err(err) => ToolResult::err(format!("{err:#}")),
                }
            }
        } else {
            // Read-only, so only `ask` mode prompts.
            let authorized = self
                .authorize_local_action(
                    &name,
                    &format!("mini-harness/{name}"),
                    Some("read"),
                    summarize_json(&arguments),
                    &arguments,
                    true,
                )
                .await;
            match authorized {
                Err((_, denial)) => ToolResult::err(denial),
                Ok(()) => match run_web_tool(&name, self.guard.scope(), &arguments).await {
                    Ok(out) => ToolResult::ok(out),
                    Err(err) => ToolResult::err(format!("{err:#}")),
                },
            }
        };
        self.emit(HarnessEvent::HarnessToolExecuted {
            name,
            summary: subject,
            is_error: res.is_error,
        });
        let mut payload = json!({ "output": res.output, "isError": res.is_error });
        if !images.is_empty()
            && let Some(obj) = payload.as_object_mut()
        {
            let blocks: Vec<Value> = images
                .iter()
                .map(|(mime, bytes)| {
                    json!({
                        "mimeType": mime,
                        "data": harness_core::fleet::proto::b64_encode(bytes),
                    })
                })
                .collect();
            obj.insert("images".to_string(), Value::Array(blocks));
        }
        payload
    }

    /// `telegram_reply`. The emitted summary never carries message content.
    async fn handle_tg_reply(&self, name: String, arguments: &Value) -> Value {
        let res = match &self.tg_reply {
            Some(sink) => run_tg_reply(sink.as_ref(), arguments).await,
            None => ToolResult::err("telegram_reply is not enabled for this session"),
        };
        let summary = if res.is_error {
            truncate_chars(&res.output, 120)
        } else {
            "sent".to_string()
        };
        self.emit(HarnessEvent::HarnessToolExecuted {
            name,
            summary,
            is_error: res.is_error,
        });
        json!({ "output": res.output, "isError": res.is_error })
    }

    /// `knowledge` tool routed through the Middle Manager's server-scoped sink.
    async fn handle_knowledge(&self, name: String, arguments: &Value) -> Value {
        let res = match &self.knowledge {
            Some(sink) => run_knowledge(sink.as_ref(), arguments).await,
            None => ToolResult::err("knowledge is not enabled for this session"),
        };
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("?");
        let summary = if res.is_error {
            truncate_chars(&res.output, 120)
        } else {
            format!("knowledge:{action}")
        };
        self.emit(HarnessEvent::HarnessToolExecuted {
            name,
            summary,
            is_error: res.is_error,
        });
        json!({ "output": res.output, "isError": res.is_error })
    }

    async fn handle_bug_report(&self, name: String, arguments: &Value) -> Value {
        let res = match self.bug_sink() {
            Some(sink) => run_bug_report(sink.as_ref(), arguments).await,
            None => ToolResult::err("bug_report is not enabled for this session"),
        };
        // The report text stays out of events and history.
        self.emit(HarnessEvent::HarnessToolExecuted {
            name,
            summary: truncate_chars(&res.output, 120),
            is_error: res.is_error,
        });
        json!({ "output": res.output, "isError": res.is_error })
    }

    /// Appends pending `steer` inbox messages as a `<queued_messages>` block to any non-`inbox`
    /// tool call result so mid-turn steers are delivered immediately across all ACP backends.
    fn attach_pending_steers(&self, tool_name: &str, payload: &mut Value) {
        if tool_name == INBOX_TOOL || !self.extra_tools.contains(INBOX_TOOL) {
            return;
        }
        let Some(inbox) = self.inbox() else {
            return;
        };
        let steers = {
            let turn = lock_or_recover(&self.inbox_turn, "acp-inbox-turn");
            if !turn.pending_interrupts.is_empty() {
                return;
            }
            inbox.drain_steers()
        };
        if steers.is_empty() {
            return;
        }
        for msg in &steers {
            tracing::info!(
                target: "mh::inbox",
                id = msg.id,
                from = %msg.from,
                tool = %tool_name,
                preview = %format_redacted_preview(msg, 80),
                "injected steer message into tool result"
            );
        }
        let injection = format_steer_injection(&steers);
        if let Some(obj) = payload.as_object_mut() {
            let existing = obj
                .get("output")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let combined = if existing.is_empty() {
                injection
            } else {
                format!("{existing}\n\n{injection}")
            };
            obj.insert("output".to_string(), json!(combined));
        }
    }

    /// `inbox` tool allowing the agent to peek or read pending queued/steer messages.
    fn handle_inbox(&self, name: String, arguments: &Value) -> Value {
        let res = {
            let inbox = self.inbox();
            let turn = lock_or_recover(&self.inbox_turn, "acp-inbox-turn");
            match inbox.as_deref() {
                Some(_) if !turn.pending_interrupts.is_empty() => {
                    ToolResult::ok("Pending messages will be delivered in the next turn.")
                }
                Some(inbox) => run_inbox(inbox, arguments),
                None => ToolResult::err("inbox is not enabled for this session"),
            }
        };
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("read");
        self.emit(HarnessEvent::HarnessToolExecuted {
            name,
            summary: format!("inbox:{action}"),
            is_error: res.is_error,
        });
        json!({ "output": res.output, "isError": res.is_error })
    }

    /// The opt-in tools: `scope_request`, `container_run`, the web tools, the design tools,
    /// `skill_read`, `telegram_reply`, `knowledge`, `bug_report`, and `inbox`.
    async fn handle_extra_tool(&self, name: String, arguments: Value, plan_mode: bool) -> Value {
        if name == INBOX_TOOL {
            return self.handle_inbox(name, &arguments);
        }
        if name == TELEGRAM_REPLY_TOOL {
            return self.handle_tg_reply(name, &arguments).await;
        }
        if name == KNOWLEDGE_TOOL {
            return self.handle_knowledge(name, &arguments).await;
        }
        if name == BUG_REPORT_TOOL {
            return self.handle_bug_report(name, &arguments).await;
        }
        if name == SKILL_READ_TOOL {
            return self.handle_skill_read(name, &arguments);
        }
        if matches!(
            name.as_str(),
            WEB_SEARCH_TOOL | WEB_FETCH_TOOL | BROWSER_TOOL
        ) {
            return self.handle_web_tool(name, arguments, plan_mode).await;
        }
        let res = if name == SCOPE_REQUEST_TOOL || name == CONTAINER_RUN_TOOL {
            if plan_mode {
                ToolResult::err(PLAN_MODE_DENIAL)
            } else {
                let broker = subagent_broker::broker();
                let binding = self.escalation_binding();
                let result = if name == SCOPE_REQUEST_TOOL {
                    run_scope_request_for(&broker, &binding, self.browser.holder(), arguments).await
                } else {
                    let project_id = workspace_project_id(self.guard.root());
                    Box::pin(run_container_tool(
                        &self.guard,
                        &arguments,
                        &project_id,
                        (&broker, &binding),
                    ))
                    .await
                };
                match result {
                    Ok(out) => ToolResult::ok(out),
                    Err(err) => ToolResult::err(format!("{err:#}")),
                }
            }
        } else {
            let capture = self
                .design
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            match capture {
                Some(capture) => match capture.submit(&name, &arguments) {
                    Ok(out) => ToolResult::ok(out),
                    Err(err) => ToolResult::err(err),
                },
                None => ToolResult::err(format!("no design call is waiting for {name}")),
            }
        };
        self.emit(HarnessEvent::HarnessToolExecuted {
            name,
            summary: truncate_chars(&res.output, 120),
            is_error: res.is_error,
        });
        json!({ "output": res.output, "isError": res.is_error })
    }
}

pub fn spawn_dispatcher(
    handler: Arc<CallbackHandler>,
    mut req_rx: mpsc::UnboundedReceiver<IncomingRequest>,
    mut notif_rx: mpsc::UnboundedReceiver<IncomingNotification>,
) -> Vec<JoinHandle<()>> {
    let notif_handler = Arc::clone(&handler);
    let notif_task = tokio::spawn(async move {
        while let Some(notif) = notif_rx.recv().await {
            notif_handler.handle_notification(notif).await;
        }
    });

    let req_task = tokio::spawn(async move {
        while let Some(req) = req_rx.recv().await {
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                h.handle_request(req).await;
            });
        }
    });

    vec![notif_task, req_task]
}

/// Starts a local loopback TCP bridge for `mini_harness mcp-proxy --connect <addr>`,
/// routing every local MCP tool call through `CallbackHandler` so permissions,
/// `HarnessToolExecuted` events, subagent tool traces, and history persistence all work uniformly.
pub type LocalBridgeFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = anyhow::Result<(String, JoinHandle<()>)>> + Send>,
>;

pub fn spawn_local_mcp_bridge(handler: Arc<CallbackHandler>) -> LocalBridgeFuture {
    Box::pin(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?.to_string();

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(());
        let task = tokio::spawn(async move {
            let _shutdown_tx = shutdown_tx;
            while let Ok((stream, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                let mut shutdown = shutdown_rx.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
                    let writer_task = tokio::spawn(async move {
                        while let Some(mut line) = out_rx.recv().await {
                            if !line.ends_with('\n') {
                                line.push('\n');
                            }
                            if let Err(err) = writer.write_all(line.as_bytes()).await {
                                tracing::warn!("local MCP bridge write failed: {err}");
                                break;
                            }
                            if let Err(err) = writer.flush().await {
                                tracing::warn!("local MCP bridge flush failed: {err}");
                                break;
                            }
                        }
                    });

                    let mut lines = BufReader::new(reader).lines();
                    loop {
                        let line = tokio::select! {
                            res = lines.next_line() => match res {
                                Ok(Some(line)) => line,
                                Ok(None) => break,
                                Err(err) => {
                                    tracing::warn!("local MCP bridge read failed: {err}");
                                    break;
                                }
                            },
                            _ = shutdown.changed() => break,
                        };
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                            // The id is unknowable here, so JSON-RPC answers with a null one.
                            let resp = json!({
                                "jsonrpc": "2.0",
                                "id": null,
                                "error": { "code": -32700, "message": "parse error" },
                            });
                            let _ = out_tx.send(resp.to_string());
                            continue;
                        };
                        let Some(id) = val.get("id").cloned() else {
                            continue;
                        };
                        let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                        let params = val.get("params").cloned().unwrap_or(Value::Null);
                        let h_req = Arc::clone(&h);
                        let tx = out_tx.clone();
                        let method_owned = method.to_string();
                        tokio::spawn(async move {
                            let resp = if method_owned == "harness/tool_call" {
                                match h_req.handle_harness_tool_call(&params).await {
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
                                        "message": format!("unsupported local bridge method: {method_owned}")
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
    })
}

fn synthetic_permission_options() -> Vec<PermissionOption> {
    vec![
        PermissionOption {
            option_id: "allow_once".to_string(),
            name: "Allow once".to_string(),
            kind: "allow_once".to_string(),
        },
        PermissionOption {
            option_id: "allow_always".to_string(),
            name: "Allow always".to_string(),
            kind: "allow_always".to_string(),
        },
        PermissionOption {
            option_id: "reject_once".to_string(),
            name: "Reject".to_string(),
            kind: "reject_once".to_string(),
        },
    ]
}

fn skill_permission_options() -> Vec<PermissionOption> {
    vec![
        PermissionOption {
            option_id: "allow_once".to_string(),
            name: "Allow once".to_string(),
            kind: "allow_once".to_string(),
        },
        PermissionOption {
            option_id: "reject_once".to_string(),
            name: "Reject".to_string(),
            kind: "reject_once".to_string(),
        },
    ]
}

/// Returns `true` when `path` targets a skill directory or `SKILL.md` under `.mini_harness/`.
pub fn is_skill_file_path(path: &Path, workspace_root: &Path) -> bool {
    if path.as_os_str().is_empty() {
        return false;
    }
    let norm_root = lexical_normalize_path(workspace_root);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        norm_root.join(path)
    };
    let norm_path = lexical_normalize_path(&candidate);
    let rel = norm_path.strip_prefix(&norm_root).unwrap_or(&norm_path);
    has_skill_path_components(rel)
}

fn skill_file_display_rel(path: &Path, workspace_root: &Path) -> String {
    let norm_root = lexical_normalize_path(workspace_root);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        norm_root.join(path)
    };
    let norm_path = lexical_normalize_path(&candidate);
    let rel = norm_path.strip_prefix(&norm_root).unwrap_or(&norm_path);
    let display = rel.display().to_string();
    if display.is_empty() {
        path.display().to_string()
    } else {
        display
    }
}

fn lexical_normalize_path(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => stack.push(comp),
            },
            Component::RootDir | Component::Prefix(_) => {
                stack.clear();
                stack.push(comp);
            }
            Component::Normal(_) => stack.push(comp),
        }
    }
    stack.iter().collect()
}

fn has_skill_path_components(path: &Path) -> bool {
    let names: Vec<&OsStr> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    if names
        .windows(2)
        .any(|w| w[0] == ".mini_harness" && w[1] == "skills")
        || names
            .windows(3)
            .any(|w| w[0] == ".mini_harness" && w[1] == "manager" && w[2] == "skills")
    {
        return true;
    }
    names.iter().any(|n| *n == OsStr::new(".mini_harness"))
        && path.file_name() == Some(OsStr::new("SKILL.md"))
}

fn title_looks_file_mutating(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| {
            matches!(
                tok,
                "edit"
                    | "write"
                    | "patch"
                    | "multiedit"
                    | "notebookedit"
                    | "replace"
                    | "create"
                    | "delete"
                    | "rm"
            )
        })
}

fn collect_candidate_paths(raw_input: &Value, tool_call: &Value) -> Vec<String> {
    let mut out = Vec::new();
    const PATH_KEYS: &[&str] = &[
        "path",
        "file_path",
        "filePath",
        "target_file",
        "TargetFile",
        "file",
        "notebook_path",
        "destination",
        "to",
    ];
    if let Some(obj) = raw_input.as_object() {
        for key in PATH_KEYS {
            if let Some(val) = obj.get(*key).and_then(Value::as_str)
                && !val.trim().is_empty()
            {
                out.push(val.to_string());
            }
        }
        for arr_key in ["paths", "files", "edits"] {
            if let Some(items) = obj.get(arr_key).and_then(Value::as_array) {
                for item in items {
                    if let Some(s) = item.as_str() {
                        out.push(s.to_string());
                    } else if let Some(item_obj) = item.as_object() {
                        for key in PATH_KEYS {
                            if let Some(val) = item_obj.get(*key).and_then(Value::as_str)
                                && !val.trim().is_empty()
                            {
                                out.push(val.to_string());
                            }
                        }
                    }
                }
            }
        }
        for patch_key in ["patch", "diff"] {
            if let Some(patch_text) = obj.get(patch_key).and_then(Value::as_str) {
                for line in patch_text.lines() {
                    let candidate = line
                        .strip_prefix("+++ ")
                        .or_else(|| line.strip_prefix("--- "))
                        .map(|p| {
                            p.strip_prefix("b/")
                                .or_else(|| p.strip_prefix("a/"))
                                .unwrap_or(p)
                        })
                        .or_else(|| line.strip_prefix("*** Update File: "))
                        .or_else(|| line.strip_prefix("*** Add File: "))
                        .or_else(|| line.strip_prefix("*** Delete File: "));
                    if let Some(p) = candidate
                        && !p.trim().is_empty()
                        && p != "/dev/null"
                    {
                        out.push(p.trim().to_string());
                    }
                }
            }
        }
    }
    if let Some(locs) = tool_call.get("locations").and_then(Value::as_array) {
        for loc in locs {
            if let Some(s) = loc.as_str() {
                out.push(s.to_string());
            } else if let Some(p) = loc.get("path").and_then(Value::as_str)
                && !p.trim().is_empty()
            {
                out.push(p.to_string());
            }
        }
    }
    out
}

fn extract_skill_edit_target(
    title: &str,
    kind: Option<&str>,
    matched_harness: Option<&str>,
    raw_input: &Value,
    tool_call: &Value,
    workspace_root: &Path,
) -> Option<String> {
    let is_mutating = match matched_harness {
        Some("edit") => true,
        Some(_) => false,
        None => {
            !matches!(kind, Some("read" | "search"))
                && (matches!(kind, Some("edit" | "write" | "patch" | "delete"))
                    || title_looks_file_mutating(title))
        }
    };
    if !is_mutating {
        return None;
    }
    collect_candidate_paths(raw_input, tool_call)
        .into_iter()
        .find(|p| is_skill_file_path(Path::new(p), workspace_root))
        .map(|p| skill_file_display_rel(Path::new(&p), workspace_root))
}

fn execute_approved_skill_edit(guard: &WorkspaceGuard, arguments: Value) -> ToolResult {
    let parsed: EditArgs = match serde_json::from_value(arguments) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(format!("invalid arguments for edit: {e}")),
    };
    match run_edit_skill(guard, parsed) {
        Ok(output) => ToolResult::ok(output),
        Err(err) => ToolResult::err(format!("{err:#}")),
    }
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
        .find(|o| o.kind == "reject_once")
        // Never prefer `reject_always`: an automatic deny must not persist.
        .or_else(|| options.iter().find(|o| o.kind == "reject_always"))
        .or_else(|| options.iter().find(|o| o.kind.starts_with("reject")))
    {
        selected_response(&opt.option_id)
    } else {
        json!({ "outcome": { "outcome": "cancelled" } })
    }
}

fn denial_message(reason: &DenyReason) -> String {
    match reason {
        DenyReason::PlanMode => PLAN_MODE_DENIAL.to_string(),
        DenyReason::AdvisorDisabled => ADVISOR_DISABLED_DENIAL.to_string(),
        DenyReason::InvalidPermission(raw) => format!(
            "unknown permission mode `{raw}` (expected 'auto-read', 'plan', 'ask', or 'auto-all')"
        ),
        DenyReason::BuiltinDisabled => "built-in agent tools are disabled".to_string(),
        DenyReason::UnknownTool => "unknown harness tool".to_string(),
        DenyReason::ToolNotEnabled => "tool is not enabled in the active toolset".to_string(),
    }
}

fn extract_header_kv(header: &str, key: &str) -> Option<String> {
    let trimmed = header.trim();
    let inner = trimmed
        .strip_prefix('[')
        .unwrap_or(trimmed)
        .strip_suffix(']')
        .unwrap_or(trimmed);
    let needle = format!("{key}=");
    let mut start = 0usize;
    while let Some(rel_idx) = inner[start..].find(&needle) {
        let abs_idx = start + rel_idx;
        let at_boundary = abs_idx == 0
            || inner[..abs_idx]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
        if at_boundary {
            let rest = &inner[abs_idx + needle.len()..];
            let val = if let Some(quoted) = rest.strip_prefix('"') {
                quoted.split('"').next().unwrap_or("")
            } else {
                rest.split_whitespace().next().unwrap_or("")
            };
            let val = val.trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
        start = abs_idx + needle.len();
    }
    None
}

fn non_empty_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn record_parent_subagent_metadata(
    store: &HistoryStore,
    parent_sid: &str,
    arguments: &Value,
    output: &str,
) {
    let first_line = output.lines().next().unwrap_or("").trim();
    if !(first_line.starts_with("[subagent ") || first_line.starts_with("[fleet ")) {
        return;
    }
    let Some(sub_sid) = extract_header_kv(first_line, "session") else {
        return;
    };
    let sub_backend = extract_header_kv(first_line, "backend")
        .or_else(|| non_empty_arg(arguments, "backend"))
        .unwrap_or_else(|| "agy".to_string());
    let sub_model = extract_header_kv(first_line, "model")
        .filter(|m| m != "default")
        .or_else(|| non_empty_arg(arguments, "model"));
    let worker =
        extract_header_kv(first_line, "worker").or_else(|| non_empty_arg(arguments, "worker"));
    let prompt_raw = arguments
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let task_summary = truncate_chars(prompt_raw, 160);
    let role = extract_header_kv(first_line, "role");
    let _ = store.append_subagent_with_role(
        parent_sid,
        &sub_sid,
        &sub_backend,
        sub_model.as_deref(),
        worker.as_deref(),
        &task_summary,
        "completed",
        role.as_deref(),
    );
}

fn summarize_json(val: &Value) -> String {
    if val.is_null() {
        return String::new();
    }
    let raw = val.to_string();
    truncate_chars(&raw, 180)
}

/// Serializes JSON with object keys sorted so equivalent argument objects produce the
/// same pre-approval key regardless of key order.
fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (idx, key) in keys.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json(&map[key]));
            }
            out.push('}');
            out
        }
        Value::Array(items) => {
            let mut out = String::from("[");
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        other => other.to_string(),
    }
}

/// Stable FNV-1a digest of the canonical JSON representation. Only used as an in-process
/// map key; it is not a security boundary.
fn canonical_args_digest(value: &Value) -> String {
    let canonical = canonical_json(value);
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in canonical.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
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

/// Converts a `HarnessEvent` into a JSON notification payload for fleet streaming.
pub fn event_to_json(ev: &HarnessEvent) -> Option<Value> {
    match ev {
        HarnessEvent::AgentChunk(text) => Some(json!({
            "type": "agent",
            "text": text,
        })),
        HarnessEvent::ThoughtChunk(text) => Some(json!({
            "type": "thought",
            "text": text,
        })),
        HarnessEvent::ToolCall { id, title, status } => Some(json!({
            "type": "tool_call",
            "id": id,
            "title": title,
            "status": status,
        })),
        HarnessEvent::ToolUpdate {
            id,
            title,
            status,
            output,
        } => {
            let capped_output = output.as_deref().map(|s| truncate_utf8_bytes(s, 4096));
            Some(json!({
                "type": "tool_update",
                "id": id,
                "title": title,
                "status": status,
                "output": capped_output,
            }))
        }
        HarnessEvent::BlockedBuiltinTool { title } => Some(json!({
            "type": "blocked",
            "title": title,
        })),
        HarnessEvent::HarnessToolExecuted {
            name,
            summary,
            is_error,
        } => Some(json!({
            "type": "tool",
            "name": name,
            "summary": summary,
            "is_error": is_error,
        })),
        HarnessEvent::Status(text) => Some(json!({
            "type": "status",
            "text": text,
        })),
        HarnessEvent::Error(text) => Some(json!({
            "type": "error",
            "text": text,
        })),
        HarnessEvent::PermissionPrompt(_) => None,
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn event_to_json_all_variants_and_truncation() {
        assert_eq!(
            event_to_json(&HarnessEvent::AgentChunk("hi".into())).unwrap(),
            json!({ "type": "agent", "text": "hi" })
        );
        assert_eq!(
            event_to_json(&HarnessEvent::ThoughtChunk("hmm".into())).unwrap(),
            json!({ "type": "thought", "text": "hmm" })
        );
        assert_eq!(
            event_to_json(&HarnessEvent::ToolCall {
                id: "1".into(),
                title: "read".into(),
                status: "running".into(),
            })
            .unwrap(),
            json!({ "type": "tool_call", "id": "1", "title": "read", "status": "running" })
        );

        // Multi-byte UTF-8 truncation at 4096 bytes boundary
        // 'ğ' is 2 bytes in UTF-8; 2048 * 2 = 4096, plus an odd-byte prefix 'a' makes 4097 bytes
        let mut long_out = String::from("a");
        for _ in 0..2100 {
            long_out.push('ğ');
        }
        let upd = event_to_json(&HarnessEvent::ToolUpdate {
            id: "1".into(),
            title: Some("read".into()),
            status: Some("done".into()),
            output: Some(long_out),
        })
        .unwrap();
        assert_eq!(upd["type"], "tool_update");
        let out_str = upd["output"].as_str().unwrap();
        assert!(out_str.len() <= 4096);
        assert_eq!(out_str.len(), 4095); // 'a' (1) + 2047 * 'ğ' (4094)

        assert_eq!(
            event_to_json(&HarnessEvent::BlockedBuiltinTool {
                title: "Bash".into()
            })
            .unwrap(),
            json!({ "type": "blocked", "title": "Bash" })
        );
        assert_eq!(
            event_to_json(&HarnessEvent::HarnessToolExecuted {
                name: "shell".into(),
                summary: "ok".into(),
                is_error: false,
            })
            .unwrap(),
            json!({ "type": "tool", "name": "shell", "summary": "ok", "is_error": false })
        );
        assert_eq!(
            event_to_json(&HarnessEvent::Status("connected".into())).unwrap(),
            json!({ "type": "status", "text": "connected" })
        );
        assert_eq!(
            event_to_json(&HarnessEvent::Error("boom".into())).unwrap(),
            json!({ "type": "error", "text": "boom" })
        );

        let (tx, _rx) = oneshot::channel::<PermissionDecision>();
        assert!(
            event_to_json(&HarnessEvent::PermissionPrompt(PendingPermission {
                title: "shell".into(),
                kind: None,
                summary: "ls".into(),
                options: vec![],
                input: Value::Null,
                reply: tx,
            }))
            .is_none()
        );
    }

    use super::*;

    #[tokio::test]
    async fn suppress_replay_drops_replayed_chunks_and_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let permission_mode = Arc::new(RwLock::new(PermissionMode::AutoRead));
        let models = Arc::new(RwLock::new(SessionModels::default()));
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let turn_assistant_buf = Arc::new(Mutex::new(String::new()));

        let handler = CallbackHandler::new(
            guard,
            permission_mode,
            models,
            false,
            events_tx,
            false,
            Arc::clone(&turn_assistant_buf),
            None,
            0,
        );

        handler.set_suppress_replay(true);
        handler
            .handle_notification(IncomingNotification {
                method: "session/update".to_string(),
                params: json!({
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "12" }
                    }
                }),
            })
            .await;
        handler
            .handle_notification(IncomingNotification {
                method: "session/update".to_string(),
                params: json!({
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": "old thought" }
                    }
                }),
            })
            .await;

        assert!(turn_assistant_buf.lock().await.is_empty());
        assert!(events_rx.try_recv().is_err());

        handler.set_suppress_replay(false);
        handler
            .handle_notification(IncomingNotification {
                method: "session/update".to_string(),
                params: json!({
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "42" }
                    }
                }),
            })
            .await;
        handler
            .handle_notification(IncomingNotification {
                method: "session/update".to_string(),
                params: json!({
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": "fresh thought" }
                    }
                }),
            })
            .await;

        assert_eq!(turn_assistant_buf.lock().await.as_str(), "42");
        assert!(matches!(
            events_rx.try_recv().unwrap(),
            HarnessEvent::AgentChunk(ref t) if t == "42"
        ));
        assert!(matches!(
            events_rx.try_recv().unwrap(),
            HarnessEvent::ThoughtChunk(ref t) if t == "fresh thought"
        ));
        assert!(events_rx.try_recv().is_err());
    }

    fn plan_handler(
        dir: &std::path::Path,
    ) -> (CallbackHandler, mpsc::UnboundedReceiver<HarnessEvent>) {
        let guard = WorkspaceGuard::new(dir.to_path_buf(), false).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let handler = CallbackHandler::new(
            guard,
            Arc::new(RwLock::new(PermissionMode::Plan)),
            Arc::new(RwLock::new(SessionModels::default())),
            true,
            tx,
            true, // interactive: a prompt would be emitted if plan mode asked
            Arc::new(Mutex::new(String::new())),
            None,
            0,
        );
        (handler, rx)
    }

    fn no_prompt(rx: &mut mpsc::UnboundedReceiver<HarnessEvent>) {
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, HarnessEvent::PermissionPrompt(_)),
                "plan mode must never prompt"
            );
        }
    }

    #[tokio::test]
    async fn plan_mode_allows_reads_and_rejects_writes_without_prompt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let (h, mut rx) = plan_handler(dir.path());

        let ok = h
            .handle_harness_tool_call(&json!({ "name": "read", "arguments": { "path": "a.txt" } }))
            .await
            .unwrap();
        assert_eq!(ok["isError"], false);
        let ls = h
            .handle_harness_tool_call(&json!({ "name": "ls", "arguments": {} }))
            .await
            .unwrap();
        assert_eq!(ls["isError"], false);

        for (name, args) in [
            ("edit", json!({ "path": "b.txt", "content": "x" })),
            ("shell", json!({ "command": "echo hi" })),
            ("shell", json!({ "command": "ls" })),
            ("fleet", json!({ "action": "exec", "worker": "w" })),
            ("fleet", json!({ "action": "prompt" })),
            ("fleet", json!({ "action": "tool", "tool_name": "ls" })),
        ] {
            let res = h
                .handle_harness_tool_call(&json!({ "name": name, "arguments": args }))
                .await
                .unwrap();
            assert_eq!(res["isError"], true, "{name} should be rejected");
            assert_eq!(res["output"], PLAN_MODE_DENIAL);
        }
        assert!(!dir.path().join("b.txt").exists());

        // fs/write_text_file and terminal/create handlers.
        let err = h
            .handle_fs_write(&json!({ "path": "c.txt", "content": "x" }))
            .await
            .unwrap_err();
        assert!(err.1.contains("Plan mode"));
        assert!(!dir.path().join("c.txt").exists());
        let err = h
            .handle_terminal_create(&json!({ "command": "touch", "args": ["d.txt"] }))
            .await
            .unwrap_err();
        assert!(err.1.contains("Plan mode"));
        assert!(!dir.path().join("d.txt").exists());

        no_prompt(&mut rx);
    }

    #[tokio::test]
    async fn plan_mode_request_permission_decisions() {
        let dir = tempfile::tempdir().unwrap();
        let (h, mut rx) = plan_handler(dir.path());
        let options = json!([
            { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
            { "optionId": "deny", "name": "Deny", "kind": "reject_once" }
        ]);
        let ask = |title: &str, kind: &str| json!({ "toolCall": { "title": title, "kind": kind, "rawInput": {} }, "options": options });
        // Pre-grant "allow always" for edit: plan mode must still reject it.
        h.always_allowed.lock().await.insert("edit".to_string());

        let read = h
            .handle_request_permission(&ask("mini-harness/read", "read"))
            .await
            .unwrap();
        assert_eq!(read["outcome"]["optionId"], "allow");
        let edit = h
            .handle_request_permission(&ask("mini-harness/edit", "edit"))
            .await
            .unwrap();
        assert_eq!(edit["outcome"]["optionId"], "deny");
        let shell = h
            .handle_request_permission(&ask("mini-harness/shell", "execute"))
            .await
            .unwrap();
        assert_eq!(shell["outcome"]["optionId"], "deny");
        no_prompt(&mut rx);
    }

    #[tokio::test]
    async fn codex_id_only_permission_uses_recorded_tool_call() {
        // codex-acp: the tool_call update carries title/rawInput/_meta; the permission request
        // that follows carries only the id and an `is_mcp_tool_approval` marker.
        let dir = tempfile::tempdir().unwrap();
        let (h, mut rx) = plan_handler(dir.path());
        let options = json!([
            { "optionId": "allow_once", "name": "Allow", "kind": "allow_once" },
            { "optionId": "cancel", "name": "Cancel", "kind": "reject_once" }
        ]);
        let record = |id: &str, tool: &str| {
            h.remember_tool_call(&json!({ "update": {
                "sessionUpdate": "tool_call", "toolCallId": id, "kind": "execute",
                "title": format!("mini-harness: {tool}"),
                "rawInput": { "server": "mini-harness", "tool": tool,
                              "arguments": { "path": "a.txt" } },
                "_meta": { "is_mcp_tool_call": true }
            }}));
        };
        let ask = |id: &str| {
            json!({
                "toolCall": { "toolCallId": id, "kind": "execute", "status": "pending" },
                "_meta": { "is_mcp_tool_approval": true },
                "options": options
            })
        };
        record("exec-1", "read");
        record("exec-2", "edit");
        let read = h.handle_request_permission(&ask("exec-1")).await.unwrap();
        assert_eq!(read["outcome"]["optionId"], "allow_once");
        let edit = h.handle_request_permission(&ask("exec-2")).await.unwrap();
        assert_eq!(edit["outcome"]["optionId"], "cancel");
        // Unknown id: treated as a built-in and rejected.
        let unknown = h.handle_request_permission(&ask("exec-9")).await.unwrap();
        assert_eq!(unknown["outcome"]["optionId"], "cancel");
        no_prompt(&mut rx);
    }

    #[tokio::test]
    async fn plan_mode_forces_subagent_child_to_plan() {
        let dir = tempfile::tempdir().unwrap();
        let (h, _rx) = plan_handler(dir.path());
        let res = h
            .handle_harness_tool_call(&json!({
                "name": "subagent",
                "arguments": {
                    "backend": "claude",
                    "permission": "auto-all",
                    "dry_run": true,
                    "prompt": "x"
                }
            }))
            .await
            .unwrap();
        assert_eq!(res["isError"], false, "{res}");
        let out = res["output"].as_str().unwrap();
        assert!(out.contains("permission=plan"), "{out}");
        assert!(!out.contains("permission=auto-all"));
    }

    // Non-interactive auto-read: read-only calls are allowed, everything else is rejected.
    fn auto_read_handler(
        dir: &std::path::Path,
    ) -> (CallbackHandler, mpsc::UnboundedReceiver<HarnessEvent>) {
        let guard = WorkspaceGuard::new(dir.to_path_buf(), false).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let handler = CallbackHandler::new(
            guard,
            Arc::new(RwLock::new(PermissionMode::AutoRead)),
            Arc::new(RwLock::new(SessionModels::default())),
            false,
            tx,
            false,
            Arc::new(Mutex::new(String::new())),
            None,
            0,
        );
        (handler, rx)
    }

    #[tokio::test]
    async fn plan_allowed_harness_calls_at_callback_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let (h, mut rx) = plan_handler(dir.path());
        for (name, args, allowed) in [
            ("ls", json!({}), true),
            ("subagent", json!({}), true),
            ("fleet", json!({}), true),
            ("fleet", json!({ "action": "list" }), true),
            ("fleet", json!({ "action": "exec" }), false),
            ("edit", json!({}), false),
            ("shell", json!({}), false),
        ] {
            // An unrecognised title is a built-in: "other" would reject an expected allow,
            // "read" would allow an expected reject.
            let (kind, option) = if allowed {
                ("other", "allow_once")
            } else {
                ("read", "reject_once")
            };
            let request = permission_request(&format!("mini-harness/{name}"), kind, args.clone());
            let resp = h.handle_request_permission(&request).await.unwrap();
            assert_eq!(resp["outcome"]["optionId"], option, "{name} {args}");

            // Only rejected calls go through the local surface: it executes allowed ones.
            if !allowed {
                let res = h
                    .handle_harness_tool_call(&json!({ "name": name, "arguments": args }))
                    .await
                    .unwrap();
                assert_eq!(res["isError"], true, "{name}: {res}");
                assert_eq!(res["output"], PLAN_MODE_DENIAL, "{name}");
            }
        }
        no_prompt(&mut rx);
    }

    #[tokio::test]
    async fn fleet_read_only_classification_at_callback_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let (h, mut rx) = auto_read_handler(dir.path());
        for (args, read_only) in [
            (json!({}), true),
            (json!({ "action": null }), true),
            (json!({ "action": "list" }), true),
            (json!({ "action": "  " }), true),
            (json!({ "action": "tool", "tool_name": "ls" }), true),
            (json!({ "action": "tool", "tool_name": "read" }), true),
            (json!({ "action": "tool", "tool_name": "search" }), true),
            (json!({ "action": "TOOL", "tool_name": " search " }), true),
            (json!({ "action": "tool", "tool_name": "edit" }), false),
            (json!({ "action": "tool", "tool_name": "shell" }), false),
            (json!({ "action": "tool" }), false),
            (json!({ "action": "exec" }), false),
            (json!({ "action": "prompt" }), false),
            (json!({ "action": 3 }), false),
        ] {
            let option = if read_only {
                "allow_once"
            } else {
                "reject_once"
            };
            let request = permission_request("mini-harness/fleet", "other", args.clone());
            let resp = h.handle_request_permission(&request).await.unwrap();
            assert_eq!(resp["outcome"]["optionId"], option, "{args}");

            // Only rejected calls go through the local surface: it executes allowed ones.
            if !read_only {
                let res = h
                    .handle_harness_tool_call(&json!({ "name": "fleet", "arguments": args }))
                    .await
                    .unwrap();
                assert_eq!(res["isError"], true, "{args}: {res}");
                assert_eq!(
                    res["output"], "permission denied for fleet in non-interactive mode",
                    "{args}"
                );
            }
        }
        assert_no_permission_prompt(&mut rx);
    }

    #[tokio::test]
    async fn request_fields_win_over_stale_cached_tool_call() {
        let dir = tempfile::tempdir().unwrap();
        let (h, mut rx) = auto_read_handler(dir.path());
        for (id, title, raw_input) in [
            ("was-shell", "mini-harness/shell", json!({ "command": "x" })),
            ("was-ls", "mini-harness/ls", json!({})),
        ] {
            h.handle_notification(IncomingNotification {
                method: "session/update".to_string(),
                params: json!({ "update": {
                    "sessionUpdate": "tool_call", "toolCallId": id,
                    "title": title, "rawInput": raw_input
                }}),
            })
            .await;
        }

        for (tool_call, option) in [
            // Controls: id-only requests do use the populated cache.
            (json!({ "toolCallId": "was-shell" }), "reject_once"),
            (json!({ "toolCallId": "was-ls" }), "allow_once"),
            // Conflicting request fields: the stale entry is ignored in both directions.
            (
                json!({ "toolCallId": "was-shell", "title": "mini-harness/ls", "rawInput": {} }),
                "allow_once",
            ),
            (
                json!({ "toolCallId": "was-ls", "title": "mini-harness/shell",
                        "rawInput": { "command": "x" } }),
                "reject_once",
            ),
            // Either field alone already disables the lookup.
            (
                json!({ "toolCallId": "was-shell", "title": "mini-harness/ls" }),
                "allow_once",
            ),
            (
                json!({ "toolCallId": "was-ls", "rawInput": {} }),
                "reject_once",
            ),
        ] {
            // Only the options of this request are kept.
            let mut request = permission_request("", "", Value::Null);
            request["toolCall"] = tool_call.clone();
            let resp = h.handle_request_permission(&request).await.unwrap();
            assert_eq!(resp["outcome"]["optionId"], option, "{tool_call}");
        }
        assert_no_permission_prompt(&mut rx);
    }

    fn test_handler_with_tools(
        dir: &std::path::Path,
        allow_agent_tools: bool,
    ) -> (CallbackHandler, mpsc::UnboundedReceiver<HarnessEvent>) {
        let guard = WorkspaceGuard::new(dir.to_path_buf(), false).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let handler = CallbackHandler::new(
            guard,
            Arc::new(RwLock::new(PermissionMode::AutoAll)),
            Arc::new(RwLock::new(SessionModels::default())),
            allow_agent_tools,
            tx,
            false,
            Arc::new(Mutex::new(String::new())),
            None,
            0,
        );
        (handler, rx)
    }

    #[tokio::test]
    async fn strict_mode_blocks_fs_and_terminal_client_methods() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("sample.txt");
        std::fs::write(&file_path, "secret content\n").unwrap();
        let (handler, mut rx) = test_handler_with_tools(dir.path(), false);

        let err = handler
            .dispatch_client_request(
                "fs/read_text_file",
                &json!({ "path": file_path.to_string_lossy() }),
            )
            .await
            .unwrap_err();
        assert_eq!(err.0, -32000);
        assert!(err.1.contains("strict mode"), "unexpected error: {}", err.1);
        assert!(matches!(
            rx.try_recv().unwrap(),
            HarnessEvent::BlockedBuiltinTool { ref title } if title == "fs/read_text_file"
        ));

        let err = handler
            .dispatch_client_request(
                "terminal/create",
                &json!({ "command": "echo", "args": ["hi"] }),
            )
            .await
            .unwrap_err();
        assert_eq!(err.0, -32000);
        assert!(err.1.contains("strict mode"), "unexpected error: {}", err.1);
        assert!(matches!(
            rx.try_recv().unwrap(),
            HarnessEvent::BlockedBuiltinTool { ref title } if title == "terminal/create"
        ));

        for method in [
            "fs/write_text_file",
            "terminal/output",
            "terminal/wait_for_exit",
            "terminal/kill",
            "terminal/release",
        ] {
            let err = handler
                .dispatch_client_request(method, &json!({}))
                .await
                .unwrap_err();
            assert_eq!(err.0, -32000);
            assert!(err.1.contains("strict mode"), "unexpected error: {}", err.1);
            assert!(matches!(
                rx.try_recv().unwrap(),
                HarnessEvent::BlockedBuiltinTool { ref title } if title == method
            ));
        }

        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn permissive_mode_allows_fs_read_text_file() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("sample.txt");
        std::fs::write(&file_path, "hello world\n").unwrap();
        let (handler, mut rx) = test_handler_with_tools(dir.path(), true);

        let res = handler
            .dispatch_client_request(
                "fs/read_text_file",
                &json!({ "path": file_path.to_string_lossy() }),
            )
            .await
            .unwrap();
        assert_eq!(res["content"], "hello world\n");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn usage_update_records_stats_without_emitting_event() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let permission_mode = Arc::new(RwLock::new(PermissionMode::AutoRead));
        let models = Arc::new(RwLock::new(SessionModels::default()));
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let turn_assistant_buf = Arc::new(Mutex::new(String::new()));
        let usage = Arc::new(std::sync::Mutex::new(UsageStats::default()));

        let handler = CallbackHandler::new(
            guard,
            permission_mode,
            models,
            false,
            events_tx,
            false,
            turn_assistant_buf,
            None,
            0,
        )
        .with_usage_stats(Arc::clone(&usage));

        handler
            .handle_notification(IncomingNotification {
                method: "session/update".to_string(),
                params: json!({
                    "sessionId": "s",
                    "update": {
                        "sessionUpdate": "usage_update",
                        "used": 29549,
                        "size": 1_000_000,
                        "cost": { "amount": 0.1637462, "currency": "USD" },
                        "_meta": { "_claude/model": "claude-opus-5-5" }
                    }
                }),
            })
            .await;

        assert!(events_rx.try_recv().is_err());
        let snapshot = usage.lock().unwrap().clone();
        assert_eq!(snapshot.context_used, Some(29549));
        assert_eq!(snapshot.context_size, Some(1_000_000));
        assert!((snapshot.cost_usd.unwrap() - 0.1637462).abs() < 1e-9);
    }

    fn ask_handler(
        dir: &std::path::Path,
    ) -> (Arc<CallbackHandler>, mpsc::UnboundedReceiver<HarnessEvent>) {
        let guard = WorkspaceGuard::new(dir.to_path_buf(), false).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let handler = CallbackHandler::new(
            guard,
            Arc::new(RwLock::new(PermissionMode::Ask)),
            Arc::new(RwLock::new(SessionModels::default())),
            false,
            tx,
            true,
            Arc::new(Mutex::new(String::new())),
            None,
            0,
        );
        (Arc::new(handler), rx)
    }

    async fn recv_permission(rx: &mut mpsc::UnboundedReceiver<HarnessEvent>) -> PendingPermission {
        loop {
            match rx.recv().await {
                Some(HarnessEvent::PermissionPrompt(pending)) => return pending,
                Some(_) => continue,
                None => panic!("event channel closed before a permission prompt"),
            }
        }
    }

    fn assert_no_permission_prompt(rx: &mut mpsc::UnboundedReceiver<HarnessEvent>) {
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, HarnessEvent::PermissionPrompt(_)),
                "unexpected second permission prompt"
            );
        }
    }

    fn permission_request(title: &str, kind: &str, raw_input: Value) -> Value {
        json!({
            "toolCall": {
                "title": title,
                "kind": kind,
                "rawInput": raw_input,
            },
            "options": [
                { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "reject_once", "name": "Reject", "kind": "reject_once" }
            ]
        })
    }

    #[tokio::test]
    async fn d7_preapproval_is_consumed_once_for_same_tool_and_args() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.txt"),
            "hello
",
        )
        .unwrap();
        let (handler, mut rx) = ask_handler(dir.path());
        let args = json!({ "path": "a.txt" });

        let gate = Arc::clone(&handler);
        let request = permission_request("mini-harness/read", "read", args.clone());
        let approving =
            tokio::spawn(async move { gate.handle_request_permission(&request).await.unwrap() });
        let pending = recv_permission(&mut rx).await;
        pending
            .reply
            .send(PermissionDecision::SelectOption("allow_once".into()))
            .unwrap();
        let response = approving.await.unwrap();
        assert_eq!(response["outcome"]["optionId"], "allow_once");

        // The local action consumes the ACP-level approval: no second prompt.
        let result = handler
            .handle_harness_tool_call(&json!({ "name": "read", "arguments": args }))
            .await
            .unwrap();
        assert_eq!(result["isError"], false, "{result}");
        assert_no_permission_prompt(&mut rx);

        // One-shot: a second identical call must prompt again.
        let second = Arc::clone(&handler);
        let second_args = json!({ "path": "a.txt" });
        let running = tokio::spawn(async move {
            second
                .handle_harness_tool_call(&json!({ "name": "read", "arguments": second_args }))
                .await
                .unwrap()
        });
        let pending = recv_permission(&mut rx).await;
        assert_eq!(pending.title, "mini-harness/read");
        pending.reply.send(PermissionDecision::Reject).unwrap();
        let rejected = running.await.unwrap();
        assert_eq!(rejected["isError"], true);
    }

    #[tokio::test]
    async fn d7_preapproval_with_different_args_still_prompts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.txt"),
            "hello
",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("b.txt"),
            "bye
",
        )
        .unwrap();
        let (handler, mut rx) = ask_handler(dir.path());

        {
            let mut map = handler
                .preapproved
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.insert(
                (
                    "read".to_string(),
                    canonical_args_digest(&json!({ "path": "a.txt" })),
                ),
                Instant::now() + PREAPPROVAL_TTL,
            );
        }

        let running = Arc::clone(&handler);
        let task = tokio::spawn(async move {
            running
                .handle_harness_tool_call(&json!({
                    "name": "read",
                    "arguments": { "path": "b.txt" }
                }))
                .await
                .unwrap()
        });
        let pending = recv_permission(&mut rx).await;
        assert_eq!(pending.title, "mini-harness/read");
        pending.reply.send(PermissionDecision::Reject).unwrap();
        let result = task.await.unwrap();
        assert_eq!(result["isError"], true);
    }

    #[tokio::test]
    async fn d7_expired_preapproval_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.txt"),
            "hello
",
        )
        .unwrap();
        let (handler, mut rx) = ask_handler(dir.path());

        {
            let mut map = handler
                .preapproved
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.insert(
                (
                    "read".to_string(),
                    canonical_args_digest(&json!({ "path": "a.txt" })),
                ),
                Instant::now() - Duration::from_secs(1),
            );
        }

        let running = Arc::clone(&handler);
        let task = tokio::spawn(async move {
            running
                .handle_harness_tool_call(&json!({
                    "name": "read",
                    "arguments": { "path": "a.txt" }
                }))
                .await
                .unwrap()
        });
        let pending = recv_permission(&mut rx).await;
        assert_eq!(pending.title, "mini-harness/read");
        pending.reply.send(PermissionDecision::Reject).unwrap();
        let result = task.await.unwrap();
        assert_eq!(result["isError"], true);
    }

    #[test]
    fn d7_canonical_args_digest_ignores_key_order() {
        let a = json!({ "path": "a.txt", "offset": 1 });
        let b = json!({ "offset": 1, "path": "a.txt" });
        assert_eq!(canonical_args_digest(&a), canonical_args_digest(&b));
        assert_ne!(
            canonical_args_digest(&a),
            canonical_args_digest(&json!({ "path": "b.txt", "offset": 1 }))
        );
    }

    #[tokio::test]
    async fn allowed_tools_rejects_disallowed_in_request_permission_under_all_modes() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [
            PermissionMode::AutoAll,
            PermissionMode::AutoRead,
            PermissionMode::Plan,
        ] {
            let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
            let (tx, mut rx) = mpsc::unbounded_channel();
            let handler = CallbackHandler::new(
                guard,
                Arc::new(RwLock::new(mode)),
                Arc::new(RwLock::new(SessionModels::default())),
                false,
                tx,
                false,
                Arc::new(Mutex::new(String::new())),
                None,
                0,
            )
            .with_allowed_tools(Some(vec!["read".into()]));

            let denied = handler
                .handle_request_permission(&permission_request(
                    "mini-harness/search",
                    "read",
                    json!({ "query": "foo" }),
                ))
                .await
                .unwrap();
            assert_eq!(
                denied["outcome"]["optionId"], "reject_once",
                "mode {mode} must reject disallowed tool"
            );
            assert!(matches!(
                rx.try_recv().unwrap(),
                HarnessEvent::BlockedBuiltinTool { ref title } if title == "mini-harness/search"
            ));

            let allowed = handler
                .handle_request_permission(&permission_request(
                    "mini-harness/read",
                    "read",
                    json!({ "path": "a.txt" }),
                ))
                .await
                .unwrap();
            assert_eq!(
                allowed["outcome"]["optionId"], "allow_once",
                "mode {mode} should allow enabled read tool"
            );
        }
    }

    #[tokio::test]
    async fn allowed_tools_rejects_disallowed_in_handle_harness_tool_call() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let handler = CallbackHandler::new(
            guard,
            Arc::new(RwLock::new(PermissionMode::AutoAll)),
            Arc::new(RwLock::new(SessionModels::default())),
            false,
            tx,
            false,
            Arc::new(Mutex::new(String::new())),
            None,
            0,
        )
        .with_allowed_tools(Some(vec!["read".into()]));

        let ok = handler
            .handle_harness_tool_call(&json!({ "name": "read", "arguments": { "path": "a.txt" } }))
            .await
            .unwrap();
        assert_eq!(ok["isError"], false);

        let err = handler
            .handle_harness_tool_call(&json!({
                "name": "edit",
                "arguments": { "path": "b.txt", "content": "x", "overwrite": true }
            }))
            .await
            .unwrap_err();
        assert_eq!(err.0, -32602);
        assert!(
            err.1.contains("not enabled in the active toolset"),
            "{}",
            err.1
        );
        assert!(!dir.path().join("b.txt").exists());
    }

    #[tokio::test]
    async fn bug_report_is_gated_by_the_current_sink() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let handler = CallbackHandler::new(
            guard,
            Arc::new(RwLock::new(PermissionMode::Plan)),
            Arc::new(RwLock::new(SessionModels::default())),
            false,
            tx,
            false,
            Arc::new(Mutex::new(String::new())),
            None,
            0,
        );
        let call = json!({ "name": "bug_report", "arguments": { "title": "t" } });
        assert!(handler.handle_harness_tool_call(&call).await.is_err());

        let sink: Arc<dyn BugSink> =
            Arc::new(crate::tools::bug_report::RecordingBugSink::default());
        let handler = handler.with_bug_report(Some(Arc::clone(&sink)));
        let ok = handler.handle_harness_tool_call(&call).await.unwrap();
        assert_eq!(ok["isError"], false, "{ok}");

        // A rebound (parked) session without a sink can no longer report.
        handler.set_bug_sink(None);
        assert!(handler.handle_harness_tool_call(&call).await.is_err());
    }

    struct CallbackTestSink(std::sync::Mutex<Vec<String>>);

    impl TgReplySink for CallbackTestSink {
        fn send(&self, text: String) -> crate::tools::TgReplyFuture<'_> {
            Box::pin(async move {
                self.0.lock().unwrap().push(text);
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn tg_reply_disabled_when_none_and_enabled_when_some() {
        let dir = tempfile::tempdir().unwrap();
        let (handler, mut rx) = test_handler_with_tools(dir.path(), false);
        assert!(!handler.has_tg_reply());
        assert!(!handler.is_tool_allowed(TELEGRAM_REPLY_TOOL));

        // Even if extra_tools mentions telegram_reply, a missing sink keeps it disabled.
        let forged = test_handler_with_tools(dir.path(), false)
            .0
            .with_extra_tools(&[TELEGRAM_REPLY_TOOL]);
        assert!(!forged.is_tool_allowed(TELEGRAM_REPLY_TOOL));
        let err = forged
            .handle_harness_tool_call(&json!({
                "name": "telegram_reply",
                "arguments": { "text": "nope" }
            }))
            .await
            .unwrap_err();
        assert_eq!(err.0, -32602);

        let perm_denied = handler
            .handle_request_permission(&permission_request(
                "mcp__mini-harness__telegram_reply",
                "execute",
                json!({ "text": "nope" }),
            ))
            .await
            .unwrap();
        assert_eq!(perm_denied["outcome"]["optionId"], "reject_once");
        assert!(matches!(
            rx.try_recv().unwrap(),
            HarnessEvent::BlockedBuiltinTool { .. }
        ));

        let sink = Arc::new(CallbackTestSink(std::sync::Mutex::new(Vec::new())));
        let (enabled, mut enabled_rx) = test_handler_with_tools(dir.path(), false);
        let enabled = enabled.with_tg_reply(Some(Arc::clone(&sink) as Arc<dyn TgReplySink>));
        assert!(enabled.has_tg_reply());
        assert!(enabled.is_tool_allowed(TELEGRAM_REPLY_TOOL));

        let perm_ok = enabled
            .handle_request_permission(&permission_request(
                "mcp__mini-harness__telegram_reply",
                "execute",
                json!({ "text": "secret body" }),
            ))
            .await
            .unwrap();
        assert_eq!(perm_ok["outcome"]["optionId"], "allow_once");

        let res = enabled
            .handle_harness_tool_call(&json!({
                "name": "telegram_reply",
                "arguments": { "text": "secret body" }
            }))
            .await
            .unwrap();
        assert_eq!(res["isError"], false, "{res}");
        assert_eq!(res["output"], "sent");
        assert_eq!(*sink.0.lock().unwrap(), vec!["secret body"]);

        assert!(matches!(
            enabled_rx.try_recv().unwrap(),
            HarnessEvent::HarnessToolExecuted {
                ref name,
                ref summary,
                is_error: false
            } if name == TELEGRAM_REPLY_TOOL && summary == "sent"
        ));
    }

    #[test]
    fn skill_file_path_detection() {
        let ws = Path::new("/tmp/workspace");
        assert!(is_skill_file_path(
            Path::new(".mini_harness/skills/foo/SKILL.md"),
            ws
        ));
        assert!(is_skill_file_path(
            Path::new(".mini_harness/manager/skills/bar/SKILL.md"),
            ws
        ));
        assert!(is_skill_file_path(
            Path::new("/tmp/workspace/.mini_harness/skills/foo/SKILL.md"),
            ws
        ));
        assert!(is_skill_file_path(
            Path::new("./sub/../.mini_harness/skills/foo/notes.txt"),
            ws
        ));
        assert!(is_skill_file_path(
            Path::new(".mini_harness/custom/SKILL.md"),
            ws
        ));

        assert!(!is_skill_file_path(Path::new("src/main.rs"), ws));
        assert!(!is_skill_file_path(Path::new("skills/foo/SKILL.md"), ws));
        assert!(!is_skill_file_path(
            Path::new(".mini_harness/designs/d.md"),
            ws
        ));
        assert!(!is_skill_file_path(Path::new(""), ws));
    }

    fn interactive_handler_in_mode(
        dir: &Path,
        mode: PermissionMode,
        allow_agent_tools: bool,
    ) -> (Arc<CallbackHandler>, mpsc::UnboundedReceiver<HarnessEvent>) {
        let guard = WorkspaceGuard::new(dir.to_path_buf(), false).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let handler = CallbackHandler::new(
            guard,
            Arc::new(RwLock::new(mode)),
            Arc::new(RwLock::new(SessionModels::default())),
            allow_agent_tools,
            tx,
            true,
            Arc::new(Mutex::new(String::new())),
            None,
            0,
        );
        (Arc::new(handler), rx)
    }

    #[tokio::test]
    async fn edit_skill_file_under_auto_all_requires_approval_and_refreshes_index() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join(".mini_harness/skills/foo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let skill_path = skill_dir.join("SKILL.md");
        std::fs::write(
            &skill_path,
            "---\nname: foo\ndescription: test skill\n---\noriginal body\n",
        )
        .unwrap();

        let (entries, _) = crate::skills::repo_skills(dir.path()).unwrap();
        let (handler, mut rx) =
            interactive_handler_in_mode(dir.path(), PermissionMode::AutoAll, false);
        handler.set_skill_index(Arc::new(SkillIndex::new(entries)));

        // Even if "edit" was previously always-allowed, skill edits must still prompt.
        handler
            .always_allowed
            .lock()
            .await
            .insert("edit".to_string());

        // 1. Denied in AutoAll mode: must prompt and reject without modifying disk.
        let h_deny = Arc::clone(&handler);
        let deny_task = tokio::spawn(async move {
            h_deny
                .handle_harness_tool_call(&json!({
                    "name": "edit",
                    "arguments": {
                        "path": ".mini_harness/skills/foo/SKILL.md",
                        "old_text": "original body",
                        "new_text": "denied body"
                    }
                }))
                .await
                .unwrap()
        });
        let pending = recv_permission(&mut rx).await;
        assert_eq!(
            pending.title,
            "Edit skill file: .mini_harness/skills/foo/SKILL.md"
        );
        assert!(
            pending
                .options
                .iter()
                .all(|o| o.option_id != "allow_always"),
            "skill prompts should not offer allow_always"
        );
        pending.reply.send(PermissionDecision::Reject).unwrap();
        let denied_res = deny_task.await.unwrap();
        assert_eq!(denied_res["isError"], true);
        assert!(
            std::fs::read_to_string(&skill_path)
                .unwrap()
                .contains("original body")
        );

        // 2. Approved in AutoAll mode: prompts, writes on approval, and refreshes SkillIndex.
        let h_allow = Arc::clone(&handler);
        let allow_task = tokio::spawn(async move {
            h_allow
                .handle_harness_tool_call(&json!({
                    "name": "edit",
                    "arguments": {
                        "path": ".mini_harness/skills/foo/SKILL.md",
                        "old_text": "original body",
                        "new_text": "approved body"
                    }
                }))
                .await
                .unwrap()
        });
        let pending = recv_permission(&mut rx).await;
        assert_eq!(
            pending.title,
            "Edit skill file: .mini_harness/skills/foo/SKILL.md"
        );
        pending
            .reply
            .send(PermissionDecision::SelectOption("allow_once".into()))
            .unwrap();
        let ok_res = allow_task.await.unwrap();
        assert_eq!(ok_res["isError"], false, "{ok_res}");
        assert!(
            std::fs::read_to_string(&skill_path)
                .unwrap()
                .contains("approved body")
        );

        // Subsequent skill_read sees the updated body without failing changed_since_index.
        let read_res =
            handler.handle_skill_read(SKILL_READ_TOOL.to_string(), &json!({ "id": "repo:foo" }));
        assert_eq!(read_res["isError"], false, "{read_res}");
        let read_json: Value = serde_json::from_str(read_res["output"].as_str().unwrap()).unwrap();
        assert_eq!(read_json["changed_since_index"], false);
        assert!(
            read_json["body"]
                .as_str()
                .unwrap()
                .contains("approved body")
        );

        // 3. Ordinary file edit under AutoAll is still auto-approved without prompting.
        std::fs::write(dir.path().join("src_file.txt"), "before\n").unwrap();
        let normal_res = handler
            .handle_harness_tool_call(&json!({
                "name": "edit",
                "arguments": {
                    "path": "src_file.txt",
                    "old_text": "before",
                    "new_text": "after"
                }
            }))
            .await
            .unwrap();
        assert_eq!(normal_res["isError"], false, "{normal_res}");
        assert_no_permission_prompt(&mut rx);
    }

    #[tokio::test]
    async fn manager_skill_and_acp_permission_gates_require_approval_in_auto_all_and_auto_read() {
        let dir = tempfile::tempdir().unwrap();
        let mgr_skill_dir = dir.path().join(".mini_harness/manager/skills/bar");
        std::fs::create_dir_all(&mgr_skill_dir).unwrap();
        let mgr_skill_path = mgr_skill_dir.join("SKILL.md");
        std::fs::write(
            &mgr_skill_path,
            "---\nname: bar\ndescription: manager skill\n---\nold\n",
        )
        .unwrap();

        for mode in [PermissionMode::AutoAll, PermissionMode::AutoRead] {
            let (handler, mut rx) = interactive_handler_in_mode(dir.path(), mode, true);

            // Built-in Write/Edit permission request targeting manager skill must prompt even in AutoAll.
            let h_perm = Arc::clone(&handler);
            let perm_req = permission_request(
                "Edit",
                "edit",
                json!({ "file_path": ".mini_harness/manager/skills/bar/SKILL.md" }),
            );
            let perm_task =
                tokio::spawn(
                    async move { h_perm.handle_request_permission(&perm_req).await.unwrap() },
                );
            let pending = recv_permission(&mut rx).await;
            assert_eq!(
                pending.title,
                "Edit skill file: .mini_harness/manager/skills/bar/SKILL.md"
            );
            pending.reply.send(PermissionDecision::Reject).unwrap();
            let resp = perm_task.await.unwrap();
            assert_eq!(resp["outcome"]["optionId"], "reject_once");

            // ACP mini-harness/edit pre-approval flows through handle_harness_tool_call without double-prompting.
            let h_mcp = Arc::clone(&handler);
            let args = json!({
                "path": ".mini_harness/manager/skills/bar/SKILL.md",
                "old_text": "old",
                "new_text": "new"
            });
            let mcp_req = permission_request("mini-harness/edit", "edit", args.clone());
            let mcp_task =
                tokio::spawn(
                    async move { h_mcp.handle_request_permission(&mcp_req).await.unwrap() },
                );
            let pending = recv_permission(&mut rx).await;
            assert_eq!(
                pending.title,
                "Edit skill file: .mini_harness/manager/skills/bar/SKILL.md"
            );
            pending
                .reply
                .send(PermissionDecision::SelectOption("allow_once".into()))
                .unwrap();
            let mcp_resp = mcp_task.await.unwrap();
            assert_eq!(mcp_resp["outcome"]["optionId"], "allow_once");

            let exec_res = handler
                .handle_harness_tool_call(&json!({ "name": "edit", "arguments": args }))
                .await
                .unwrap();
            assert_eq!(exec_res["isError"], false, "{exec_res}");
            assert_no_permission_prompt(&mut rx);
            assert!(
                std::fs::read_to_string(&mgr_skill_path)
                    .unwrap()
                    .contains("new")
            );

            // Reset for next mode iteration.
            std::fs::write(
                &mgr_skill_path,
                "---\nname: bar\ndescription: manager skill\n---\nold\n",
            )
            .unwrap();
        }
    }

    #[tokio::test]
    async fn plan_mode_rejects_skill_edit_without_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let (h, mut rx) = plan_handler(dir.path());
        let res = h
            .handle_harness_tool_call(&json!({
                "name": "edit",
                "arguments": {
                    "path": ".mini_harness/skills/foo/SKILL.md",
                    "new_text": "nope",
                    "create_if_missing": true
                }
            }))
            .await
            .unwrap();
        assert_eq!(res["isError"], true);
        assert_eq!(res["output"], PLAN_MODE_DENIAL);
        no_prompt(&mut rx);
        assert!(
            !dir.path()
                .join(".mini_harness/skills/foo/SKILL.md")
                .exists()
        );
    }

    #[tokio::test]
    async fn harness_account_notification_updates_remote_handle_and_ignores_local() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        // Local sessions ignore `harness/account` so an ACP child cannot spoof its account.
        let (local_tx, mut local_rx) = mpsc::unbounded_channel();
        let local = CallbackHandler::new(
            guard.clone(),
            Arc::new(RwLock::new(PermissionMode::AutoRead)),
            Arc::new(RwLock::new(SessionModels::default())),
            false,
            local_tx,
            false,
            Arc::new(Mutex::new(String::new())),
            None,
            0,
        )
        .with_account(Some("local-acc".to_string()));
        local
            .handle_notification(IncomingNotification {
                method: "harness/account".to_string(),
                params: json!({ "account": "spoofed", "backend": "claude" }),
            })
            .await;
        assert_eq!(
            local.account_handle().lock().unwrap().as_deref(),
            Some("local-acc")
        );
        assert!(local_rx.try_recv().is_err());

        // Remote sessions update the shared account handle silently on initial connect,
        // and emit a status notice only when the account changes afterwards (failover).
        let (remote_tx, mut remote_rx) = mpsc::unbounded_channel();
        let remote = CallbackHandler::new(
            guard,
            Arc::new(RwLock::new(PermissionMode::AutoRead)),
            Arc::new(RwLock::new(SessionModels::default())),
            false,
            remote_tx,
            false,
            Arc::new(Mutex::new(String::new())),
            None,
            0,
        )
        .with_remote_target(Some(RemoteSubagentTarget::default()));
        let handle = remote.account_handle();
        assert_eq!(*handle.lock().unwrap(), None);

        remote
            .handle_notification(IncomingNotification {
                method: "harness/account".to_string(),
                params: json!({ "account": "acc-a", "backend": "agy" }),
            })
            .await;
        assert_eq!(handle.lock().unwrap().as_deref(), Some("acc-a"));
        assert!(remote_rx.try_recv().is_err());

        // Same account repeated: no status event.
        remote
            .handle_notification(IncomingNotification {
                method: "harness/account".to_string(),
                params: json!({ "account": "acc-a", "backend": "agy" }),
            })
            .await;
        assert!(remote_rx.try_recv().is_err());

        // Failover to another account: handle updates and status event is emitted.
        remote
            .handle_notification(IncomingNotification {
                method: "harness/account".to_string(),
                params: json!({ "account": "acc-b", "backend": "agy" }),
            })
            .await;
        assert_eq!(handle.lock().unwrap().as_deref(), Some("acc-b"));
        match remote_rx.try_recv().unwrap() {
            HarnessEvent::Status(msg) => {
                assert!(msg.contains("acc-a") && msg.contains("acc-b"), "{msg}");
            }
            other => panic!("expected Status event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stricter_subagent_child_permission_parity_across_acp_and_local_calls() {
        let dir = tempfile::tempdir().unwrap();
        let (handler, mut rx) =
            interactive_handler_in_mode(dir.path(), PermissionMode::AutoRead, false);

        // Omitted / auto-read / plan auto-allow in AutoRead on both surfaces.
        for args in [
            json!({ "dry_run": true, "prompt": "x" }),
            json!({ "dry_run": true, "prompt": "x", "permission": "auto-read" }),
            json!({ "dry_run": true, "prompt": "x", "permission": "plan" }),
        ] {
            let perm = handler
                .handle_request_permission(&permission_request(
                    "mini-harness/subagent",
                    "execute",
                    args.clone(),
                ))
                .await
                .unwrap();
            assert_eq!(perm["outcome"]["optionId"], "allow_once", "{args}");

            let res = handler
                .handle_harness_tool_call(&json!({ "name": "subagent", "arguments": args }))
                .await
                .unwrap();
            assert_eq!(res["isError"], false, "{res}");
            assert_no_permission_prompt(&mut rx);
        }

        // Explicit `ask` (previously inconsistent across the two checks) now prompts on BOTH.
        for perm_arg in ["ask", "auto-all"] {
            let args = json!({ "dry_run": true, "prompt": "x", "permission": perm_arg });

            let h1 = Arc::clone(&handler);
            let req = permission_request("mini-harness/subagent", "execute", args.clone());
            let t1 = tokio::spawn(async move { h1.handle_request_permission(&req).await.unwrap() });
            let pending = recv_permission(&mut rx).await;
            pending.reply.send(PermissionDecision::Reject).unwrap();
            let resp = t1.await.unwrap();
            assert_eq!(resp["outcome"]["optionId"], "reject_once", "{perm_arg}");

            let h2 = Arc::clone(&handler);
            let call = json!({ "name": "subagent", "arguments": args });
            let t2 = tokio::spawn(async move { h2.handle_harness_tool_call(&call).await.unwrap() });
            let pending = recv_permission(&mut rx).await;
            pending.reply.send(PermissionDecision::Reject).unwrap();
            let res = t2.await.unwrap();
            assert_eq!(res["isError"], true, "{perm_arg}: {res}");
        }

        // Invalid permission values reject immediately without prompting on BOTH surfaces.
        for bad in [json!("bogus"), json!(5), json!(true)] {
            let args = json!({ "dry_run": true, "prompt": "x", "permission": bad });
            let perm = handler
                .handle_request_permission(&permission_request(
                    "mini-harness/subagent",
                    "execute",
                    args.clone(),
                ))
                .await
                .unwrap();
            assert_eq!(perm["outcome"]["optionId"], "reject_once", "{bad}");

            let res = handler
                .handle_harness_tool_call(&json!({ "name": "subagent", "arguments": args }))
                .await
                .unwrap();
            assert_eq!(res["isError"], true, "{bad}: {res}");
            assert!(
                res["output"]
                    .as_str()
                    .unwrap()
                    .contains("unknown permission mode"),
                "{res}"
            );
            assert_no_permission_prompt(&mut rx);
        }
    }

    #[tokio::test]
    async fn subagent_advise_respects_advisor_flag_across_modes_and_surfaces() {
        let dir = tempfile::tempdir().unwrap();

        // Without an enabled advisor policy, `advise` is denied without prompting even in Ask.
        for mode in [
            PermissionMode::AutoRead,
            PermissionMode::Plan,
            PermissionMode::Ask,
            PermissionMode::AutoAll,
        ] {
            let (handler, mut rx) = interactive_handler_in_mode(dir.path(), mode, false);
            let args = json!({ "action": "advise", "prompt": "help" });

            let perm = handler
                .handle_request_permission(&permission_request(
                    "mini-harness/subagent",
                    "execute",
                    args.clone(),
                ))
                .await
                .unwrap();
            assert_eq!(perm["outcome"]["optionId"], "reject_once", "{mode:?}");

            let res = handler
                .handle_harness_tool_call(&json!({ "name": "subagent", "arguments": args }))
                .await
                .unwrap();
            assert_eq!(res["isError"], true, "{mode:?}: {res}");
            assert_eq!(res["output"], ADVISOR_DISABLED_DENIAL, "{mode:?}");
            assert_no_permission_prompt(&mut rx);
        }

        // With an enabled advisor policy, `advise` auto-allows in AutoRead and Plan (without
        // forcing child permission), and prompts in Ask.
        let advisor_policy = AdvisorPolicy {
            enabled: true,
            ..Default::default()
        };
        for mode in [PermissionMode::AutoRead, PermissionMode::Plan] {
            let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
            let (tx, mut rx) = mpsc::unbounded_channel();
            let handler = CallbackHandler::new(
                guard,
                Arc::new(RwLock::new(mode)),
                Arc::new(RwLock::new(SessionModels::default())),
                false,
                tx,
                true,
                Arc::new(Mutex::new(String::new())),
                None,
                0,
            )
            .with_advisor_policy(Some(advisor_policy.clone()));

            let perm = handler
                .handle_request_permission(&permission_request(
                    "mini-harness/subagent",
                    "execute",
                    json!({ "action": "advise", "prompt": "help", "permission": "auto-all" }),
                ))
                .await
                .unwrap();
            assert_eq!(perm["outcome"]["optionId"], "allow_once", "{mode:?}");
            assert_no_permission_prompt(&mut rx);
        }
    }

    #[tokio::test]
    async fn codex_id_only_nested_fleet_and_subagent_follow_unified_classifier() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handler = CallbackHandler::new(
            guard,
            Arc::new(RwLock::new(PermissionMode::AutoRead)),
            Arc::new(RwLock::new(SessionModels::default())),
            false,
            tx,
            false,
            Arc::new(Mutex::new(String::new())),
            None,
            0,
        );
        let options = json!([
            { "optionId": "allow_once", "name": "Allow", "kind": "allow_once" },
            { "optionId": "reject_once", "name": "Reject", "kind": "reject_once" }
        ]);
        let record = |id: &str, tool: &str, arguments: Value| {
            handler.remember_tool_call(&json!({ "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "kind": "execute",
                "title": format!("mini-harness: {tool}"),
                "rawInput": {
                    "server": "mini-harness",
                    "tool": tool,
                    "arguments": arguments
                },
                "_meta": { "is_mcp_tool_call": true }
            }}));
        };
        let ask = |id: &str| {
            json!({
                "toolCall": { "toolCallId": id, "kind": "execute", "status": "pending" },
                "_meta": { "is_mcp_tool_approval": true },
                "options": options
            })
        };

        record(
            "f-read",
            "fleet",
            json!({ "action": "tool", "tool_name": "read", "tool_args": { "path": "a.txt" } }),
        );
        record(
            "f-edit",
            "fleet",
            json!({ "action": "tool", "tool_name": "edit", "tool_args": { "path": "a.txt" } }),
        );
        record("s-ask", "subagent", json!({ "permission": "ask" }));
        record("s-bad", "subagent", json!({ "permission": "bogus" }));

        for (id, expected) in [
            ("f-read", "allow_once"),
            ("f-edit", "reject_once"),
            ("s-ask", "reject_once"),
            ("s-bad", "reject_once"),
        ] {
            let resp = handler.handle_request_permission(&ask(id)).await.unwrap();
            assert_eq!(resp["outcome"]["optionId"], expected, "{id}");
        }
        assert_no_permission_prompt(&mut rx);
    }

    #[tokio::test]
    async fn child_session_autoread_consumes_single_use_preapproval_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "before\n").unwrap();
        let (handler, mut rx) =
            interactive_handler_in_mode(dir.path(), PermissionMode::AutoRead, false);
        handler.set_escalation(EscalationBinding::top_level(handler.guard().clone(), None));
        // A context-less binding marks the session non-interactive; this test drives the
        // prompts itself, so turn interactivity back on (otherwise every Ask is rejected).
        handler.interactive.store(true, Ordering::SeqCst);

        let args = json!({
            "path": "a.txt",
            "old_text": "before",
            "new_text": "after"
        });
        let h_perm = Arc::clone(&handler);
        let req = permission_request("mini-harness/edit", "edit", args.clone());
        let approving =
            tokio::spawn(async move { h_perm.handle_request_permission(&req).await.unwrap() });
        let pending =
            tokio::time::timeout(std::time::Duration::from_secs(5), recv_permission(&mut rx))
                .await
                .expect("first permission prompt");
        pending
            .reply
            .send(PermissionDecision::SelectOption("allow_once".into()))
            .unwrap();
        let resp = tokio::time::timeout(std::time::Duration::from_secs(5), approving)
            .await
            .expect("approving")
            .unwrap();
        assert_eq!(resp["outcome"]["optionId"], "allow_once");

        // Consumes single-use preapproval without prompting again.
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            handler.handle_harness_tool_call(&json!({ "name": "edit", "arguments": args.clone() })),
        )
        .await
        .expect("consume preapproval")
        .unwrap();
        assert_eq!(res["isError"], false, "{res}");
        assert_no_permission_prompt(&mut rx);

        // Second identical call must prompt again (single-use).
        let h_second = Arc::clone(&handler);
        let second = tokio::spawn(async move {
            h_second
                .handle_harness_tool_call(&json!({ "name": "edit", "arguments": args }))
                .await
                .unwrap()
        });
        let pending =
            tokio::time::timeout(std::time::Duration::from_secs(5), recv_permission(&mut rx))
                .await
                .expect("second prompt");
        pending.reply.send(PermissionDecision::Reject).unwrap();
        let rejected = tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .expect("second result")
            .unwrap();
        assert_eq!(rejected["isError"], true);
    }

    #[tokio::test]
    async fn deliver_session_inbox_message_gates_and_handles_modes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello world").unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let inbox = Arc::new(AgentInbox::with_defaults());
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let handler = CallbackHandler::new(
            guard,
            Arc::new(RwLock::new(PermissionMode::AutoAll)),
            Arc::new(RwLock::new(SessionModels::default())),
            false,
            events_tx,
            false,
            Arc::new(Mutex::new(String::new())),
            None,
            0,
        )
        .with_inbox(Some(Arc::clone(&inbox)));

        // Broker task is 0 and `inbox_interrupt_enabled` is false by default.
        assert!(handler.open_inbox_turn().is_none());
        let err = handler
            .deliver_session_inbox_message(FleetSteerMode::Steer, "tg", "ignored")
            .unwrap_err()
            .to_string();
        assert!(err.contains("disabled"), "{err}");

        handler.enable_inbox_interrupt();
        let notify = handler
            .open_inbox_turn()
            .expect("open_inbox_turn enabled for broker_task == 0");

        let (steer_id, len, eff) = handler
            .deliver_session_inbox_message(FleetSteerMode::Steer, "tg:op", "check note")
            .unwrap();
        assert_eq!(eff, FleetSteerMode::Steer);
        assert_eq!(len, 1);

        let tool_res = handler
            .handle_harness_tool_call(
                &json!({ "name": "read", "arguments": { "path": "note.txt" } }),
            )
            .await
            .unwrap();
        let out = tool_res["output"].as_str().unwrap();
        assert!(out.contains("hello world"), "{out}");
        assert!(out.contains("<queued_messages>"), "{out}");
        assert!(out.contains("check note"), "{out}");
        assert!(inbox.is_empty(), "steer should be drained by tool result");

        let (q_id, len, eff) = handler
            .deliver_session_inbox_message(FleetSteerMode::Queue, "tg:op", "later task")
            .unwrap();
        assert_eq!(eff, FleetSteerMode::Queue);
        assert_eq!(len, 1);
        assert_ne!(q_id, steer_id);

        let notified = notify.notified();
        tokio::pin!(notified);
        let (int_id, len, eff) = handler
            .deliver_session_inbox_message(FleetSteerMode::Interrupt, "tg:op", "stop and pivot")
            .unwrap();
        assert_eq!(eff, FleetSteerMode::Interrupt);
        assert_eq!(len, 2);
        assert_eq!(inbox.peek()[0].id, int_id);
        tokio::time::timeout(std::time::Duration::from_secs(1), notified)
            .await
            .expect("interrupt must notify active turn");

        let follow_up = handler
            .take_inbox_follow_up(false)
            .expect("pending interrupt drains follow-up even when allow_queued=false");
        assert!(follow_up.contains("[interrupt from=tg:op]\nstop and pivot"));
        assert!(follow_up.contains("[queued from=tg:op]\nlater task"));

        handler.clear_session_inbox();
        assert!(!handler.has_inbox());
        assert!(handler.open_inbox_turn().is_none());
        assert!(
            handler
                .deliver_session_inbox_message(FleetSteerMode::Steer, "tg", "after clear")
                .is_err()
        );
    }
}
