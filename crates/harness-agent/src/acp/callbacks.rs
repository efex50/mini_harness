use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, RwLock, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::acp::types::{
    PermissionOption, SessionModels, SessionUpdateEvent, UsageStats, is_harness_mcp_tool,
    parse_session_update, parse_usage_update,
};
use crate::config::PermissionMode;
use crate::fleet::proto::AdvisorPolicy;
use crate::history::HistoryStore;
use crate::rpc::{IncomingNotification, IncomingRequest};
use crate::skills::{SkillIndex, SkillSession};
use crate::tools::design::DesignCapture;
use crate::tools::edit::write_atomic;
use crate::tools::read::read_raw_slice;
use crate::tools::scope::{ScopeRequestArgs, run_scope_request};
use crate::tools::shell::TerminalManager;
use crate::tools::subagent_broker::{self, EscalationBinding, EscalationContext};
use crate::tools::{
    AdvisorRuntime, EXTRA_TOOL_NAMES, HARNESS_TOOL_NAMES, RemoteSubagentTarget, SCOPE_REQUEST_TOOL,
    SKILL_READ_TOOL, ToolResult, WorkspaceGuard, execute_tool_with_allowed,
};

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
    /// Escalation route of the running subagent task; `None` for top-level sessions.
    escalation: StdMutex<Option<EscalationBinding>>,
    design: StdMutex<Option<Arc<DesignCapture>>>,
    turn_assistant_buf: Arc<Mutex<String>>,
    history_recorder: Option<(HistoryStore, Arc<RwLock<String>>)>,
    subagent_depth: usize,
    remote_target: Option<RemoteSubagentTarget>,
    advisor_runtime: Option<Arc<AdvisorRuntime>>,
    suppress_replay: Arc<AtomicBool>,
    usage: Option<Arc<std::sync::Mutex<UsageStats>>>,
    /// Broker task of the session (0 = top level).
    broker_task: std::sync::atomic::AtomicU64,
}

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
            escalation: StdMutex::new(None),
            design: StdMutex::new(None),
            turn_assistant_buf,
            history_recorder,
            subagent_depth,
            remote_target: None,
            advisor_runtime: None,
            suppress_replay: Arc::new(AtomicBool::new(false)),
            usage: None,
            broker_task: std::sync::atomic::AtomicU64::new(0),
        }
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

    /// Subagent sessions treat an ACP approval as covering the matching local call in
    /// `auto-read` too, so one action is not escalated twice.
    fn preapproval_applies(&self, mode: PermissionMode) -> bool {
        mode == PermissionMode::Ask
            || (mode == PermissionMode::AutoRead
                && self
                    .escalation
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some())
    }

    fn is_tool_allowed(&self, name: &str) -> bool {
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

    pub(crate) async fn handle_notification(&self, notif: IncomingNotification) {
        if notif.method != "session/update" {
            return;
        }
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
        let title = tool_call
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("tool");
        let kind = tool_call
            .get("kind")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let raw_input = tool_call.get("rawInput").unwrap_or(&Value::Null);
        let meta = tool_call.get("_meta").unwrap_or(&Value::Null);
        let options: Vec<PermissionOption> = params
            .get("options")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        let matched_harness = is_harness_mcp_tool(title, raw_input, meta);

        // Strict built-in tool blocking when agent built-in tools are disabled.
        if !self.allow_agent_tools && matched_harness.is_none() {
            self.emit(HarnessEvent::BlockedBuiltinTool {
                title: title.to_string(),
            });
            return Ok(reject_permission_response(&options));
        }

        if let Some(name) = matched_harness
            && !self.is_tool_allowed(name)
        {
            self.emit(HarnessEvent::BlockedBuiltinTool {
                title: title.to_string(),
            });
            return Ok(reject_permission_response(&options));
        }

        let mode = *self.permission_mode.read().await;
        // Opt-in tools carry their own approval (`scope_request`) or have no side effect.
        if let Some(name) = matched_harness
            && EXTRA_TOOL_NAMES.contains(&name)
        {
            return Ok(
                if mode == PermissionMode::Plan && name == SCOPE_REQUEST_TOOL {
                    reject_permission_response(&options)
                } else {
                    allow_permission_response(&options)
                },
            );
        }
        if mode == PermissionMode::Plan {
            // Plan mode never prompts and ignores "allow always" grants from other modes.
            let allowed = match matched_harness {
                Some(name) => is_plan_allowed_harness_call(name, raw_input),
                None => kind.as_deref() == Some("read"),
            };
            return Ok(if allowed {
                allow_permission_response(&options)
            } else {
                reject_permission_response(&options)
            });
        }

        let tool_key = matched_harness.unwrap_or(title).to_string();
        if self.always_allowed.lock().await.contains(&tool_key) {
            return Ok(allow_permission_response(&options));
        }

        let auto_allow = match mode {
            PermissionMode::Plan => unreachable!("plan handled above"),
            PermissionMode::AutoAll => true,
            PermissionMode::AutoRead => match matched_harness {
                Some("ls" | "read" | "search") => true,
                Some("subagent") => {
                    is_subagent_advise_call(raw_input)
                        || matches!(
                            raw_input.get("permission").and_then(Value::as_str),
                            None | Some("auto-read" | "plan")
                        )
                }
                Some("fleet") => is_fleet_call_read_only(raw_input),
                Some(_) => false,
                None => kind.as_deref() == Some("read"),
            },
            PermissionMode::Ask => false,
        };

        if auto_allow {
            return Ok(allow_permission_response(&options));
        }

        if !self.interactive.load(Ordering::SeqCst) {
            return Ok(reject_permission_response(&options));
        }

        let (tx, rx) = oneshot::channel();
        let summary = summarize_json(raw_input);
        let prompt = PendingPermission {
            title: title.to_string(),
            kind,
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
                self.always_allowed.lock().await.insert(tool_key);
                if self.preapproval_applies(mode)
                    && let Some(name) = matched_harness
                {
                    self.remember_preapproval(name, raw_input);
                }
                Ok(selected_response(&opt_id))
            }
            Ok(PermissionDecision::SelectOption(opt_id)) => {
                if self.preapproval_applies(mode)
                    && !opt_id.starts_with("reject")
                    && let Some(name) = matched_harness
                {
                    self.remember_preapproval(name, raw_input);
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
        let mode = *self.permission_mode.read().await;
        if mode == PermissionMode::Plan {
            return if is_read_only {
                Ok(())
            } else {
                Err((-32000, PLAN_MODE_DENIAL.to_string()))
            };
        }
        if self.always_allowed.lock().await.contains(tool_key) {
            return Ok(());
        }

        let auto_allow = match mode {
            PermissionMode::AutoAll => true,
            PermissionMode::AutoRead => is_read_only,
            PermissionMode::Plan | PermissionMode::Ask => false,
        };
        if auto_allow {
            return Ok(());
        }

        // D7: an ACP `session/request_permission` approval for the same harness tool and
        // arguments is a one-shot pre-approval; consume it instead of prompting again.
        if self.preapproval_applies(mode) && self.consume_preapproval(tool_key, input) {
            return Ok(());
        }

        if !self.interactive.load(Ordering::SeqCst) {
            return Err((
                -32000,
                format!("permission denied for {tool_key} in non-interactive mode"),
            ));
        }

        let options = synthetic_permission_options();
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
                self.always_allowed
                    .lock()
                    .await
                    .insert(tool_key.to_string());
                Ok(())
            }
            Ok(PermissionDecision::SelectOption(opt_id)) if opt_id == "allow_always" => {
                self.always_allowed
                    .lock()
                    .await
                    .insert(tool_key.to_string());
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

        self.authorize_local_action(
            "edit",
            &format!("fs/write_text_file: {path}"),
            Some("edit"),
            format!("Write {} bytes to {path}", content.len()),
            params,
            false,
        )
        .await?;

        write_atomic(&self.guard, path, content).map_err(|e| (-32000, e.to_string()))?;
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
        if !HARNESS_TOOL_NAMES.contains(&name.as_str()) && !self.extra_tools.contains(name.as_str())
        {
            return Err((-32602, format!("unknown harness tool: {name}")));
        }
        if !self.is_tool_allowed(&name) {
            return Err((
                -32602,
                format!("tool `{name}` is not enabled in the active toolset"),
            ));
        }
        let mut arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let plan_mode = *self.permission_mode.read().await == PermissionMode::Plan;
        if EXTRA_TOOL_NAMES.contains(&name.as_str()) {
            return Ok(self.handle_extra_tool(name, arguments, plan_mode).await);
        }
        if plan_mode
            && name == "subagent"
            && !is_subagent_advise_call(&arguments)
            && let Some(obj) = arguments.as_object_mut()
        {
            // A child session can never hold more permission than plan.
            obj.insert("permission".to_string(), json!("plan"));
        }

        let is_read_only = if plan_mode {
            is_plan_allowed_harness_call(&name, &arguments)
        } else {
            match name.as_str() {
                "ls" | "read" | "search" => true,
                "subagent" => {
                    is_subagent_advise_call(&arguments)
                        || arguments
                            .get("permission")
                            .and_then(Value::as_str)
                            .unwrap_or("auto-read")
                            != "auto-all"
                }
                "fleet" => is_fleet_call_read_only(&arguments),
                _ => false,
            }
        };
        let summary = summarize_json(&arguments);
        if let Err((_, denial)) = self
            .authorize_local_action(
                &name,
                &format!("mini-harness/{name}"),
                Some(if is_read_only { "read" } else { "edit" }),
                summary.clone(),
                &arguments,
                is_read_only,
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

        let task = Some(self.broker_task.load(Ordering::SeqCst)).filter(|t| *t != 0);
        let parent_allowed_tools = self.allowed_tools_vec();
        let res = subagent_broker::with_escalation_context(
            self.child_context(),
            subagent_broker::CURRENT_TASK.scope(
                task,
                Box::pin(execute_tool_with_allowed(
                    &self.guard,
                    &name,
                    arguments.clone(),
                    self.subagent_depth,
                    self.remote_target.clone(),
                    self.advisor_runtime.clone(),
                    parent_allowed_tools,
                )),
            ),
        )
        .await;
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
            name,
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
        Ok(payload)
    }
}

impl CallbackHandler {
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

    /// `scope_request`, `design_review`, `design_edit` and `skill_read`.
    async fn handle_extra_tool(&self, name: String, arguments: Value, plan_mode: bool) -> Value {
        if name == SKILL_READ_TOOL {
            return self.handle_skill_read(name, &arguments);
        }
        let res = if name == SCOPE_REQUEST_TOOL {
            if plan_mode {
                ToolResult::err(PLAN_MODE_DENIAL)
            } else {
                match serde_json::from_value::<ScopeRequestArgs>(arguments) {
                    Ok(args) => {
                        let broker = subagent_broker::broker();
                        match run_scope_request(&broker, &self.escalation_binding(), args).await {
                            Ok(out) => ToolResult::ok(out),
                            Err(err) => ToolResult::err(format!("{err:#}")),
                        }
                    }
                    Err(e) => ToolResult::err(format!("invalid arguments for {name}: {e}")),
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

        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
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
                        let line = match lines.next_line().await {
                            Ok(Some(line)) => line,
                            Ok(None) => break,
                            Err(err) => {
                                tracing::warn!("local MCP bridge read failed: {err}");
                                break;
                            }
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

fn is_subagent_advise_call(args: &Value) -> bool {
    args.get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|a| a.eq_ignore_ascii_case("advise"))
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

/// Plan mode allows only pure reads, `subagent` (child forced to plan) and `fleet list`.
fn is_plan_allowed_harness_call(name: &str, args: &Value) -> bool {
    match name {
        "ls" | "read" | "search" | "subagent" => true,
        "fleet" => is_fleet_list_call(args),
        _ => false,
    }
}

fn is_fleet_list_call(args: &Value) -> bool {
    match args.get("action") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => {
            let t = s.trim();
            t.is_empty() || t.eq_ignore_ascii_case("list")
        }
        Some(_) => false,
    }
}

fn is_fleet_call_read_only(args: &Value) -> bool {
    let action = match args.get("action") {
        None | Some(Value::Null) => "list".to_string(),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                "list".to_string()
            } else {
                trimmed.to_ascii_lowercase()
            }
        }
        Some(_) => return false,
    };
    match action.as_str() {
        "list" => true,
        "tool" => matches!(
            args.get("tool_name").and_then(Value::as_str).map(str::trim),
            Some("ls" | "read" | "search")
        ),
        _ => false,
    }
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

    #[test]
    fn plan_allowed_harness_calls() {
        assert!(is_plan_allowed_harness_call("ls", &json!({})));
        assert!(is_plan_allowed_harness_call("subagent", &json!({})));
        assert!(is_plan_allowed_harness_call("fleet", &json!({})));
        assert!(is_plan_allowed_harness_call(
            "fleet",
            &json!({ "action": "list" })
        ));
        assert!(!is_plan_allowed_harness_call(
            "fleet",
            &json!({ "action": "exec" })
        ));
        assert!(!is_plan_allowed_harness_call("edit", &json!({})));
        assert!(!is_plan_allowed_harness_call("shell", &json!({})));
    }

    #[test]
    fn fleet_read_only_classification() {
        assert!(is_fleet_call_read_only(&json!({})));
        assert!(is_fleet_call_read_only(&json!({ "action": "list" })));
        assert!(is_fleet_call_read_only(&json!({ "action": "  " })));
        assert!(is_fleet_call_read_only(
            &json!({ "action": "tool", "tool_name": "ls" })
        ));
        assert!(is_fleet_call_read_only(
            &json!({ "action": "tool", "tool_name": "read" })
        ));
        assert!(is_fleet_call_read_only(
            &json!({ "action": "tool", "tool_name": "search" })
        ));
        assert!(!is_fleet_call_read_only(
            &json!({ "action": "tool", "tool_name": "edit" })
        ));
        assert!(!is_fleet_call_read_only(
            &json!({ "action": "tool", "tool_name": "shell" })
        ));
        assert!(!is_fleet_call_read_only(&json!({ "action": "exec" })));
        assert!(!is_fleet_call_read_only(&json!({ "action": "prompt" })));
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
}
