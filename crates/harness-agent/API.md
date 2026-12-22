<!-- synced_at: ed2d2e9 -->
# harness-agent — Public API

Verified from `src/lib.rs` and the `pub` item tree. Public modules: `accounts`, `acp`, `agy_store`, `backends`, `capabilities`, `config`, `fleet`, `history`, `mcp`, `oneshot`, `primer`, `settings`, `skills`, `tools`, `usage`; plus re-exports `pub use harness_core::{permission, rpc, tls}`.

Cross-crate types are linked, not redefined:
`PermissionMode` → [harness-core API](../harness-core/API.md#PermissionMode);
`WorkspaceGuard`, `ScopeSet`, `ScopeAccess`, `ScopeGrantSpec`, `GrantOrigin`, `ToolResult`, `Toolset`, `CORE_WORKSPACE_TOOLS`, `WORKSPACE_TOOL_DESCRIPTORS`, `WorkspaceSurface`, `WorkspaceToolDescriptor`, `RemoteSpec`, `Tool`, `ApprovalPolicy`, `Gate`, `Guarded`, `Registry`, `execute_workspace_tool`, `SCOPE_REQUEST_TOOL`, `DESIGN_REVIEW_TOOL`, `DESIGN_EDIT_TOOL`, `SKILL_READ_TOOL`, `SCOPE_GRANT_MAX_TTL_SECS` → [harness-core API](../harness-core/API.md);
`RpcClient`, `IncomingNotification`, `rpc_result`, `rpc_error`, `BridgeToolCall` → [harness-core API](../harness-core/API.md#rpc);
`TlsClientOptions`, `TlsAcceptor`, `TlsConnector` → [harness-core API](../harness-core/API.md#tls);
`resolve_app_dir`, `create_private_dir_all`, `write_private_atomic`, `RenameMode`, `WriteStage` → [harness-core API](../harness-core/API.md#paths);
`AdvisorPolicy`, `FleetTicket`, `WorkerView`, `PredefinedSelector`/`Selector`, `TgSendError`, `TG_RELAY_MAX_CHARS` → [harness-core API](../harness-core/API.md#fleet);
`NetPolicy`, `PodmanPolicy`, `BrowserGrant`, `NetGrant`, `ContainerRunRequest` → [harness-core API](../harness-core/API.md#net_policy);
`DesignReviewPayload`, `DesignEditPayload` → [workflow-core API](../workflow-core/API.md#module-design_loop-srcdesign_looprs-re-exported).

## config (`crate::config`)

### BackendPreset
Re-exported from `crate::backends::catalog` (`register_backends!`).
`#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]` (`serde(rename_all = "kebab-case")`).
Variants: `Agy`, `Gemini`, `Claude`, `ClaudeAdapter`, `OpenCode`, `Codex` (`#[value(name = "codex", alias = "codex-acp")]`), `Custom`. `Display` prints `backends::preset_id(*self)` (`agy|gemini|claude|claude-adapter|opencode|codex|custom`).

`pub fn parse_backend_name(s: &str) -> anyhow::Result<BackendPreset>` — trims, matches `"custom"` or a registered provider id/alias via `backends::find_backend` (case-insensitive); else errors listing `backends::cli_ids()`.

### HarnessConfig
```rust
pub struct HarnessConfig {
    pub backend: BackendPreset,
    pub custom_cmd: Option<String>,
    pub cwd: PathBuf,
    pub permission: PermissionMode,
    pub allow_agent_tools: bool,
    pub allow_outside_workspace: bool,
    pub show_thoughts: bool,
    pub disable_mcp: bool,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub resume_session: Option<String>,
    pub persist_history: bool,
    pub allowed_tools: Option<Vec<String>>,
    pub account: Option<String>,
    pub role_fallback: Option<String>,
}
```
`Default`: `Agy`, cwd `"."`, `PermissionMode::AutoRead`, `persist_history = true`, `allow_agent_tools/allow_outside_workspace/show_thoughts/disable_mcp = false`.
- `pub fn resolve_agent_command(&self) -> anyhow::Result<(String, Vec<String>)>`
- `pub fn with_toolset(self, toolset: Toolset) -> Self` — sets `allowed_tools = toolset.harness_tools()`.
- `pub fn with_allowed_tools(self, tools: Option<Vec<String>>) -> Self`
- `pub fn canonical_allowed_tools(&self) -> Option<Vec<String>>` — lowercases, filters empty, keeps only `HARNESS_TOOL_NAMES` in canonical order.

`pub fn resolve_backend_command(backend: BackendPreset, custom_cmd: Option<&str>) -> anyhow::Result<(String, Vec<String>)>` — splits a custom command, else asks the provider; errors for `Custom` without one.

`pub fn split_command_line(input: &str) -> anyhow::Result<(String, Vec<String>)>` — shell-like single/double quoting.

`pub use crate::permission::PermissionMode;`

## capabilities (`crate::capabilities`)

### MediaCapabilities
`#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]`
Fields: `image: bool`, `audio: bool`, `video: bool`, `pdf: bool`.
- `pub fn for_model(backend: BackendPreset, model: Option<&str>) -> Self` — model-name classification with backend fallback.
- `pub fn intersect_acp(self, acp_prompt_caps: &serde_json::Value) -> Self`
- `pub fn for_agent(backend: BackendPreset, model: Option<&str>, acp_prompt_caps: &serde_json::Value) -> Self`
- `pub fn supports_mime(self, mime: &str) -> bool` — `application/pdf`, `image/*`, `audio/*`, `video/*`.

## backends (`crate::backends`)

`pub mod {claude, codex, gemini, opencode, preferences, selection};` (internal `catalog` module re-exported at `backends`).

### CatalogModel
```rust
pub struct CatalogModel {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub reasoning_levels: &'static [&'static str],
}
```

### BackendProvider
`pub trait BackendProvider: Send + Sync`
- `fn preset(&self) -> BackendPreset`
- `fn id(&self) -> &'static str`
- `fn display_name(&self) -> &'static str`
- `fn aliases(&self) -> &'static [&'static str]`
- `fn default_models(&self) -> &'static [CatalogModel]`
- `fn default_reasoning_levels(&self) -> &'static [&'static str]`
- `fn reasoning_levels_for_model(&self, model_id: Option<&str>) -> &'static [&'static str]` — default: model entry, else defaults.
- `fn resolve_command(&self) -> anyhow::Result<(String, Vec<String>)>`

Functions (re-exported from `catalog` and `mod`):
- `pub fn all_backends() -> Vec<&'static dyn BackendProvider>` — agy, gemini, claude, claude-adapter, opencode, codex.
- `pub fn picker_backends() -> Vec<&'static dyn BackendProvider>` — agy, claude, codex.
- `pub fn primary_backends() -> Vec<&'static dyn BackendProvider>` — agy, claude, opencode, codex.
- `pub fn auto_backends() -> Vec<&'static dyn BackendProvider>` — claude, agy, opencode, codex.
- `pub fn provider_for(preset: BackendPreset) -> Option<&'static dyn BackendProvider>`
- `pub fn find_backend(name: &str) -> Option<&'static dyn BackendProvider>`
- `pub fn preset_id(preset: BackendPreset) -> &'static str` — provider id or `"custom"`.
- `pub fn role_id(preset: BackendPreset) -> Option<&'static str>` — canonical role id (`Gemini` → `"agy"`, `ClaudeAdapter` → `"claude"`, `None` for `Custom`).
- `pub fn account_family(preset: BackendPreset) -> Option<AccountBackend>`
- `pub fn cli_ids() -> Vec<&'static str>` — all backend ids followed by `"custom"`.
- `pub fn catalog_models_for(preset: BackendPreset) -> Vec<ModelInfo>`
- `pub fn merge_models(live: Vec<ModelInfo>, preset: BackendPreset) -> Vec<ModelInfo>` — de-duped live ids, else the catalog.
- `pub fn reasoning_levels_for(preset: BackendPreset, model_id: Option<&str>) -> Vec<ModelInfo>`
- `pub fn default_reasoning_levels_for(preset: BackendPreset) -> Vec<ModelInfo>`

Per-backend items (all `pub`): `claude::{CLAUDE_ID, CLAUDE_CLI_EXAMPLES, CLAUDE_FULL_REASONING_LEVELS, CLAUDE_LEGACY_REASONING_LEVELS, CLAUDE_MODELS, claude_reasoning_levels_for_model, ClaudeBackend, ClaudeAdapterBackend, CLAUDE_BACKEND, CLAUDE_ADAPTER_BACKEND}`; `gemini::{AGY_ID, AGY_CLI_EXAMPLES, GEMINI_XHIGH_REASONING_LEVELS, GEMINI_STANDARD_REASONING_LEVELS, GEMINI_MODELS, gemini_reasoning_levels_for_model, AgyBackend, GeminiBackend, AGY_BACKEND, GEMINI_BACKEND}`; `opencode::{OPENCODE_REASONING_LEVELS, OPENCODE_MODELS, OpenCodeBackend, OPENCODE_BACKEND}`; `codex::{CODEX_ID, CODEX_CLI_EXAMPLES, CODEX_DEFAULT_MODEL = "gpt-6.3-astra", CODEX_DEFAULT_EFFORT = "medium", CODEX_REASONING_LEVELS, CODEX_MODELS, CodexBackend, CODEX_BACKEND}`.

### backends::selection
- `pub fn settings_role_id(raw: &str) -> Option<&'static str>` — normalizes a role/subagent backend token.
- `pub fn cap_id(raw: &str) -> &'static str` — normalizes a backend name to a session cap key (`"custom"` fallback).
- `pub fn cap_ids() -> Vec<&'static str>` — `["claude", "opencode", "agy", "custom", "codex"]`.
- `pub fn agent_help_ids() -> Vec<&'static str>` — `["agy", "claude", "claude-adapter", "opencode", "codex", "gemini", "custom"]`.
- `pub fn settings_ids() -> Vec<&'static str>` — `"auto"` followed by `auto_backends()`.
- `pub fn settings_levels() -> Vec<&'static str>` — `["auto", "low", "medium", "high", "xhigh", "max"]`.
- `pub fn telegram_account_family(raw: &str) -> Option<AccountBackend>`
- `pub fn remote_account_families() -> Vec<AccountBackend>` — families without local-only device login (`Claude`, `Agy`).
- `pub const EXTERNAL_CLI_EXAMPLES: &str` — `` "`agy -p`, `claude -p`, `codex -p`, `codex exec`" ``.

### backends::preferences
- `pub fn role_default(role: &str, preset: BackendPreset) -> Option<(&'static str, &'static str)>`
- `pub fn advisor_default(preset: BackendPreset) -> (Option<&'static str>, Option<&'static str>)`
- `pub fn fallback_fragments(role: &str, preset: BackendPreset) -> &'static [(&'static str, Option<&'static str>)]`

## acp (`crate::acp`)

`pub use types::{TokenUsage, UsageStats};`

### acp::types
```rust
pub struct PermissionOption { pub option_id: String, pub name: String, pub kind: String } // camelCase
pub struct ModelInfo { pub id: String, pub name: String, pub description: Option<String> }
pub struct SessionModels {
    pub has_config_options: bool,
    pub config_id: Option<String>,
    pub current_model: Option<String>,
    pub available: Vec<ModelInfo>,
    pub reasoning_config_id: Option<String>,
    pub current_reasoning: Option<String>,
    pub available_reasoning: Vec<ModelInfo>,
}
```
`impl SessionModels { pub fn apply_update(&mut self, updated: SessionModels, merged_available: Option<Vec<ModelInfo>>) }`

```rust
pub enum SessionUpdateEvent {
    AgentMessageChunk(String),
    AgentThoughtChunk(String),
    ToolCall { id: String, title: String, kind: Option<String>, status: String },
    ToolCallUpdate { id: String, title: Option<String>, status: Option<String>, output: Option<String> },
    Plan(String),
    ConfigOptionsUpdated(SessionModels),
    Unknown(String),
}
```
- `pub fn parse_session_update(params: &Value) -> SessionUpdateEvent`
- `pub fn parse_session_models(val: &Value) -> SessionModels`
- `pub fn codex_harness_mcp_call<'a>(raw_input: &'a Value, meta: &Value) -> Option<(&'static str, &'a Value)>`
- `pub fn is_harness_mcp_tool(title: &str, raw_input: &Value, meta: &Value) -> Option<&'static str>`
- `pub fn initialize_params_for(allow_agent_tools: bool) -> Value`
- `pub fn initialize_params() -> Value`
- `pub fn strict_session_meta() -> Value` — `{"claudeCode":{"options":{"tools":["ToolSearch"]}}}`.
- `pub const CLIENT_SESSION_META_ALLOWED_KEYS: &[&str] = &[]`
- `pub fn sanitize_client_session_meta(params: &mut serde_json::Map<String, Value>, allow_agent_tools: bool)`
- `pub fn new_session_params(cwd: &str, mcp_servers: Vec<Value>) -> Value`
- `pub fn new_session_params_with_meta(cwd: &str, mcp_servers: Vec<Value>, meta: Option<Value>) -> Value`
- `pub fn load_session_params(session_id: &str, cwd: &str, mcp_servers: Vec<Value>) -> Value`
- `pub fn load_session_params_with_meta(session_id: &str, cwd: &str, mcp_servers: Vec<Value>, meta: Option<Value>) -> Value`
- `pub fn agent_supports_load_session(init_result: &Value) -> bool`
- `pub fn agent_supports_fork_session(init_result: &Value) -> bool`
- `pub fn fork_session_params(session_id: &str, cwd: &str, mcp_servers: Vec<Value>, meta: Option<Value>) -> Value`
- `pub fn mcp_server_stdio(name: &str, command: &str, args: Vec<String>) -> Value`
- `pub fn prompt_params(session_id: &str, text: &str) -> Value`
- `pub fn set_config_option_params(session_id: &str, config_id: &str, value: &str) -> Value`
- `pub fn set_mode_params(session_id: &str, mode_id: &str) -> Value`
- `pub fn set_model_params(session_id: &str, model_id: &str) -> Value`

```rust
pub struct SessionModes { pub current: Option<String>, pub available: Vec<ModelInfo> }
impl SessionModes { pub fn has(&self, id: &str) -> bool }
pub fn parse_session_modes(val: &Value) -> SessionModes

pub struct TokenUsage { pub input: u64, pub output: u64, pub cached_read: u64, pub cached_write: u64, pub thought: u64 }
impl TokenUsage {
    pub fn add(&mut self, other: &TokenUsage);
    pub fn since(&self, earlier: &TokenUsage) -> TokenUsage;
    pub fn cache_hit_pct(&self) -> Option<f64>;
    pub fn is_zero(&self) -> bool;
}
pub fn parse_prompt_usage(result: &Value) -> Option<TokenUsage>

pub struct UsageUpdate { pub used: Option<u64>, pub size: Option<u64>, pub cost_usd: Option<f64> }
pub fn parse_usage_update(params: &Value) -> Option<UsageUpdate>
pub fn fmt_tokens(n: u64) -> String

pub struct UsageStats {
    pub turns: u64,
    pub total: TokenUsage,
    pub last_turn: Option<TokenUsage>,
    pub context_used: Option<u64>,
    pub context_size: Option<u64>,
    pub cost_usd: Option<f64>,
}
impl UsageStats {
    pub fn record_turn(&mut self, u: TokenUsage);
    pub fn record_usage_update(&mut self, used: Option<u64>, size: Option<u64>, cost_usd: Option<f64>);
    pub fn has_data(&self) -> bool;
    pub fn cache_hit_pct(&self) -> Option<f64>;
    pub fn status_fragment(&self) -> String;
    pub fn report_lines(&self) -> Vec<String>;
}
```

### acp::callbacks
```rust
pub enum PermissionDecision { SelectOption(String), AllowAlways(String), Reject }

pub struct PendingPermission {
    pub title: String,
    pub kind: Option<String>,
    pub summary: String,
    pub options: Vec<PermissionOption>,
    pub input: Value,
    pub reply: tokio::sync::oneshot::Sender<PermissionDecision>,
}

pub enum HarnessEvent {
    AgentChunk(String),
    ThoughtChunk(String),
    ToolCall { id: String, title: String, status: String },
    ToolUpdate { id: String, title: Option<String>, status: Option<String>, output: Option<String> },
    BlockedBuiltinTool { title: String },
    HarnessToolExecuted { name: String, summary: String, is_error: bool },
    PermissionPrompt(PendingPermission),
    Status(String),
    Error(String),
}
pub const PLAN_MODE_DENIAL: &str;

pub struct CallbackHandler { /* private */ }
impl CallbackHandler {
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
    ) -> Self;
    pub fn with_account(self, account: Option<String>) -> Self;
    pub fn account_handle(&self) -> Arc<std::sync::Mutex<Option<String>>>;
    pub fn with_usage_stats(mut self, usage: Arc<std::sync::Mutex<UsageStats>>) -> Self;
    pub fn with_remote_target(mut self, target: Option<RemoteSubagentTarget>) -> Self;
    pub fn with_advisor_policy(mut self, policy: Option<AdvisorPolicy>) -> Self;
    pub fn with_allowed_tools(mut self, tools: Option<Vec<String>>) -> Self;
    pub fn with_extra_tools(mut self, tools: &[&'static str]) -> Self;
    pub fn with_inbox(self, inbox: Option<Arc<AgentInbox>>) -> Self;
    pub fn has_inbox(&self) -> bool;
    pub fn inbox(&self) -> Option<Arc<AgentInbox>>;
    pub fn deliver_session_inbox_message(&self, mode: FleetSteerMode, from: &str, text: &str)
        -> anyhow::Result<(u64, usize, FleetSteerMode)>; // (message id, queue length, effective mode)
    pub fn with_tg_reply(mut self, sink: Option<Arc<dyn TgReplySink>>) -> Self;
    pub fn has_tg_reply(&self) -> bool;
    pub fn with_knowledge(mut self, sink: Option<Arc<dyn KnowledgeSink>>) -> Self;
    pub fn has_knowledge(&self) -> bool;
    pub fn with_bug_report(mut self, sink: Option<Arc<dyn BugSink>>) -> Self;
    pub fn has_bug_report(&self) -> bool;
    pub fn set_skill_index(&self, index: Arc<SkillIndex>);
    pub fn skills_read(&self) -> Vec<String>;
    pub fn with_escalation_context(mut self, context: Option<EscalationContext>) -> Self;
    pub fn guard(&self) -> &WorkspaceGuard;
    pub async fn close_browser(&self);
    pub fn set_escalation(&self, binding: EscalationBinding);
    pub fn set_design_capture(&self, capture: Option<Arc<DesignCapture>>);
    pub fn advisor_runtime(&self) -> Option<Arc<AdvisorRuntime>>;
    pub fn set_broker_task(&self, id: u64);
    pub fn set_suppress_replay(&self, suppress: bool);
    pub async fn handle_harness_tool_call(&self, params: &Value) -> Result<Value, (i64, String)>;
}
pub fn spawn_dispatcher(
    handler: Arc<CallbackHandler>,
    req_rx: mpsc::UnboundedReceiver<IncomingRequest>,
    notif_rx: mpsc::UnboundedReceiver<IncomingNotification>,
) -> Vec<JoinHandle<()>>;
pub type LocalBridgeFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = anyhow::Result<(String, JoinHandle<()>)>> + Send>,
>;
pub fn spawn_local_mcp_bridge(handler: Arc<CallbackHandler>) -> LocalBridgeFuture;
pub fn is_skill_file_path(path: &Path, workspace_root: &Path) -> bool;
pub fn event_to_json(ev: &HarnessEvent) -> Option<Value>;
```
`CallbackHandler` is `Send + Sync` behind `Arc`. It emits `HarnessEvent`; permission prompts are only issued when `interactive` is true. With an inbox attached it offers the opt-in `inbox` tool, appends pending `Steer` messages as a `<queued_messages>` block to non-`inbox` tool results, and drains unread messages into turn-end follow-ups (upstream interrupt delivery cancels the running prompt via the session).

### acp::process
`pub struct AcpProcess` — opaque public handle (all fields/methods `pub(crate)`), used behind `Arc` by the pool. Not suitable for external construction.

### acp
```rust
pub const STRICT_TOOLS_DIRECTIVE: &str;
pub fn strict_tools_directive(allowed_tools: Option<&[String]>) -> std::borrow::Cow<'static, str>;
pub fn strict_tools_directive_with_extras(allowed_tools: Option<&[String]>, extra_tools: &[&str]) -> std::borrow::Cow<'static, str>;
pub fn remote_workspace_notice(client_ws: &str, allowed_tools: Option<&[String]>, extra_tools: &[&str]) -> String;
pub const INTERACTIVE_PROGRESS_DIRECTIVE: &str;
pub fn progress_directive(interactive: bool, allow_agent_tools: bool, now_plan: bool, is_fork: bool) -> Option<&'static str>;
pub const PLAN_MODE_DIRECTIVE: &str;
pub const PLAN_MODE_ENDED_NOTE: &str;
pub fn plan_prompt_prefix(was_plan: bool, now_plan: bool) -> &'static str;
pub fn codex_mode_for(permission: PermissionMode) -> &'static str;
pub fn native_mode_target(modes: &SessionModes, entering: bool, saved_prev: Option<&str>) -> Option<String>;
pub fn is_transient_remote_busy_error(err: &anyhow::Error) -> bool;

pub struct AcpSession { /* private */ }
```
Constructors (all `async`, return `anyhow::Result<Self>` where not noted):
- `connect_local(config: &HarnessConfig, guard: WorkspaceGuard, events: mpsc::UnboundedSender<HarnessEvent>, interactive: bool)`
- `connect_local_with_env(..., extra_env: &[(String, String)])`
- `connect_local_with_advisor(..., extra_env: &[(String, String)], advisor: Option<AdvisorPolicy>)`
- `connect_pooled(config: &HarnessConfig, guard: WorkspaceGuard, events: mpsc::UnboundedSender<HarnessEvent>, extra_env: &[(String, String)], advisor: Option<AdvisorPolicy>, primer: Option<&Primer>)` — Codex deliberately bypasses pooling.
- `connect_remote(server_addr: &str, token: Option<String>, backend_override: Option<BackendPreset>, config: &HarnessConfig, guard: WorkspaceGuard, events: mpsc::UnboundedSender<HarnessEvent>, interactive: bool)`
- `connect_remote_with_tls(server_addr, token, tls: Option<TlsClientOptions>, backend_override, config, guard, events, interactive)`
- `connect_remote_with_depth(server_addr, token, backend_override, config, guard, events, interactive, subagent_depth: usize)`
- `connect_remote_target(target: &RemoteSubagentTarget, backend_override, config, guard, events, interactive, subagent_depth)`

Public methods:
```rust
pub fn session_id(&self) -> &str;
pub fn agent_name(&self) -> &str;
pub fn backend(&self) -> BackendPreset;
pub fn backend_preset(&self) -> BackendPreset;
pub fn backend_id(&self) -> &'static str;
pub fn permission_mode(&self) -> Arc<RwLock<PermissionMode>>;
pub fn models(&self) -> Arc<RwLock<SessionModels>>;
pub fn allow_agent_tools(&self) -> bool;
pub fn allowed_tools(&self) -> Option<&[String]>;
pub fn restored_entries(&self) -> &[HistoryEntry];
pub fn resumed_mode(&self) -> Option<&'static str>;
pub fn model_selection_error(&self) -> Option<&str>;
pub fn model_fallback_note(&self) -> Option<&str>;
pub fn reasoning_selection_error(&self) -> Option<&str>;
pub fn account(&self) -> Option<String>;
pub fn history_store(&self) -> &HistoryStore;
pub fn usage_stats(&self) -> UsageStats;
pub fn has_prior_turns(&self) -> bool;
pub fn set_primer(&self, block: String);
pub fn set_skill_index(&self, index: Arc<SkillIndex>, block: String);
pub fn has_skill_read(&self) -> bool;
pub fn has_tg_reply(&self) -> bool;
pub fn has_knowledge(&self) -> bool;
pub fn has_bug_report(&self) -> bool;
pub fn has_inbox(&self) -> bool;
pub fn inbox(&self) -> Option<Arc<AgentInbox>>;
pub fn set_auto_drain_inbox(&self, enabled: bool);
pub fn enable_inbox_interrupt(&self);
pub fn disable_inbox_interrupt(&self);
pub fn clear_session_inbox(&self);
pub fn handler_weak(&self) -> std::sync::Weak<CallbackHandler>;
pub fn skills_read(&self) -> Vec<String>;
pub fn forked(&self) -> bool;
pub fn set_broker_task(&self, id: u64);
pub fn guard(&self) -> &WorkspaceGuard;
pub fn set_escalation(&self, binding: EscalationBinding);
pub fn set_design_capture(&self, capture: Option<Arc<DesignCapture>>);
pub fn mark_subagent(&self);
pub async fn close_browser(&self);
pub fn park(&mut self);
pub fn unpark(&mut self) -> bool;
pub fn discard_process(&self);
pub async fn set_pending_replay_context(&self, replay: String);
pub async fn record_system_note(&self, text: &str);
pub async fn set_model(&self, model_id: &str) -> Result<String>;
pub async fn set_reasoning(&self, level: &str) -> Result<String>;
pub async fn prompt(&self, text: &str) -> Result<String>;
pub async fn prompt_with_blocks(&self, text: &str, blocks: Vec<Value>) -> Result<String>;
pub async fn run_agent_command(&self, command: &str) -> Result<String>;
pub async fn cancel(&self) -> Result<()>;
pub async fn shutdown_advisor(&self);
pub async fn shutdown(&mut self);
```
A remote-target session whose guard is confined never offers `scope_request`.

`prompt_with_blocks` runs up to 8 automatic continuation turns after the main prompt when unread inbox messages remain (`set_auto_drain_inbox(false)` disables); multiple messages are merged with `[queued i/n from=...]` headers. Attached inboxes enable the `inbox` tool and mid-turn steer injection; `inbox()` returns the shared `AgentInbox`.

Outside delivery to a top-level session (no broker task) is off until `enable_inbox_interrupt`; until then, and after `disable_inbox_interrupt` (also done by `park`) or `clear_session_inbox` (which detaches the inbox too), `CallbackHandler::deliver_session_inbox_message` fails. `handler_weak` lets another task call it while a prompt is running. `FleetSteerMode` (`harness_core::fleet::proto`) `Queue` and `Steer` enqueue that kind; `Interrupt` puts a steer at the front and cancels the running turn, or reports `Steer` when no turn can be interrupted.

## mcp (`crate::mcp`)

Implementation: JSON-RPC 2.0 over NDJSON, protocol `2024-11-05`.

```rust
pub struct McpConfig { pub tools: Option<Vec<String>>, pub tg_reply: Option<Arc<dyn TgReplySink>>, pub knowledge: Option<Arc<dyn KnowledgeSink>>, pub bug_report: Option<Arc<dyn BugSink>>, pub inbox: Option<Arc<AgentInbox>> } // Default
pub async fn handle_mcp_request(guard: &WorkspaceGuard, msg: &Value) -> Option<Value>;
pub async fn handle_mcp_request_with_config(guard: &WorkspaceGuard, config: &McpConfig, msg: &Value) -> Option<Value>;
pub fn select_tool_schemas(names: &[String]) -> anyhow::Result<Vec<Value>>;
pub async fn run_mcp_stdio_server(guard: WorkspaceGuard, tools: Option<Vec<String>>) -> anyhow::Result<()>;
pub async fn run_mcp_stdio_server_with_config(guard: WorkspaceGuard, config: McpConfig) -> anyhow::Result<()>;
pub async fn run_mcp_proxy_stdio(bridge_addr: &str) -> anyhow::Result<()>;
pub async fn run_mcp_proxy_stdio_with_tools(bridge_addr: &str, tools: Option<Vec<String>>) -> anyhow::Result<()>;
pub async fn run_mcp_proxy_stdio_with_schemas(bridge_addr: &str, schemas: Vec<Value>, initial_auth_line: Option<String>) -> anyhow::Result<()>;
```
- `telegram_reply`, `knowledge`, `bug_report` and `inbox` are served and callable only when the matching `McpConfig` field is set.
- Methods: `initialize`, `ping`, `tools/list`, `tools/call`; notifications (no `id`, or `notifications/initialized`) return `None`.
- `select_tool_schemas` errors on unknown/empty names; `--tools` accepts only `HARNESS_TOOL_NAMES`.
- Diagnostics never go to stdout. Proxy forwards `tools/call` via `BridgeToolCall` (`harness/tool_call`) and builds replies with `rpc_result`/`rpc_error`; unsupported bridge methods return `-32601`.

## oneshot (`crate::oneshot`)

```rust
pub struct CaptureSpec { pub tool: DesignTool, pub call_id: String }
pub struct OneshotRequest {
    pub prompt: String,
    pub targets: Vec<TargetSpec>,
    pub reasoning: Option<String>,
    pub timeout: Option<Duration>,
    pub toolset: Option<Toolset>,
    pub plan_mode: bool,
    pub capture: Option<CaptureSpec>,
    pub attachments: Vec<Value>,
    pub allow_agent_tools: bool,
}
impl OneshotRequest { pub fn new(prompt: impl Into<String>, targets: Vec<TargetSpec>) -> Self } // tool-less, plan mode

pub enum FailureKind { Timeout, Unavailable, BackendCrash, Quota, EmptyResponse }
pub struct AttemptFailure { pub target: String, pub kind: FailureKind, pub detail: String }
pub struct OneshotOutput {
    pub text: String,
    pub payload: Option<Value>,
    pub invalid_output: Option<String>,
    pub effective_target: String,
    pub stop_reason: String,
    pub usage: TokenUsage,
    pub cost_usd: Option<f64>,
    pub account: Option<String>,
    pub failures: Vec<AttemptFailure>,
}
pub struct OneshotError { pub failures: Vec<AttemptFailure> } // Display + std::error::Error

pub fn in_band_quota_warning(backend: BackendPreset, answer: &str) -> Option<&str>;
pub async fn run(guard: &WorkspaceGuard, request: &OneshotRequest) -> Result<OneshotOutput, OneshotError>;
pub async fn run_with_events(
    guard: &WorkspaceGuard,
    request: &OneshotRequest,
    observer: &mut (dyn FnMut(&HarnessEvent) + Send),
) -> Result<OneshotOutput, OneshotError>;
```
`run_with_events` rejects permission prompts and announces each fallback as `Status`. Targets are tried in order.

## primer (`crate::primer`)

```rust
pub const PRIMER_REL_PATH: &str = ".mini_harness/primer.md";
pub struct Primer { pub text: String, pub hash: String, pub regenerated: bool }
pub fn has_sources(root: &Path) -> bool;
pub fn primer_path(root: &Path) -> PathBuf;
pub fn ensure(root: &Path, force: bool) -> Result<Primer>;
pub fn for_prompt(root: &Path, enabled: bool) -> Option<Primer>; // non-fatal optimization
pub fn prompt_block(primer: &Primer) -> String;
pub fn command(root: &Path, arg: &str) -> Result<String>; // /primer [refresh|show|off|on]
```
`ensure` canonicalizes the root and refuses a symlinked `.mini_harness`/`primer.md`. Limits: depth 3, 400 layout entries, 8 KiB/file, 32 KiB total.

## settings (`crate::settings`)

### HarnessSettings
`#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]`; all fields `pub`, most `#[serde(default)]`:
`compact_backend`, `compact_model`, `compact_reasoning`, `compact_timeout_secs`, `compact_stale_ttl_secs` (`Option<u64>`); `native_compact: bool`; `default_backend`, `default_model`, `default_reasoning`, `advisor_backend`, `advisor_model`, `advisor_reasoning`, `subagent_default_backend` (`Option<String>`); `subagent_roles: BTreeMap<String, BTreeMap<String, RoleModel>>`; `role_candidates: BTreeMap<String, Vec<String>>`; `subagent_session_ttl_secs`, `subagent_stagger`, `subagent_root_cwd`, `subagent_max_timeout_ms`, `backend_switch_replay`, `replay_resume_chars`, `replay_subagent_chars`, `replay_budget_tokens`, `subagent_idle_ttl_secs`, `subagent_max_pool_size`, `subagent_max_sessions_served`, `primer_enabled` (`Option<…>`); `subagent_session_caps: BTreeMap<String, usize>`; `rtk_condense: bool`; `custom_backends: BTreeMap<String, CustomBackendSpec>`; `skills_repo: RepoSkillsMode`; `trusted_skill_dirs: BTreeMap<String, String>`; `account_strategy: AccountStrategy`; `account_isolation: AccountIsolationMode`; `cache_robin: CacheRobinSettings`.

Getters: `role_model(&self, role, backend) -> Option<RoleModel>`; `compact_stale_ttl_secs() -> u64`; `session_ttl_secs() -> u64`; `idle_ttl_secs() -> u64`; `max_pool_size() -> usize`; `max_sessions_served() -> u32`; `session_cap(&self, backend: &str) -> usize`; `primer_enabled() -> bool`; `stagger_enabled() -> bool`; `root_cwd_enabled() -> bool`; `max_timeout_ms() -> u64`; `backend_switch_replay_enabled() -> bool`; `replay_resume_chars() -> usize`; `replay_subagent_chars() -> usize`.

### Other types
```rust
pub enum RepoSkillsMode { Ask, On, Off } // Default = Ask; lowercase serde
pub struct CustomBackendSpec { pub cmd: String, pub args: Vec<String> }
impl CustomBackendSpec { pub fn command_line(&self) -> String }
pub struct TargetSpec { pub backend: BackendPreset, pub model: Option<String>, pub custom_name: Option<String>, pub custom_cmd: Option<String>, pub account: Option<String> }
impl TargetSpec { pub fn label(&self) -> String }
pub struct RoleModel { pub model: String, pub reasoning: Option<String> }
```

### Constants
`CONFIG_DIR_ENV = "MINI_HARNESS_CONFIG_DIR"`, `STATE_DIR_ENV = "MINI_HARNESS_STATE_DIR"`, `DEFAULT_COMPACT_MAX_CHARS = 60_000`, `DEFAULT_COMPACT_TIMEOUT_SECS = 120`, `MAIN_ROLE = "main"`, `SUBAGENT_ROLES = ["coder","designer","fast","advisor","research","custom"]`, `CONFIGURABLE_ROLE_CANDIDATES = ["main","coder","designer","fast","advisor","research"]`, `pub static ROLE_BACKENDS: LazyLock<Vec<&'static str>>` (primary backends: `["agy","claude","opencode","codex"]`), `DEFAULT_SUBAGENT_SESSION_TTL_SECS = 300`, `DEFAULT_SUBAGENT_MAX_TIMEOUT_MS = 3_600_000`, `DEFAULT_SUBAGENT_MAX_POOL_SIZE = 8`, `DEFAULT_SUBAGENT_MAX_SESSIONS_SERVED = 32`, `pub static SESSION_CAP_BACKENDS: LazyLock<Vec<&'static str>>` (`cap_ids()`: `["claude","opencode","agy","custom","codex"]`), `DEFAULT_REPLAY_RESUME_CHARS = 12_000`, `DEFAULT_REPLAY_SUBAGENT_CHARS = 12_000`, `REPLAY_CHARS_PER_TOKEN = 4`.

### Functions
- `pub fn session_cap_backend(backend: &str) -> &'static str` — normalizes aliases to cap keys.
- `pub fn advisor_defaults(backend: BackendPreset) -> (Option<String>, Option<String>)`
- `pub fn default_role_model(role: &str, backend: &str) -> Option<RoleModel>`
- `pub fn parse_target_spec(spec: &str, custom_backends: &BTreeMap<String, CustomBackendSpec>) -> Result<TargetSpec>` — `<backend>[@<account>]/<model>` or `custom:<name>[/<model>]`.
- `pub fn format_roles_setting(settings: &HarnessSettings) -> Vec<String>`
- `pub fn format_roles_setting_with_loaded(settings: &HarnessSettings, loaded: &LoadedRoleCandidates) -> Vec<String>`
- `pub fn apply_role_command(settings: &mut HarnessSettings, args: &str) -> Result<String>`
- `pub fn apply_subagent_setting(settings: &mut HarnessSettings, args: &str) -> Result<String>`
- `pub fn format_subagent_settings(settings: &HarnessSettings) -> Vec<String>`
- `pub fn format_replay_settings(settings: &HarnessSettings) -> Vec<String>`
- `pub fn apply_replay_setting(settings: &mut HarnessSettings, args: &str) -> Result<String>`
- Paths/persistence: `default_settings_path() -> PathBuf` (via `paths::resolve_app_dir(..., &[".config"])`); `load_settings_from(&Path) -> HarnessSettings`; `load_settings() -> HarnessSettings`; `save_settings_to(&Path, &HarnessSettings) -> Result<()>`; `save_settings(&HarnessSettings) -> Result<PathBuf>`.
- Account strategy: `parse_account_strategy(&str) -> Result<AccountStrategy>`; `format_account_strategy(AccountStrategy) -> &'static str`; `apply_account_strategy_setting(&mut HarnessSettings, &str) -> Result<String>`; `save_account_strategy_to(&Path, &str) -> Result<AccountStrategy>` (preserves unknown keys).
- Models/compact: `parse_model_spec(&str) -> (Option<String>, Option<String>)`; `format_compact_model_setting(&HarnessSettings) -> String`; `format_advisor_model_setting(&HarnessSettings) -> String`; `apply_compact_setting(&mut HarnessSettings, &str) -> Result<String>`; `use_native_compact(&HarnessSettings, BackendPreset) -> bool`; `compact_timeout(&HarnessSettings) -> Duration`; `format_transcript_for_compact(turns: &[(String, String)], max_chars: usize) -> String`; `build_compact_prompt(transcript: &str, focus: Option<&str>) -> String`; `format_compacted_replay_context(summary: &str) -> String`.
- REPL history: `default_repl_history_path() -> PathBuf` (via `paths::resolve_app_dir(..., &[".local", "state"])`); `load_repl_history_from(&Path, usize) -> Vec<String>`; `load_repl_history(usize) -> Vec<String>`; `save_repl_history_to(&Path, &[String], usize) -> Result<()>`; `save_repl_history(&[String], usize) -> Result<()>`.

### settings::account_isolation
```rust
pub enum AccountIsolationMode { Dotfiles, Strict } // Default = Dotfiles
pub use crate::accounts::ConfigMountKind;
pub fn account_isolation_from(path: &Path) -> anyhow::Result<AccountIsolationMode>;
pub fn isolation_prefix(
    mode: AccountIsolationMode, target: Option<ConfigMountKind>, root: &Path,
    home: Option<&Path>, user_home: Option<&Path>, has_accounts: bool, bwrap: bool,
) -> anyhow::Result<Option<Vec<String>>>;
```
`isolation_prefix` returns a bwrap argv prefix (without trailing `--`/program) or `None` for direct launch; fails closed if a wrapped row needs bwrap or paths.

### settings::role_candidates
```rust
pub enum RoleCandidatesSource { MainAgentJson(PathBuf), SettingsJson, Default } // labels
pub struct LoadedRoleCandidates { pub map: BTreeMap<String, Vec<String>>, pub source: RoleCandidatesSource, pub warning: Option<String> }
impl LoadedRoleCandidates {
    pub fn for_role(&self, role: &str) -> Option<&[String]>;
    pub fn should_suggest_migration(&self, settings: &HarnessSettings) -> bool;
}
pub fn is_configurable_role_candidate(role: &str) -> bool;
pub fn parse_role_candidate_for(role: &str, raw: &str) -> Result<RoleCandidate>; // shared write-path validator
pub fn user_role_candidates(loaded: &LoadedRoleCandidates) -> Vec<RoleCandidate>;
pub fn default_main_candidate_for_backend(backend: BackendPreset) -> Option<String>;
pub fn default_main_candidates_for_backend(backend: BackendPreset, settings: &HarnessSettings) -> Vec<String>;
pub fn ensure_main_role_candidate_persisted(path: &Path, settings: &HarnessSettings, fallback_backend: BackendPreset) -> Result<bool>;
pub fn default_role_candidates_path() -> PathBuf;
pub fn resolve_read_role_candidates_path(explicit: Option<&Path>) -> PathBuf;
pub fn load_role_candidates_from(main_agent_path: Option<&Path>, settings: &HarnessSettings) -> LoadedRoleCandidates;
pub fn load_effective_role_candidates(settings: &HarnessSettings) -> LoadedRoleCandidates;
pub fn load_effective_role_candidates_with_override(explicit_path: Option<&Path>, settings: &HarnessSettings) -> LoadedRoleCandidates;
pub fn load_role_candidates_file_map(path: &Path) -> Result<BTreeMap<String, Vec<String>>>;
pub fn save_role_candidates_to(path: &Path, map: &BTreeMap<String, Vec<String>>) -> Result<()>;
pub fn is_role_candidate_list_subcommand(args: &str) -> bool;
pub fn apply_role_candidates_file_command(path: &Path, settings: &HarnessSettings, args: &str) -> Result<(String, bool)>;
pub fn migrate_role_candidates_to_file(settings: &HarnessSettings, target_path: &Path, force: bool) -> Result<String>;
```
Precedence: Main Agent JSON → `settings.role_candidates` → defaults; a malformed/symlinked file yields a visible `warning` and fails open.

`user` (`USER_ROLE`) is the model default of Telegram personal workspaces, not a subagent role. It takes only `claude` candidates without an account pin, has no built-in pool (unset = worker default) and no per-backend `subagent_roles` form; invalid hand-edited entries are skipped with a warning.

### settings::schema
Private module `schema`, glob re-exported (`pub use schema::*`); single source of truth for per-key metadata, surface allowlists and validation. Option lists come from `backends::selection::{settings_ids, settings_levels}`.
```rust
pub enum SettingSurface { Cli, Neovim, Telegram, AdminApi }
pub enum SettingApplies { Live, NextSession, Restart } // snake_case serde
pub enum SettingKind { Bool, Enum { options: &'static [&'static str] }, Int { min: i64, max: i64, step: i64 }, Str { max_len: usize }, Structured } // tag="kind"
pub enum SettingDefault { Bool(bool), Int(u64), Str(&'static str), Unset } // untagged
pub enum ResetBehavior { RemoveKey, SetDefault }
pub struct SettingDescriptor { pub key, pub section, pub label, pub help: &'static str, pub kind: SettingKind, pub default: SettingDefault, pub reset: ResetBehavior, pub editable_surfaces: &'static [SettingSurface], pub human_only: bool, pub applies: SettingApplies, pub unset_sentinel: Option<&'static str>, pub ui_step_only: bool }
impl SettingDescriptor { pub fn supports(&self, s: SettingSurface) -> bool; pub fn ui_field_spec(&self) -> Option<UiFieldSpec>; pub fn is_reset_token(raw: &str) -> bool /* default|reset|clear */ }
pub struct UiFieldSpec { pub key, pub section, pub label, pub help: &'static str, pub kind: SettingKind, pub default: SettingDefault, pub applies: SettingApplies, pub read_only: bool } // Serialize; the 8-field Neovim wire row
pub enum SettingValidationError { Denied(String), Invalid(String) } // Display + Error
pub static SETTINGS_DESCRIPTORS: LazyLock<Vec<SettingDescriptor>>; // all HarnessSettings keys + UI-only `show_thoughts`
pub const MAX_MODEL_LEN: usize = 128; pub const MAX_COMPACT_STALE_TTL_SECS: i64 = 604_800; pub const COMPACT_STALE_TTL_STEP_SECS: i64 = 300;
pub fn setting_descriptors() -> &'static [SettingDescriptor];
pub fn setting_descriptor(key: &str) -> Option<&'static SettingDescriptor>;
pub fn descriptors_for_surface(surface: SettingSurface) -> Vec<&'static SettingDescriptor>; // table order
pub fn neovim_ui_schema() -> &'static [UiFieldSpec]; // Neovim-visible, non-Structured keys
pub fn neovim_field_spec(key: &str) -> Option<&'static UiFieldSpec>;
pub fn validate_ui_field_value(spec: &UiFieldSpec, value: &Value) -> Result<Option<Value>, SettingValidationError>;
pub fn validate_json_value(desc: &SettingDescriptor, surface: SettingSurface, value: &Value) -> Result<Option<Value>, SettingValidationError>;
pub fn parse_text_value(desc: &SettingDescriptor, surface: SettingSurface, raw: &str) -> Result<Option<Value>, SettingValidationError>;
pub fn effective_json_value(desc: &SettingDescriptor, settings: &HarnessSettings, show_thoughts: bool) -> Option<Value>;
pub fn patch_json_setting_in_file(path: &Path, desc: &SettingDescriptor, surface: SettingSurface, patch: Option<Value>) -> Result<HarnessSettings>;
```
- `Ok(None)` from validators means *remove the key* (restore the default): JSON `null`, a descriptor `unset_sentinel` (`auto`/`""`), or on the Neovim surface the enum value `auto`. Unsupported surface or `Structured` kind → `Denied`; type/range/step/length errors → `Invalid`. `Str` rejects whitespace/control characters. `ui_step_only` skips the step check on Cli/Telegram. `AdminApi` accepts only `compact_stale_ttl_secs` (`null`/`"default"`/non-negative int) and `subagent_default_backend` (`settings_ids()` or `default`).
- `parse_text_value` (CLI/Telegram text) maps reset tokens to `Ok(None)`, bools from `on|off|true|false|yes|no|1|0`, and lower-cases enums.
- `effective_json_value` returns the display value with strings passed through `redact_secrets`; `Structured`/operator-only keys give `None`.
- `patch_json_setting_in_file` validates, patches one key in the on-disk JSON object (unknown keys preserved; corrupt/non-object file rejected untouched), re-checks via `HarnessSettings` deserialization and writes atomically via `harness_core::private_file` (`create_private_dir_all` + `write_private_atomic` with `RenameMode::KeepOpen`, `0600`).
- Surfaces: `human_only` keys (`account_strategy`, `skills_repo`, `custom_backends`, `trusted_skill_dirs`, `account_isolation`, `cache_robin`) are never agent-editable; `custom_backends`, `trusted_skill_dirs`, `account_isolation`, `cache_robin` and `role_candidates` have no editable surface. Telegram/Neovim edit `default_{backend,model,reasoning}`, `account_strategy`, `rtk_condense`, `native_compact`, `backend_switch_replay`, `primer_enabled`, `compact_stale_ttl_secs`, `skills_repo` (Neovim also `show_thoughts`; `skills_repo` is not CLI-editable); `subagent_default_backend` is CLI/Telegram/AdminApi; CLI additionally the compact/advisor/subagent/replay numeric keys.

## accounts (`crate::accounts`)

Re-exports `pub use {family::*, isolation::*, launch::*, router::*, usage::*, weight::*};`.

### accounts (mod)
```rust
pub const DEFAULT_PRIORITY: i32 = 100;
pub const PRIORITY_RANGE: std::ops::RangeInclusive<i32> = 0..=9999;
pub fn validate_priority(priority: i32) -> anyhow::Result<()>;
pub fn validate_name(name: &str) -> anyhow::Result<()>;

pub enum AccountBackend { Claude, Agy, Chatgpt } // lowercase serde, ValueEnum; defined in `family.rs`
impl AccountBackend {
    pub fn from_preset(preset: BackendPreset) -> Option<Self>;
    pub fn label(self) -> &'static str;
    pub fn as_db_str(self) -> &'static str;
    pub fn from_db_str(raw: &str) -> Option<Self>;
    pub fn quota_max_age(self) -> std::time::Duration;
    pub fn requires_local_device_login(self) -> bool;
}

pub struct Account { pub name: String, pub backend: AccountBackend, pub tags: BTreeSet<String>, pub enabled: bool, pub created_at: u64, pub priority: i32 }
pub struct AccountSummary { pub name: String, pub backend: AccountBackend, pub tags: BTreeSet<String>, pub enabled: bool, pub cooldown_until: Option<u64>, pub priority: i32 }
pub struct AffinityEntry { pub account: String, pub last_used_at: u64 }

pub struct AccountStore { /* root: PathBuf */ }
impl AccountStore {
    pub fn open_default() -> anyhow::Result<Self>;
    pub fn open_for_runtime() -> anyhow::Result<Self>;
    pub fn open(root: PathBuf) -> Self;
    pub fn root(&self) -> &Path;
    pub fn home(&self, name: &str) -> PathBuf;
    pub fn list(&self) -> anyhow::Result<Vec<Account>>;
    pub fn get(&self, name: &str) -> anyhow::Result<Option<Account>>;
    pub fn add(&self, name: &str, backend: AccountBackend, tags: BTreeSet<String>) -> anyhow::Result<Account>;
    pub fn set_enabled(&self, name: &str, on: bool) -> anyhow::Result<()>;
    pub fn set_tags(&self, name: &str, tags: BTreeSet<String>) -> anyhow::Result<()>;
    pub fn set_priority(&self, name: &str, priority: i32) -> anyhow::Result<()>;
    pub fn remove(&self, name: &str) -> anyhow::Result<()>;
    pub fn summaries(&self) -> anyhow::Result<Vec<AccountSummary>>;
}
```
Errors: duplicate/unknown names, invalid priority, symlinked home, existing home. `remove` keeps session bindings. `open_for_runtime` refuses the host store under `cfg!(test)` without a task-local sandbox.

### accounts::family
Read-, plan-, and probe-only family contract (no mutation APIs). `backends::catalog::account_family` is the single source of truth for preset → family mapping.
```rust
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

pub enum ConfigMountKind {
    EnvDir { env_var: &'static str, home_subdir: Option<&'static str>, host_dotdir: &'static str },
    BindOverHostDotdir { host_dotdir: &'static str },
}
impl ConfigMountKind {
    pub const fn host_dotdir(self) -> &'static str;
    pub const fn home_subdir(self) -> Option<&'static str>;
    pub const fn env_var(self) -> Option<&'static str>;
    pub fn config_dir(self, account_home: &Path) -> PathBuf;
}

pub enum LoginMode { InteractiveExit, InteractiveReplPoll, LocalDeviceOnly }
pub struct QuotaGroupSpec { pub id: &'static str, pub display_title: &'static str, pub sample_model: &'static str, pub capacity_factor: f64 }
pub struct AccountFamilySpec {
    pub id: &'static str, pub cli_program: &'static str,
    pub login_args: &'static [&'static str], pub status_args: &'static [&'static str],
    pub login_mode: LoginMode, pub remote_login_hosts: &'static [&'static str],
    pub isolation: ConfigMountKind, pub env_remove: &'static [&'static str],
    pub quota_max_age: Duration, pub quota_groups: &'static [QuotaGroupSpec],
    pub in_band_quota_warnings: bool, pub capacity_factor: f64,
}
pub struct QuotaReadResult { pub outcome: FetchOutcome<Vec<QuotaBucket>>, pub native: Option<String> }

pub trait AccountFamily: Send + Sync {
    fn kind(&self) -> AccountBackend;
    fn spec(&self) -> &'static AccountFamilySpec;
    fn quota_group_for_model(&self, _model_hint: Option<&str>) -> Option<&'static str>; // default None
    fn parse_status(&self, success: bool, output: &str) -> CheckReport; // default { logged_in: success, detail: output }
    fn classify_health(&self, logged_in: bool, _detail: &str) -> (bool, Option<u64>); // default (logged_in, None)
    fn fetch_quota<'a>(&'a self, store: &'a AccountStore, account: &'a Account) -> BoxFuture<'a, QuotaReadResult>;
}

pub fn all_families() -> &'static [&'static dyn AccountFamily];
pub fn family_for(backend: AccountBackend) -> &'static dyn AccountFamily;
pub fn parse_account_family_id(raw: &str) -> Option<AccountBackend>;
pub fn all_named_env_remove() -> &'static [&'static str];
pub fn quota_capacity_factor(family: AccountBackend, model_hint: Option<&str>) -> f64;
```
`parse_account_family_id` / `AccountBackend::from_db_str` are strict case-sensitive ASCII matches against `spec.id` (`"claude"`, `"agy"`, `"chatgpt"`). `remote_login_hosts` is empty for `LocalDeviceOnly` and non-empty lowercase bare hostnames otherwise; `all_named_env_remove()` is the deduplicated union of `env_remove` across `all_families()`.

### accounts::router
```rust
pub type AffinityLiveMap = BTreeMap<(PathBuf, String), usize>;
pub static AFFINITY_LIVE: Mutex<AffinityLiveMap>;

pub enum ParentAccountPolicy { Auto, Parent, Spread } // Default = Auto
impl ParentAccountPolicy { pub fn parse(raw: &str) -> anyhow::Result<Self> }
pub async fn with_parent_account<F: Future>(account: Option<String>, fut: F) -> F::Output;
pub async fn with_parent_account_policy<F: Future>(policy: ParentAccountPolicy, fut: F) -> F::Output;
pub async fn with_excluded_accounts<F: Future>(exclude: Vec<String>, fut: F) -> F::Output;
pub fn current_excluded_accounts() -> Vec<String>;
pub fn current_parent_account_policy() -> ParentAccountPolicy;
pub fn current_parent_account() -> Option<String>;
pub fn affinity_live_count(store: &AccountStore, affinity_key: &str) -> usize;
pub fn in_flight_count(store: &AccountStore, account: &str) -> usize;

pub enum AccountStrategy { Failover, LeastLoaded, RoundRobin, HighestQuota, CacheRobin } // Default = CacheRobin
impl AccountStrategy { pub const fn as_str(self) -> &'static str; pub const fn uses_quota_refresh(self) -> bool; }
pub const ACCOUNT_STRATEGIES: &[&str] = ["failover","least_loaded","round_robin","highest_quota","cache_robin"];

pub struct AffinityHint { pub cwd: Option<PathBuf>, pub model: Option<String>, pub parent_account: Option<String> }
pub struct CacheRobinTuning {
    pub ttl_secs: u64, pub min_cap: usize, pub overload_factor: f64,
    pub low_quota_pct: f64, pub weighted: bool, pub urgency_alpha: f64,
    pub reference_burn_pct_per_hour: f64, pub reserve_priority: i32,
    pub parent_affinity_min_quota_pct: f64,
}
impl CacheRobinTuning {
    pub fn from_settings(s: &CacheRobinSettings) -> Self;
    pub fn effective() -> Self; // defaults under cfg!(test)
}
pub fn fnv1a64(bytes: &[u8]) -> u64;
pub fn model_class(model: Option<&str>) -> &'static str;
pub fn affinity_key(family: AccountBackend, hint: Option<&AffinityHint>) -> String;

pub struct AccountLease { /* drop decrements in-flight */ }
pub enum FamilyHealth { Ready, Cooling { reset_in_secs: u64 }, Exhausted, Disabled }
pub fn family_health(store: &AccountStore, family: AccountBackend) -> FamilyHealth;
pub fn family_health_for_model(store: &AccountStore, family: AccountBackend, model_hint: Option<&str>) -> FamilyHealth;
pub fn account_health_for_model(store: &AccountStore, family: AccountBackend, account_name: &str, model_hint: Option<&str>) -> FamilyHealth;

pub struct Selection { pub account: Option<Account>, pub lease: Option<AccountLease> }
pub fn select(store, backend, pinned: Option<&str>, resume_session: Option<&str>, strategy: AccountStrategy, exclude: &[String]) -> anyhow::Result<Selection>;
pub fn select_with_hint(store, backend, pinned, resume_session, strategy, exclude, hint: Option<&AffinityHint>) -> anyhow::Result<Selection>;
pub fn select_with_tuning(store, backend, pinned, resume_session, strategy, exclude, hint, tuning: CacheRobinTuning) -> anyhow::Result<Selection>;
pub fn select_with_policy(store, backend, pinned, resume_session, strategy, exclude, hint, tuning: CacheRobinTuning, policy: ParentAccountPolicy) -> anyhow::Result<Selection>;
pub fn parent_account_is_comfortable(store: &AccountStore, account: &str, model: Option<&str>, min_quota_pct: f64) -> bool;
pub fn session_is_bound(store: &AccountStore, session_id: &str) -> bool;
pub fn bound_account(store: &AccountStore, session_id: &str) -> Option<String>;
pub fn bind_session(store: &AccountStore, session_id: &str, account: &str) -> anyhow::Result<()>;
```
`select*` errors on invalid pinned accounts; backends without an account family get no account. `CacheRobinTuning::effective()` never reads host files under `cfg!(test)`.

### accounts::usage
```rust
pub struct UsageWindow { pub turns: u64, pub input: u64, pub output: u64, pub cost_usd: f64 }
pub struct QuotaBucket { pub label: String, pub remaining_pct: Option<f64>, pub resets_at: Option<String>, pub disabled: bool, pub detail: Option<String> }
pub struct AccountUsage {
    pub name: String, pub backend: AccountBackend, pub enabled: bool, pub tags: BTreeSet<String>,
    pub last_5h: UsageWindow, pub day: UsageWindow, pub week: UsageWindow,
    pub cooldown_until: Option<u64>, pub native: Option<String>, pub quotas: Vec<QuotaBucket>,
    pub provider_label: Option<String>, pub priority: i32, pub quota_note: Option<String>,
}
pub struct QuotaSnapshot { pub fetched_at: u64, pub buckets: Vec<QuotaBucket> }
pub const IN_BAND_WARNING_MAX_BYTES: usize = 512;
pub const QUOTA_EXIT_CODE: i32 = 75;
pub struct InBandQuotaError { pub account: Option<String>, pub warning: String } // Display + Error
pub struct QuotaWindows { pub q5h: Option<f64>, pub q7d: Option<f64>, pub reset_7d_at: Option<u64> }
pub const DEFAULT_ACCOUNT_REFRESH_IDLE_SECS: u64 = 4 * 3600;
pub const SESSION_EXHAUSTED_DEFAULT_TTL_SECS: u64 = 30 * 60;
pub struct AccountHealth { pub name: String, pub backend: AccountBackend, pub logged_in: bool, pub login_expires_at: Option<u64> }
```
Functions:
- `is_quota_error(detail: &str) -> bool`
- `in_band_quota_warning_text(answer: &str) -> Option<&str>`
- `parse_reset_time(detail: &str, now: u64) -> Option<u64>`; `parse_reset_time_now(detail: &str) -> Option<u64>`; `mark_session_quota_group_exhausted(store: &AccountStore, account: &str, family: AccountBackend, model_hint: Option<&str>, expires_at: Option<u64>)`
- `note_failure(store: &AccountStore, account: &str, detail: &str)`; `note_failure_capped(store: &AccountStore, account: &str, detail: &str, max: Duration)`; `note_failure_for_model(store: &AccountStore, account: &str, detail: &str, model_hint: Option<&str>)`; `note_failure_for_model_capped(store: &AccountStore, account: &str, detail: &str, model_hint: Option<&str>, max: Duration)`.
- `record_turn(store: &AccountStore, account: &str, usage: Option<TokenUsage>, cost_delta_usd: Option<f64>)`
- `quota_score(buckets: &[QuotaBucket], model_hint: Option<&str>) -> Option<f64>`
- `quota_windows(buckets: &[QuotaBucket], model_hint: Option<&str>) -> QuotaWindows`
- `agy_quota_group_for_model(model_hint: Option<&str>) -> &'static str`
- `refresh_quota_cache(store: &AccountStore, family: AccountBackend, max_age: Duration)` (async)
- `usage_report(store: &AccountStore, name: Option<&str>) -> anyhow::Result<Vec<AccountUsage>>` (async)
- `parse_deepseek_balance_json(&Value) -> Vec<QuotaBucket>`
- `fetch_claude_oauth_usage(store: &AccountStore, account: &Account) -> Vec<QuotaBucket>` (async)
- `fetch_claude_oauth_usage_outcome(store, account) -> FetchOutcome<Vec<QuotaBucket>>` (async)
- `classify_check(backend: AccountBackend, success: bool, detail: &str) -> (bool, Option<u64>)`
- `probe_account_health(store: &AccountStore) -> Vec<AccountHealth>` (async; empty under `cfg!(test)`)
- `refresh_idle_accounts(store: &AccountStore, idle_secs: u64) -> usize` (async; returns `0` under `cfg!(test)`)
- `parse_claude_oauth_usage_json(&Value) -> Vec<QuotaBucket>`; `parse_agy_usage_json(&str) -> Option<Vec<QuotaBucket>>`; `parse_agy_usage_tsv(&str) -> Vec<QuotaBucket>`
- `format_reset_in(resets_at: &str, now_unix: u64) -> Option<String>`; `format_quota_bar(remaining_pct: f64) -> String`; `format_account_usage_text(rows: &[AccountUsage], now_unix: u64, show_local: bool) -> String`.

### accounts::weight
```rust
pub const QUOTA_FACTOR_FLOOR: f64 = 0.02;
pub struct CacheRobinSettings {
    pub weighted: bool, pub urgency_alpha_pct: u32, pub urgency_reference_hours: u32,
    pub reserve_priority: i32, pub parent_affinity_min_quota_pct: u32,
} // serde(default); Default = {true, 50, 168, 9999, 25}
impl CacheRobinSettings { pub fn is_default(&self) -> bool }

pub fn priority_factor(priority: i32) -> f64;
pub fn quota_factor(windows: Option<&QuotaWindows>) -> f64;
pub fn quota_factor_with_capacity(windows: Option<&QuotaWindows>, capacity: f64) -> f64;
pub fn urgency_boost(windows: Option<&QuotaWindows>, now: u64, tuning: &CacheRobinTuning) -> f64;
pub struct WeightBreakdown { pub priority_factor: f64, pub quota_factor: f64, pub urgency_boost: f64, pub weight: f64 }
pub fn account_weight(priority: i32, windows: Option<&QuotaWindows>, now: u64, tuning: &CacheRobinTuning) -> WeightBreakdown;
pub fn account_weight_with_capacity(priority: i32, windows: Option<&QuotaWindows>, now: u64, tuning: &CacheRobinTuning, capacity: f64) -> WeightBreakdown;
pub fn is_reserve(priority: i32, tuning: &CacheRobinTuning) -> bool;
pub fn weighted_cap(total_in_flight: usize, weight: f64, total_weight: f64, tuning: &CacheRobinTuning) -> usize;
pub fn weighted_rendezvous_score(affinity_key: &str, account_name: &str, weight: f64) -> f64;

pub struct AccountWeightRow {
    pub name: String, pub priority: i32, pub eligible: bool, pub healthy: bool, pub reserve: bool,
    pub in_pool: bool, pub q5h: Option<f64>, pub q7d: Option<f64>, pub hours_to_7d_reset: Option<f64>,
    pub breakdown: WeightBreakdown, pub share_pct: f64, pub note: String,
}
pub fn explain_cache_robin(store: &AccountStore, family: AccountBackend, model_hint: Option<&str>, now: u64, tuning: CacheRobinTuning) -> anyhow::Result<Vec<AccountWeightRow>>;
pub fn format_cache_robin_weights(family: AccountBackend, rows: &[AccountWeightRow], tuning: &CacheRobinTuning) -> String;
pub fn format_cache_robin_weights_titled(title: &str, rows: &[AccountWeightRow], tuning: &CacheRobinTuning) -> String;

pub enum CandidateTier { Primary, Reserve, Default, Low, Unavailable, Missing } // lowercase serde
impl CandidateTier {
    pub const fn rank_order(self) -> u8;
    pub const fn as_str(self) -> &'static str;
    pub const fn is_usable(self) -> bool;
}
pub struct CandidateQuotaEval {
    pub tier: CandidateTier, pub priority: Option<i32>, pub score: f64,
    pub quota_bucket: String, pub best_account: Option<String>, pub reason: Option<String>,
}
pub fn quota_bucket_label(family: AccountBackend, model_hint: Option<&str>) -> String;
pub fn evaluate_account_candidate_in_store(
    store: Option<&AccountStore>, family: AccountBackend, model_hint: Option<&str>,
    pinned_account: Option<&str>, now: u64, tuning: &CacheRobinTuning,
) -> CandidateQuotaEval;
```
`account_weight` is always finite and > 0; all factors are 1.0 when `weighted = false`.

### accounts::launch
```rust
pub struct PlannedAccountLaunch {
    pub plan: LaunchPlan,
    pub lease: Option<AccountLease>,
    pub account: Option<String>,
    pub strategy: AccountStrategy,
    pub rebound_from: Option<String>,
    pub rebound_cross_backend: bool,
}
pub fn validate_pinned_account(store: &AccountStore, backend: BackendPreset, pinned: &str) -> anyhow::Result<Account>;
pub async fn plan_account_launch(
    backend: BackendPreset, model: Option<&str>, pinned: Option<&str>, resume_session: Option<&str>,
    cwd: Option<&Path>, parent_account: Option<&str>, program: String, args: Vec<String>,
) -> anyhow::Result<PlannedAccountLaunch>;
pub async fn plan_account_launch_with_store(
    store: &AccountStore, strategy: AccountStrategy,
    backend: BackendPreset, model: Option<&str>, pinned: Option<&str>, resume_session: Option<&str>,
    cwd: Option<&Path>, parent_account: Option<&str>, program: String, args: Vec<String>,
) -> anyhow::Result<PlannedAccountLaunch>;
```
`validate_pinned_account` fails uniformly for unknown/disabled/wrong-family/malformed names and never echoes other accounts.

### accounts::isolation
```rust
pub const NAMED_ENV_REMOVE: &[&str] = &[/* provider credentials/endpoints */];
pub struct LaunchPlan {
    pub program: String, pub args: Vec<String>,
    pub label_program: String, pub label_args: Vec<String>,
    pub env_set: Vec<(String, String)>, pub env_remove: Vec<&'static str>,
}
pub struct CheckReport { pub logged_in: bool, pub detail: String } // Serialize
pub async fn launch_plan(store: &AccountStore, account: Option<&Account>, program: String, args: Vec<String>) -> anyhow::Result<LaunchPlan>;
pub async fn login_plan(store: &AccountStore, account: &Account) -> anyhow::Result<LaunchPlan>;
pub async fn check(store: &AccountStore, account: &Account) -> anyhow::Result<CheckReport>;
```
`login_plan` and `check` read `family_for(account.backend).spec()` (`cli_program`, `login_args`, `status_args`) and `AccountFamily::parse_status` (Claude `claude auth login` / `claude auth status`, Agy `agy` / `agy usage`, ChatGPT `codex login --device-auth` / `codex login status` combined stdout+stderr). All named launches scrub `all_named_env_remove()` (checked equal to `NAMED_ENV_REMOVE`).

## agy_store (`crate::agy_store`)

```rust
pub enum SessionClass { Ephemeral, Oneshot, Persistent } // snake_case
pub enum SessionPurpose { Advise, Subagent, Media, Compact, DesignPanel, Oneshot, Main, Manager(String), Ui(String) }
impl SessionPurpose { pub fn class(&self) -> SessionClass; pub fn label(&self) -> String; }
pub fn is_ui_purpose(label: &str) -> bool;
pub struct RetentionConfig {
    pub ephemeral_ttl_secs: u64, pub ephemeral_failed_ttl_secs: u64,
    pub ephemeral_max_count: usize, pub oneshot_ttl_secs: u64, pub ui_ttl_secs: u64,
    pub grace_secs: u64, pub disk_quota_bytes: u64,
} // Default: 24h, 7d, 200, 7d, 30d, 600s, 1 GiB
pub fn valid_agy_session_id(id: &str) -> bool; // 1..=64 [0-9a-fA-F-], leading hex
pub async fn with_session_purpose<F: Future>(purpose: Option<SessionPurpose>, fut: F) -> F::Output;
pub fn current_session_purpose() -> Option<SessionPurpose>;
pub fn default_agy_sessions_dir() -> anyhow::Result<PathBuf>;
pub fn default_ledger_path() -> anyhow::Result<PathBuf>;
```

### agy_store::ledger
```rust
pub struct LedgerEntry {
    pub session_id: String, pub account: String, pub purpose: String, pub class: SessionClass,
    pub created_at: u64, pub last_used_at: u64, pub failed: bool, pub pinned: bool,
}
impl LedgerEntry { pub fn new(session_id: impl Into<String>, account: impl Into<String>, purpose: &SessionPurpose, now: u64) -> Self }

pub struct AgyLedger { /* path */ }
impl AgyLedger {
    pub fn open(path: PathBuf) -> Self;
    pub fn open_default() -> anyhow::Result<Self>;
    pub fn path(&self) -> &Path;
    pub fn record(&self, entry: &LedgerEntry) -> anyhow::Result<()>;
    pub fn load(&self) -> Vec<LedgerEntry>;
    pub fn set_pinned(&self, session_id: &str, pinned: bool) -> anyhow::Result<bool>;
    pub fn mark_failed(&self, session_id: &str) -> anyhow::Result<bool>;
    pub fn touch(&self, session_id: &str, now: u64) -> anyhow::Result<bool>;
    pub fn remove_ids(&self, ids: &HashSet<String>) -> anyhow::Result<usize>;
    pub fn compact(&self) -> anyhow::Result<usize>;
    pub fn export_transcript(&self, accounts_root: &Path, session_id: &str) -> anyhow::Result<String>;
}
```

### agy_store::gc
```rust
pub enum GcReason { TtlExpired, MaxCountExceeded, DiskQuotaExceeded } // snake_case
pub struct GcAction { pub session_id: String, pub account: String, pub purpose: String, pub class: SessionClass, pub reason: GcReason, pub estimated_bytes: u64 }
pub struct GcReport { pub planned: usize, pub removed: usize, pub bytes_freed: u64, pub errors: Vec<String>, pub removed_ids: Vec<String> } // Default
pub struct LegacyEntry { pub session_id: String, pub account: String, pub path: PathBuf, pub bytes: u64, pub modified_at: u64 }
pub fn plan_gc(entries: &[LedgerEntry], now: u64, cfg: &RetentionConfig, live_ids: &HashSet<String>, sizes: &HashMap<String, u64>) -> Vec<GcAction>;
pub fn execute_gc(actions: &[GcAction], accounts_root: &Path, dry_run: bool) -> GcReport;
pub fn safe_trash(accounts_root: &Path, account: &str, session_id: &str, dry_run: bool) -> anyhow::Result<u64>;
pub fn safe_trash_path(accounts_root: &Path, target: &Path, session_id: &str, dry_run: bool) -> anyhow::Result<u64>;
pub fn sweep_trash(accounts_root: &Path, account: &str) -> anyhow::Result<Vec<String>>;
pub fn scan_legacy_account_brain(accounts_root: &Path, account: &str, known_ids: &HashSet<String>) -> Vec<LegacyEntry>;
pub fn measure_session_sizes(accounts_root: &Path, entries: &[LedgerEntry]) -> HashMap<String, u64>;
```
GC invariants: pinned and `live_ids` entries and anything younger than `grace_secs` are never scheduled; eviction order TTL → count → disk quota.

## fleet (`crate::fleet`)

`pub use harness_core::fleet::*;` (proto/health/hints/ticket types).

### fleet::ctl
Re-exports: `FleetClientTarget`, `connect_ctl`, `normalize_fleet_server_addr`, `resolve_fleet_client_target`, `tls_options_from_env`, `call_fleet_exec`, `call_fleet_tool`, `call_fleet_tool_bound`, `run_fleet_exec`, `run_fleet_tool`, `parse_octal_mode`, `parse_worker_path`, `run_fleet_cp/ls/pull/push`, `forward_connections`, `run_fleet_forward`, `FleetListSnapshot`, `fetch_fleet_list`, `run_fleet_list`, `call_fleet_prompt`, `run_fleet_cancel`, `run_fleet_prompt`.

```rust
pub const EXIT_OK: i32 = 0;      pub const EXIT_FAILED: i32 = 1;
pub const EXIT_CTL_ERR: i32 = 2; pub const EXIT_NO_TARGETS: i32 = 3;
pub const EXIT_TIMEOUT: i32 = 124; pub const EXIT_INTERRUPTED: i32 = 130;
pub enum OutputFormat { Block, Prefix, Json }
pub fn combine_exit_codes(a: i32, b: i32) -> i32;
pub fn parse_duration_arg(s: &str) -> Result<Duration>; // 30s, 5m, 500ms, 2h, 30

pub struct FleetClientTarget { pub server: String, pub token: Option<String>, pub tls: Option<TlsClientOptions> }
pub fn normalize_fleet_server_addr(raw: &str) -> String;
pub fn tls_options_from_env() -> Option<TlsClientOptions>;
pub fn resolve_fleet_client_target(explicit_server: Option<&str>, explicit_token: Option<&str>, explicit_tls: Option<TlsClientOptions>) -> FleetClientTarget;
pub async fn connect_ctl(server: &str, token: Option<String>, tls: Option<&TlsClientOptions>) -> Result<(RpcClient, mpsc::UnboundedReceiver<IncomingNotification>, Value)>;

pub struct FleetListSnapshot { pub workers: Vec<WorkerView>, pub acp_active: usize, pub acp_max: usize }
pub async fn run_fleet_list(server: &str, token: Option<String>, tls: Option<TlsClientOptions>, selector: Option<String>, json_out: bool) -> i32;
pub async fn fetch_fleet_list(target: &FleetClientTarget, selector: Option<&str>) -> Result<FleetListSnapshot>;

pub async fn run_fleet_exec(server, token, tls, selector: String, command: String, cwd: Option<String>, timeout_ms: u64, parallel: usize, format: OutputFormat) -> i32;
pub async fn run_fleet_tool(server, token, tls, selector: String, name: String, arguments: Value, timeout_ms: u64, parallel: usize, format: OutputFormat) -> i32;
pub async fn call_fleet_exec(target: &FleetClientTarget, selector: &str, command: &str, cwd: Option<&str>, timeout_ms: u64, parallel: usize) -> Result<(String, bool)>;
pub async fn call_fleet_tool(target: &FleetClientTarget, selector: &str, name: &str, arguments: Value, timeout_ms: u64, parallel: usize) -> Result<(String, bool)>;
pub async fn call_fleet_tool_bound(target: &FleetClientTarget, dispatch_id: &str) -> Result<(String, bool)>; // calls `fleet/tool_bound` with only the opaque single-use `dispatch_id`; propagates server `any_failed`

pub async fn run_fleet_prompt(server, token, tls, selector: String, prompt: String, backend: Option<String>, model: Option<String>, reasoning: Option<String>, timeout_secs: u64, queue_secs: u64, show_thoughts: bool, json_out: bool, advisor: Option<AdvisorPolicy>, resume_session: Option<String>) -> i32;
pub async fn call_fleet_prompt(target: &FleetClientTarget, selector: &str, prompt: &str, backend: Option<&str>, model: Option<&str>, reasoning: Option<&str>, timeout_secs: u64, queue_secs: u64, advisor: Option<AdvisorPolicy>) -> Result<String>;
pub async fn run_fleet_cancel(server: &str, token: Option<String>, tls: Option<TlsClientOptions>, task_id: String) -> i32;

pub fn parse_octal_mode(raw: &str) -> std::result::Result<u32, String>;
pub fn parse_worker_path(spec: &str) -> Result<(String, String)>;
pub async fn run_fleet_ls(server, token, tls, worker: String, path: Option<String>, json_out: bool) -> i32;
pub async fn run_fleet_cp(server, token, tls, src: String, dst: String, overwrite: bool, mkdir: bool) -> i32;
pub async fn run_fleet_pull(server, token, tls, remote: String, local: Option<PathBuf>, force: bool) -> i32;
pub async fn run_fleet_push(server, token, tls, local: PathBuf, remote: String, overwrite: bool, mkdir: bool, mode: Option<u32>) -> i32;

pub async fn forward_connections(rpc: RpcClient, notifications: mpsc::UnboundedReceiver<IncomingNotification>, listener: tokio::net::TcpListener, worker: String, port: u16) -> Result<()>;
pub async fn run_fleet_forward(server: &str, token: Option<String>, tls: Option<TlsClientOptions>, worker: String, remote_port: u16, local: Option<u16>) -> i32;
```

### fleet::profiles
```rust
pub struct FleetProfile {
    pub server: String, pub token: Option<String>, pub ca_cert: Option<PathBuf>,
    pub tls: bool, pub tls_insecure: bool, pub created_at: u64,
}
impl FleetProfile { pub fn new(server: impl Into<String>, token: Option<String>) -> Self }

pub struct FleetProfiles { pub default: Option<String>, pub profiles: BTreeMap<String, FleetProfile> } // Default
pub fn default_profiles_path() -> PathBuf;
pub fn profiles_path_for_home(home: &Path) -> PathBuf;
pub fn validate_profile_name(name: &str) -> std::result::Result<(), String>;
pub fn load_profiles(path: &Path) -> anyhow::Result<FleetProfiles>;
pub fn save_profiles(path: &Path, profiles: &FleetProfiles) -> anyhow::Result<()>; // atomic, 0600/0700
pub fn upsert_profile(path: &Path, name: &str, profile: FleetProfile, set_default: bool) -> anyhow::Result<FleetProfiles>;
pub fn remove_profile(path: &Path, name: &str) -> anyhow::Result<bool>;
impl FleetProfiles {
    pub fn selected<'a>(&'a self, requested: Option<&str>) -> std::result::Result<Option<(&'a str, &'a FleetProfile)>, String>;
    pub fn profile_names(&self) -> Vec<String>;
}
pub struct ResolvedFleetConnection { pub server: String, pub token: Option<String>, pub tls: Option<TlsClientOptions>, pub profile: Option<String> }
pub fn resolve_connection(path: &Path, server: Option<String>, token: Option<String>, tls: Option<TlsClientOptions>, requested_profile: Option<&str>) -> anyhow::Result<ResolvedFleetConnection>;
```

## skills (`crate::skills`)

```rust
pub enum SkillTier { Main, Project, User, Repo } // lowercase; trust derives from location
impl SkillTier { pub fn as_str(self) -> &'static str }
pub async fn with_skill_index<F: Future>(index: Option<Arc<SkillIndex>>, fut: F) -> F::Output;
pub fn current_skill_index() -> Option<Arc<SkillIndex>>;

pub struct PushedSkill { pub name: String, pub content: String, pub sha256: String }
pub struct SkillEntry { pub id: String, pub tier: SkillTier, pub meta: SkillMeta, pub sha256: String, /* source: private */ }
pub struct SkillRead { pub id: String, pub tier: SkillTier, pub sha256: String, pub truncated: bool, pub changed_since_index: bool, pub body: String }
pub struct SkillIndex { /* private entries */ }
impl SkillIndex {
    pub fn new(entries: Vec<SkillEntry>) -> Self;
    pub fn load_local(cwd: &Path, settings: &HarnessSettings) -> Self;
    pub fn add_pushed(&mut self, pushed: &[PushedSkill]) -> Result<()>;
    pub fn filtered(&self, role: &str, allowed_tools: Option<&[String]>) -> Self;
    pub fn without_tier(&self, tier: SkillTier) -> Self;
    pub fn entries(&self) -> &[SkillEntry];
    pub fn is_empty(&self) -> bool;
    pub fn refresh_repo_entry(&mut self, path: &Path) -> Result<bool>;
    pub fn read_skill(&self, id: &str, budget: &mut usize) -> Result<SkillRead>;
}
pub const SKILL_FILE: &str = "SKILL.md";
pub const REPO_SKILLS_REL: &str = ".mini_harness/skills";
pub const MAX_SKILLS_PER_DIR: usize = 64;
pub const SESSION_READ_BUDGET: usize = 64 * 1024;
pub fn discover_dir(root: &Path, tier: SkillTier) -> Vec<SkillEntry>;
pub fn discover_under(base: &Path, rel: &Path, tier: SkillTier) -> Vec<SkillEntry>;
pub fn user_skills_dir() -> PathBuf;
pub fn trust_key(cwd: &Path) -> String;
pub fn repo_skills(cwd: &Path) -> Option<(Vec<SkillEntry>, String)>;

pub struct SkillMeta { pub name: String, pub description: String, pub roles: Vec<String>, pub triggers: Vec<String>, pub tools: Vec<String>, pub globs: Vec<String>, pub max_bytes: Option<usize> }
pub struct ParsedSkill { pub meta: SkillMeta, pub body: String, pub truncated: bool }
pub const SKILL_ROLES: &[&str];
pub const MAX_BODY_BYTES: usize = 16 * 1024;
pub const MAX_FRONTMATTER_BYTES: usize = 2 * 1024;
pub const MAX_FILE_BYTES: usize = MAX_FRONTMATTER_BYTES + 2 * MAX_BODY_BYTES;
pub fn is_valid_skill_name(name: &str) -> bool;
pub fn parse_skill(bytes: &[u8], dir_name: &str) -> Result<ParsedSkill>;
pub fn sanitize(text: &str) -> String;

pub const MAX_INDEX_BYTES: usize = 4 * 1024;
pub fn render_index(index: &SkillIndex, prompt: &str) -> String;

pub const SKILL_READ_TOOL: &str = "skill_read";
pub fn schema() -> Value;
pub struct SkillSession { /* private */ }
impl SkillSession {
    pub fn set_index(&mut self, index: Arc<SkillIndex>);
    pub fn refresh_repo_entry(&mut self, path: &Path) -> anyhow::Result<bool>;
    pub fn skills_read(&self) -> &[String];
    pub fn call(&mut self, arguments: &Value) -> Result<SkillRead, String>;
}
```
Skill text is reference only and never grants tools. Parsing refuses BOM, NUL, bare CR, symlinks, non-regular files and files over `MAX_FILE_BYTES`. `skill_read` has a per-session budget (`SESSION_READ_BUDGET`).

## tools (`crate::tools`)

`pub use harness_core::tools::*;` (so core tool fns/types are also available here). `pub use descriptor::{AGENT_TOOL_DESCRIPTORS, AgentAccess, AgentOffer, AgentToolDescriptor, EXTRA_TOOL_NAMES, HARNESS_TOOL_NAMES, agent_tool_descriptor}; pub use bug_report::{BUG_REPORT_TOOL, BugFuture, BugReport, BugSink}; pub use inbox::{INBOX_TOOL, current_inbox, with_inbox}; pub use knowledge::{KNOWLEDGE_TOOL, KnowledgeFuture, KnowledgeSink}; pub use tg_reply::{TELEGRAM_REPLY_TOOL, TgReplyFuture, TgReplySink}; pub use crate::skills::SKILL_READ_TOOL; pub use subagent::{AdvisorRuntime, RemoteSubagentTarget}; pub use subagent_action::SubagentAction;`

### tools (mod & descriptor)
```rust
pub enum AgentAccess { Subagent, Fleet, Extra { plan_allowed: bool } }
pub enum AgentOffer {
    Default, ScopeRequest, RequestedDesignReview, RequestedDesignEdit, SkillIndex,
    LocalContainerPolicy, LocalWebPolicy, LocalBrowserPolicy, TelegramSink, KnowledgeSink, BugSink, SessionInbox,
}
pub struct AgentToolDescriptor {
    pub name: &'static str, pub access: AgentAccess, pub offer: AgentOffer, pub schema: fn() -> Value,
}
impl AgentToolDescriptor { pub const fn is_extra(&self) -> bool; }
pub static AGENT_TOOL_DESCRIPTORS: &[AgentToolDescriptor];
pub fn agent_tool_descriptor(name: &str) -> Option<&'static AgentToolDescriptor>;

pub enum SubagentAction { Run, Message, Advise, List, ListBackends, Status, Wait, Cancel, Grant, Deny, Primer }
impl SubagentAction {
    pub const ALL: &'static [Self];
    pub const fn as_str(self) -> &'static str;
    pub const fn description(self) -> &'static str;
    pub fn parse(input: &str) -> anyhow::Result<Self>;
}

pub const MCP_EXTRA_TOOLS_ENV: &str = "MINI_HARNESS_MCP_EXTRA_TOOLS";
pub const HARNESS_TOOL_NAMES: &[&str] = &["ls", "read", "edit", "shell", "search", "subagent", "fleet"];
pub const EXTRA_TOOL_NAMES: &[&str] = &[
    SCOPE_REQUEST_TOOL, DESIGN_REVIEW_TOOL, DESIGN_EDIT_TOOL, SKILL_READ_TOOL,
    container::CONTAINER_RUN_TOOL, web::WEB_SEARCH_TOOL, web::WEB_FETCH_TOOL,
    browser::BROWSER_TOOL, tg_reply::TELEGRAM_REPLY_TOOL, knowledge::KNOWLEDGE_TOOL,
    bug_report::BUG_REPORT_TOOL,
    inbox::INBOX_TOOL,
];
pub fn parse_extra_tools(raw: &str) -> Vec<&'static str>;
pub fn extra_tool_schema(name: &str) -> Option<serde_json::Value>;
pub fn tool_schemas() -> Vec<serde_json::Value>; // core + subagent + fleet
pub async fn execute_tool(guard: &WorkspaceGuard, name: &str, args: serde_json::Value) -> ToolResult;
pub async fn execute_tool_with_depth(guard, name, args, subagent_depth: usize) -> ToolResult;
pub async fn execute_tool_with_context(guard, name, args, subagent_depth: usize, remote: Option<RemoteSubagentTarget>) -> ToolResult;
pub async fn execute_tool_full(guard, name, args, subagent_depth: usize, remote: Option<RemoteSubagentTarget>, advisor_runtime: Option<Arc<AdvisorRuntime>>) -> ToolResult;
pub async fn execute_tool_with_allowed(guard, name, args, subagent_depth: usize, remote, advisor_runtime, parent_allowed_tools: Option<Vec<String>>) -> ToolResult;
```
Tool contract: `tool_schemas()` returns core + `subagent` + `fleet`; opt-in tools are only in `EXTRA_TOOL_NAMES`. `execute_tool_full` parses `SubagentArgs`/`FleetToolArgs`; invalid JSON returns `ToolResult::err`. `inbox` is offered only when a session opened under `tools::inbox::with_inbox` attaches an inbox.

### tools::roles
```rust
pub const ROLE_CUSTOM: &str = "custom"; pub const ROLE_ADVISOR: &str = "advisor"; pub const ROLE_RESEARCH: &str = "research";
pub const KNOWN_REASONING_LEVELS: &[&str];
pub struct RoleCandidate { pub backend: &'static str, pub account: Option<String>, pub model: String, pub reasoning: Option<String> }
pub fn parse_role_candidate(raw: &str) -> anyhow::Result<RoleCandidate>;
pub enum SubagentRole { Fast, Coder, Designer, Advisor, Research }
impl SubagentRole { pub fn as_str(self) -> &'static str; pub fn parse(raw: &str) -> anyhow::Result<Self>; }
pub enum BackendHealth { Ready, Degraded(String), Missing }
pub enum ModelSource { Explicit, RoleSetting, RoleDefault }
pub struct RoleSelection { pub role: String, pub backend: Option<String>, pub model: Option<String>, pub reasoning: Option<String>, pub account: Option<String>, pub model_source: ModelSource, pub note: Option<String> }
pub fn backend_command_installed(id: &str) -> bool;
pub fn local_backend_health(id: &str) -> BackendHealth;
pub fn candidate_health_in_store(store: Option<&AccountStore>, backend: &str, model: Option<&str>, account: Option<&str>) -> BackendHealth;
pub fn local_candidate_health(backend: &str, model: Option<&str>, account: Option<&str>) -> BackendHealth;
pub fn candidate_quota_bucket(backend: &str, model: Option<&str>) -> String;
pub fn candidate_eval_in_store_at(store: Option<&AccountStore>, settings: &HarnessSettings, backend: &str, model: Option<&str>, account: Option<&str>, now: u64, installed: impl Fn(&str) -> bool) -> CandidateQuotaEval;
pub fn candidate_eval_in_store(store: Option<&AccountStore>, settings: &HarnessSettings, backend: &str, model: Option<&str>, account: Option<&str>) -> CandidateQuotaEval;
pub fn local_candidate_eval(settings: &HarnessSettings, backend: &str, model: Option<&str>, account: Option<&str>) -> CandidateQuotaEval;
pub fn eval_from_backend_health(backend: &str, model: Option<&str>, health: BackendHealth) -> CandidateQuotaEval;
pub struct RankedRoleCandidate {
    pub rank: usize, pub pool_index: usize, pub candidate: String, pub backend: String, pub model: String,
    pub reasoning: Option<String>, pub account: Option<String>, pub tier: CandidateTier,
    pub priority: Option<i32>, pub quota_bucket: String, pub score: f64,
    pub best_account: Option<String>, pub status: String, pub selected: bool,
}
pub fn rank_role_candidates<F>(candidates: &[RoleCandidate], eval_fn: F) -> Vec<RankedRoleCandidate>;
pub const EXTERNAL_CLI_AGENT_POLICY: &str; pub fn manager_directive() -> &'static str; pub fn advisor_directive() -> &'static str; pub const RESEARCH_DIRECTIVE: &str;
pub fn role_directive(role: &str) -> Option<&'static str>;
pub fn role_candidate_backends(role_name: &str, settings: &HarnessSettings) -> anyhow::Result<Vec<&'static str>>;
pub fn role_candidates_for_with_source(role_name: &str, settings: &HarnessSettings, loaded: &LoadedRoleCandidates) -> anyhow::Result<Vec<RoleCandidate>>;
pub fn role_candidates_for(role_name: &str, settings: &HarnessSettings) -> anyhow::Result<Vec<RoleCandidate>>;
pub fn format_candidate_tier_badge(tier: CandidateTier, priority: Option<i32>) -> String;
pub fn format_role_candidates_report_with_eval<F>(settings: &HarnessSettings, loaded: &LoadedRoleCandidates, candidate_eval: F) -> String
where F: Fn(&str, Option<&str>, Option<&str>) -> CandidateQuotaEval;
pub fn format_role_candidates_report<F>(settings: &HarnessSettings, loaded: &LoadedRoleCandidates, candidate_health: F) -> String
where F: Fn(&str, Option<&str>, Option<&str>) -> BackendHealth;
pub fn split_role_spec(spec: &str) -> (String, Option<String>);
pub fn resolve_role(role: Option<&str>, backend: Option<&str>, model: Option<&str>, reasoning: Option<&str>, has_cmd: bool, settings: &HarnessSettings, installed: &dyn Fn(&str) -> bool) -> anyhow::Result<RoleSelection>;
pub fn resolve_role_with<F>(role: Option<&str>, backend: Option<&str>, model: Option<&str>, reasoning: Option<&str>, has_cmd: bool, settings: &HarnessSettings, health: F) -> anyhow::Result<RoleSelection>
where F: Fn(&str) -> BackendHealth;
pub fn resolve_role_with_loaded<F>(role, backend, model, reasoning, has_cmd, settings, loaded: &LoadedRoleCandidates, health: F) -> anyhow::Result<RoleSelection>
where F: Fn(&str) -> BackendHealth;
pub fn resolve_role_with_candidates<F>(role, backend, model, reasoning, has_cmd, settings, candidate_health: F) -> anyhow::Result<RoleSelection>
where F: Fn(&str, Option<&str>, Option<&str>) -> BackendHealth;
pub fn resolve_role_with_loaded_candidates<F>(role, backend, model, reasoning, has_cmd, settings, loaded: &LoadedRoleCandidates, candidate_health: F) -> anyhow::Result<RoleSelection>
where F: Fn(&str, Option<&str>, Option<&str>) -> BackendHealth;
pub fn resolve_role_with_eval<F>(role, backend, model, reasoning, has_cmd, settings, candidate_eval: F) -> anyhow::Result<RoleSelection>
where F: Fn(&str, Option<&str>, Option<&str>) -> CandidateQuotaEval;
pub fn resolve_role_with_loaded_eval<F>(role, backend, model, reasoning, has_cmd, settings, loaded: &LoadedRoleCandidates, candidate_eval: F) -> anyhow::Result<RoleSelection>
where F: Fn(&str, Option<&str>, Option<&str>) -> CandidateQuotaEval;
pub fn role_label(role: &str, backend: &str, model: Option<&str>, reasoning: Option<&str>) -> String;
```
`parse_role_candidate` accepts `chatgpt` as `codex`, rejects account pins on `opencode`, and only splits a trailing `-<level>` when the token is a known reasoning level.

### tools::role_catalog
`pub fn select_role_model_from_catalog(role: &str, backend: &str, preferred_model: &str, preferred_reasoning: Option<&str>, available: &[ModelInfo], current: Option<&str>) -> Option<(String, Option<String>)>` — empty catalog keeps preferred; exact/live match first; then role/backend fragments; then `current`/first.

### tools::subagent
Re-exports: `DEFAULT_MAX_DEPTH`, `DEPTH_ENV`, `MAX_DEPTH_ENV`, `MAX_TIMEOUT_ENV`, `RemoteSubagentTarget`, `SubagentArgs`, `current_depth_from_env`, `run_subagent`, `run_subagent_with_allowed`, `run_subagent_with_context`, `run_subagent_with_depth`, `run_subagent_with_full_context`, `effective_max_timeout_ms`, `resolve_remote_prompt`, `AdvisorRuntime`, `build_advisor_policy`, `build_advisor_policy_from_opts`.
```rust
pub const DEPTH_ENV: &str = "MINI_HARNESS_SUBAGENT_DEPTH";
pub const MAX_DEPTH_ENV: &str = "MINI_HARNESS_MAX_SUBAGENT_DEPTH";
pub const DEFAULT_MAX_DEPTH: usize = 2;
pub const MAX_TIMEOUT_ENV: &str = "MINI_HARNESS_SUBAGENT_MAX_TIMEOUT_MS";

pub struct RemoteSubagentTarget {
    pub server_addr: String, pub token: Option<String>, pub fleet: Option<FleetTicket>,
    pub tls: Option<TlsClientOptions>, pub advisor: Option<AdvisorPolicy>,
    pub role: Option<String>, pub parent_account: Option<String>,
} // Default

pub struct SubagentArgs {
    pub action: Option<String>, pub backend: Option<String>, pub role: Option<String>,
    pub prompt: String, pub model: Option<String>, pub reasoning: Option<String>,
    pub cwd: Option<String>, pub permission: Option<String>, pub timeout_ms: Option<u64>,
    pub allow_agent_tools: Option<bool>, pub cmd: Option<String>, pub resume_session: Option<String>,
    pub background: Option<bool>, pub job_id: Option<String>, pub dry_run: Option<bool>,
    pub worker: Option<String>, pub advisor: Option<bool>, pub advisor_backend: Option<String>,
    pub advisor_model: Option<String>, pub advisor_role: Option<String>, pub advisor_max_calls: Option<usize>,
    pub request_id: Option<String>, pub scope_grants: Option<Vec<ScopeGrantSpec>>,
    pub account: Option<String>, pub account_policy: Option<String>,
    pub mode: Option<String>,
} // Default + Serialize/Deserialize

pub fn current_depth_from_env() -> usize;
pub async fn run_subagent(guard: &WorkspaceGuard, args: SubagentArgs) -> anyhow::Result<String>;
pub async fn run_subagent_with_depth(guard, args, current_depth: usize) -> anyhow::Result<String>;
pub async fn run_subagent_with_context(guard, args, current_depth: usize, remote: Option<RemoteSubagentTarget>) -> anyhow::Result<String>;
pub async fn run_subagent_with_full_context(guard, args, current_depth, remote, advisor_runtime: Option<Arc<AdvisorRuntime>>) -> anyhow::Result<String>;
pub async fn run_subagent_with_allowed(guard, args, current_depth, remote, advisor_runtime, parent_allowed_tools: Option<Vec<String>>) -> anyhow::Result<String>;

pub struct AdvisorRuntime { pub policy: AdvisorPolicy, pub used_calls: AtomicUsize, /* session */ }
impl AdvisorRuntime { pub fn new(policy: AdvisorPolicy) -> Self; pub fn shutdown(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>; }
pub fn build_advisor_policy_from_opts(advisor: Option<bool>, advisor_backend: Option<&str>, advisor_model: Option<&str>, advisor_max_calls: Option<usize>, fallback_backend: Option<&str>) -> Option<AdvisorPolicy>;
pub fn build_advisor_policy(args: &SubagentArgs, parent_backend: BackendPreset) -> Option<AdvisorPolicy>;
pub fn resolve_remote_prompt(
    role: Option<&str>, backend: Option<&str>, model: Option<&str>, reasoning: Option<&str>,
    advisor: Option<bool>, advisor_role: Option<&str>, advisor_backend: Option<&str>,
    advisor_model: Option<&str>, advisor_max_calls: Option<usize>,
) -> anyhow::Result<(RoleSelection, Option<AdvisorPolicy>)>;
pub fn effective_max_timeout_ms() -> u64; // env → settings → default; 0 = unlimited
```
Max spawn grants: 16. `account_policy` accepts `auto|parent|spread`. `action="message"` requires a running background `job_id` and a non-empty `prompt`; `mode` is `queue` (default; drained at turn end or via `inbox` read), `steer` (injected into the next tool result as `<queued_messages>`), or `interrupt` (cancels the running turn and follows up in the same session, or queues when idle). `status` includes `queued=N`. Subagent jobs keep their inbox in memory.

### tools::subagent_pool
```rust
pub const POOL_MAX_IDLE: usize = 4;
pub const STAGGER_TIMEOUT: Duration = 20s;
pub const STAGGER_GATE_FRESH: Duration = 300s;
pub type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
pub trait Closeable { fn close(self) -> Pin<Box<dyn Future<Output = ()> + Send>>; }
pub trait Warm: Send + Sync + 'static { fn is_alive(&self) -> bool; fn kill(self: Arc<Self>) -> BoxFuture; }

pub struct Pool<T> { /* private */ }
impl<T: Closeable + Send + 'static> Pool<T> {
    pub fn new(max: usize) -> Self;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub async fn put(&self, key: String, value: T, ttl: Duration);
    pub fn take(&self, key: &str) -> Option<T>;
    pub async fn shutdown_all(&self);
}
pub struct PooledSession { pub session: AcpSession, pub events: mpsc::UnboundedReceiver<HarnessEvent> }
pub fn session_pool() -> &'static Pool<PooledSession>;
pub async fn shutdown_session_pool(); // shuts down root broker + session/proc pools

pub struct PoolKey { pub backend: String, pub model: String, pub reasoning: Option<String>, pub cwd: PathBuf, pub permission: String, pub account: Option<String>, pub cfg_hash: u64 }
pub struct PoolLimits { pub session_cap: usize, pub max_pool: usize, pub max_served: u32, pub idle_ttl: Duration }
pub struct ProcOccupancy { pub backend: String, pub model: String, pub active_sessions: usize, pub parked_sessions: usize, pub session_cap: usize, pub sessions_served: u32, pub draining: bool }
pub struct ProcPool<P> { /* private */ }
impl<P: Warm> ProcPool<P> {
    pub fn key_lock(&self, key: &PoolKey) -> Arc<tokio::sync::Mutex<()>>;
    pub fn acquire(&self, key: &PoolKey) -> Option<Lease<P>>;
    pub fn insert(&self, key: PoolKey, proc: Arc<P>, limits: PoolLimits) -> Lease<P>;
    pub fn reap(&self);
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn occupancy(&self) -> Vec<ProcOccupancy>;
    pub async fn shutdown_all(&self);
}
pub struct Lease<P: Warm> { /* private */ }
impl<P: Warm> Lease<P> {
    pub fn proc(&self) -> &Arc<P>;
    pub fn discard(&self);
    pub fn park(mut self) -> Parked<P>;
    pub async fn release(mut self);
}
pub struct Parked<P: Warm> { /* private */ }
impl<P: Warm> Parked<P> { pub fn unpark(mut self) -> Option<Lease<P>>; }
pub fn process_pool() -> &'static ProcPool<AcpProcess>;
pub fn occupancy_json() -> serde_json::Value;
pub fn pool_key(backend: &str, model: Option<&str>, reasoning: Option<&str>, cwd: &std::path::Path, permission: &str, allow_agent_tools: bool, allowed_tools: Option<&[String]>, advisor: &str, session_id: &str) -> String;

pub struct StaggerGate { /* private */ }
impl StaggerGate { pub fn signal(&self); pub fn is_signaled(&self) -> bool; pub async fn wait(&self, timeout: Duration) -> bool; }
pub struct GateGuard(pub Arc<StaggerGate>);
pub enum StaggerRole { Leader, Follower }
pub struct StaggerRegistry { /* private */ }
impl StaggerRegistry { pub fn register(&self, key: &str) -> StaggerRole; }
pub fn stagger_registry() -> &'static StaggerRegistry;
```

### tools::subagent_broker
Re-exports: `BrokerClient`, `BrokerProgress`, `ForwardError`, `ForwardedRun`, `Runner`, `RunnerFuture`, `ChannelEscalator`, `EscalationBinding`, `EscalationContext`, `EscalationDecider`, `EscalationDecision`, `EscalationEnvelope`, `EscalationFuture`, `EscalationKind`, `EscalationLedger`, `EscalationReceiver`, `EscalationReply`, `EscalationRequest`, `Escalator`, `ParentDecider`, `ParentNotify`, `PendingEscalation`, `ScopeLevel`, `classify_scope_level`, `current_escalation_context`, `with_escalation_context`, `Broker`, `Budget`, `TaskSnapshot`, `Ticket`, `broker`, `BrokerServer`, `shutdown_root_broker`.
```rust
pub const SOCK_ENV: &str = "MINI_HARNESS_BROKER_SOCK";
pub const TOKEN_ENV: &str = "MINI_HARNESS_BROKER_TOKEN";
pub const PARENT_TASK_ENV: &str = "MINI_HARNESS_PARENT_TASK";
pub const BROKER_DEPTH_ENV: &str = "MINI_HARNESS_DEPTH";
pub const MAX_TASKS_ENV: &str = "MINI_HARNESS_BROKER_MAX_TASKS";
pub const MAX_TOKENS_ENV: &str = "MINI_HARNESS_BROKER_MAX_TOKENS";
pub const MAX_CONCURRENT_ENV: &str = "MINI_HARNESS_BROKER_MAX_CONCURRENT";
pub const ESCALATE_ENV: &str = "MINI_HARNESS_BROKER_ESCALATE";
pub const MAX_PENDING_ESCALATIONS: usize = 2;
pub const MAX_TOTAL_ESCALATIONS: usize = 10;
pub const L1_DECISION_TIMEOUT: Duration = 120s;
pub static CURRENT_TASK: /* task-local Option<u64> */;
pub fn current_task() -> Option<u64>;
pub fn child_env(guard: &WorkspaceGuard, parent_task: Option<u64>, depth: usize) -> Vec<(String, String)>;

pub struct Budget { pub max_depth: usize, pub max_tasks: u32, pub max_tokens: u64, pub max_concurrent: usize }
impl Budget { pub fn from_env() -> Self }
pub struct TaskSnapshot { pub id: u64, pub parent: Option<u64>, pub depth: usize, pub own: TokenUsage, pub subtree: TokenUsage, pub children: Vec<u64>, pub finished: bool, pub holds_permit: bool, pub cancelled: bool }
pub struct Broker { /* private */ }
impl Broker {
    pub fn new(budget: Budget) -> Arc<Self>;
    pub async fn admit(self: &Arc<Self>, parent: Option<u64>, depth: usize) -> anyhow::Result<Ticket>;
    pub fn deliver_message(&self, task_id: u64, caller_task: Option<u64>, from: &str, kind: InboxKind, text: &str) -> anyhow::Result<(u64, usize)>;
    pub fn cancel(&self, id: u64);
    pub fn task(&self, id: u64) -> Option<TaskSnapshot>;
    pub fn tokens_used(&self) -> u64;
}
pub fn broker() -> Arc<Broker>;
pub struct Ticket { /* private */ }
impl Ticket { pub fn id(&self) -> u64; pub fn depth(&self) -> usize; pub fn cancelled(&self) -> impl Future<Output = ()> + Send + 'static; pub async fn finish(mut self, usage: TokenUsage); }
```
Deadlock rule: a task waiting on a child holds no execution permit; dropping a `Ticket` without `finish` cancels its subtree.

Escalation:
```rust
pub enum EscalationKind {
    Tool { title: String, summary: String, args_hash: String },
    Scope { path_canon: String, access: ScopeAccess, level: ScopeLevel, ttl_secs: u64 },
    Browser { ttl_secs: u64, max_actions: u32 },
}
pub enum ScopeLevel { L0, L1, L2, L3 }
pub fn classify_scope_level(guard_root: &Path, parent_root: Option<&Path>, worker_root: Option<&Path>, path_canon: &Path) -> ScopeLevel;
pub struct EscalationRequest { pub request_id: String, pub task_id: u64, pub depth: u32, pub kind: EscalationKind, pub reason: String, pub reason_hash: String }
impl EscalationRequest { pub fn new(task_id: u64, depth: u32, kind: EscalationKind, reason: &str) -> Self; pub fn binding_hash(&self) -> String; }
pub enum EscalationDecision { Grant { grant: Option<ScopeGrantSpec> }, Deny { reason: String }, ForwardUp }
impl EscalationDecision { pub fn deny(reason: impl Into<String>) -> Self; }
pub enum EscalationDecider { Parent { task: Option<u64> }, Root, Harness }
pub type EscalationFuture = Pin<Box<dyn Future<Output = EscalationDecision> + Send>>;
pub trait Escalator: Send + Sync { fn escalate(&self, req: EscalationRequest) -> EscalationFuture; }
pub type EscalationEnvelope = (EscalationRequest, tokio::sync::oneshot::Sender<EscalationDecision>);
pub struct ChannelEscalator(/* sender */);
impl ChannelEscalator { pub fn new() -> (Arc<Self>, tokio::sync::mpsc::UnboundedReceiver<EscalationEnvelope>); }
impl ChannelEscalator { pub fn with_receiver() -> (Arc<Self>, EscalationReceiver); }
pub struct EscalationReceiver(/* private */);
impl EscalationReceiver { pub async fn recv(&mut self) -> Option<(EscalationRequest, EscalationReply)>; }
pub struct EscalationReply(/* private */);
impl EscalationReply {
    pub fn send(self, decision: EscalationDecision) -> Result<(), EscalationDecision>;
    pub async fn closed(&mut self);
}
pub struct EscalationLedger { /* pending/total/denied */ }
pub struct EscalationContext { pub escalator: Arc<dyn Escalator>, pub worker_root: Option<PathBuf>, /* ledger */ }
impl EscalationContext { pub fn new(escalator: Arc<dyn Escalator>, worker_root: Option<PathBuf>) -> Self; }
pub type ParentNotify = Arc<dyn Fn(BrokerProgress) + Send + Sync>;
pub struct ParentDecider { pub task: Option<u64>, pub notify: ParentNotify }
pub struct EscalationBinding { pub task_id: u64, pub depth: u32, pub guard: Option<WorkspaceGuard>, pub parent_guard: Option<WorkspaceGuard>, pub parent: Option<ParentDecider>, pub context: Option<EscalationContext>, pub bug_sink: Option<Arc<dyn BugSink>>, /* ledger */ }
impl EscalationBinding {
    pub fn top_level(guard: WorkspaceGuard, context: Option<EscalationContext>) -> Self;
    pub fn subagent(task_id: u64, depth: u32, guard: WorkspaceGuard, parent_guard: WorkspaceGuard, parent: Option<ParentDecider>, context: Option<EscalationContext>) -> Self;
    pub fn has_decider(&self) -> bool;
}
pub async fn with_escalation_context<F: Future>(context: Option<EscalationContext>, fut: F) -> F::Output;
pub fn current_escalation_context() -> Option<EscalationContext>;
// Broker/BrokerServer add: set_root_context, root_context, set_l1_timeout, bind_task, task_binding, pending_escalations, decide, escalate_with_origin
```

Broker message delivery: `Broker::deliver_message` / `BrokerClient::send_message` use the `broker/message` NDJSON method with `task_id`, optional `caller_task`, `from`, `mode` (`queue|steer|interrupt`) and `prompt`; the server returns `msg_id`, `queued` and effective `mode`. A caller task must be an ancestor of `task_id` (`None` is the root harness); the target task must still be running and have an active inbox. Interrupt mode promotes the message to the front and notifies the running session to cancel and follow up in the same session; idle interrupt degrades to `queue`.

Broker client:
```rust
pub struct ForwardedRun { pub spec: SubagentArgs, pub workspace_root: PathBuf, pub allow_outside: bool, pub task_id: u64, pub depth: usize, pub allowed_tools: Option<Vec<String>>, pub progress_tx: Option<tokio::sync::mpsc::Sender<BrokerProgress>> }
pub type RunnerFuture = Pin<Box<dyn Future<Output = (anyhow::Result<String>, TokenUsage)> + Send>>;
pub type Runner = Arc<dyn Fn(ForwardedRun) -> RunnerFuture + Send + Sync>;
pub struct BrokerClient { pub sock: PathBuf, pub token: String, pub parent_task: Option<u64>, pub depth: usize }
impl BrokerClient {
    pub fn from_env() -> Option<Self>;
    pub async fn escalate(&self, req: &EscalationRequest) -> anyhow::Result<EscalationDecision>;
    pub async fn send_message(&self, task_id: u64, from: &str, mode: &str, prompt: &str) -> anyhow::Result<(u64, usize)>;
    pub async fn run(&self, spec: &SubagentArgs, workspace_root: &Path, allow_outside: bool, depth: usize) -> Result<(String, TokenUsage), ForwardError>;
    pub async fn run_with_allowed(&self, spec: &SubagentArgs, workspace_root: &Path, allow_outside: bool, depth: usize, allowed_tools: Option<&[String]>) -> Result<(String, TokenUsage), ForwardError>;
    pub async fn run_with_allowed_and_progress(&self, spec: &SubagentArgs, workspace_root: &Path, allow_outside: bool, depth: usize, allowed_tools: Option<&[String]>, on_progress: Option<tokio::sync::mpsc::UnboundedSender<BrokerProgress>>) -> Result<(String, TokenUsage), ForwardError>;
}
pub enum ForwardError { Unreachable(std::io::Error), Failed(anyhow::Error) }
```
`BrokerServer::start(broker: Arc<Broker>, runner: Runner, dir: &Path) -> anyhow::Result<Self>`; `path()`, `token()`, `allow_root(&Path, bool)`; `shutdown_root_broker()`.

### tools::inbox
```rust
pub const INBOX_TOOL: &str = "inbox";
pub async fn with_inbox<F: Future>(inbox: Option<Arc<AgentInbox>>, fut: F) -> F::Output;
pub fn current_inbox() -> Option<Arc<AgentInbox>>;
pub fn schema() -> Value; // action: peek|read
pub fn run_inbox(inbox: &AgentInbox, args: &Value) -> ToolResult;
```
`with_inbox` scopes the inbox for sessions opened inside `fut`; child subagents, fork bases and advisors scope their own inbox or `None`. `peek` is non-destructive; `read` drains all pending queued and steer messages. The tool is opt-in and not required for delivery (turn-end auto-drain and tool-result steer injection keep messages from being lost).

### tools::scope
```rust
pub struct ScopeRequestArgs { pub path: String, pub access: ScopeAccess, pub reason: String, pub ttl_secs: Option<u64> }
pub fn schema() -> Value; // kind: path|net|browser
pub async fn run_scope_request_value(broker: &Broker, binding: &EscalationBinding, raw: Value) -> anyhow::Result<String>;
pub async fn run_scope_request_for(broker: &Broker, binding: &EscalationBinding, browser_holder: &str, raw: Value) -> anyhow::Result<String>;
pub async fn run_scope_request(broker: &Broker, binding: &EscalationBinding, args: ScopeRequestArgs) -> anyhow::Result<String>;
```
The broker recomputes `ScopeLevel`; a requester-supplied level is ignored. Paths are canonicalized and rejected if they traverse symlinks, are filesystem root/`$HOME`, credentials or Git hooks.

### tools::design
```rust
pub enum DesignTool { Review, Edit }
impl DesignTool { pub fn name(self) -> &'static str; pub fn toolset(self) -> Toolset; }
pub struct DesignCapture { /* private */ }
impl DesignCapture {
    pub fn new(tool: DesignTool, call_id: impl Into<String>) -> Arc<Self>;
    pub fn tool(&self) -> DesignTool;
    pub fn call_id(&self) -> &str;
    pub fn payload(&self) -> Option<Value>;
    pub fn submit(&self, tool_name: &str, args: &Value) -> Result<String, String>;
    pub fn submit_fenced(&self, text: &str) -> Result<(), String>;
}
pub fn review_schema() -> Value;
pub fn edit_schema() -> Value;
```
At most one valid payload per call; invalid calls leave the slot free.

### tools::fleet
```rust
pub struct FleetToolArgs {
    pub action: String, pub selector: Option<String>, pub command: Option<String>,
    pub tool_name: Option<String>, pub tool_args: Option<Value>, pub prompt: Option<String>,
    pub backend: Option<String>, pub role: Option<String>, pub model: Option<String>,
    pub reasoning: Option<String>, pub cwd: Option<String>, pub timeout_ms: Option<u64>,
    pub parallel: Option<usize>, pub server: Option<String>, pub advisor: Option<bool>,
    pub advisor_backend: Option<String>, pub advisor_model: Option<String>,
    pub advisor_role: Option<String>, pub advisor_max_calls: Option<usize>,
} // Default + Deserialize
pub fn resolve_fleet_target(explicit_server: Option<&str>, remote_hint: Option<&RemoteSubagentTarget>) -> FleetClientTarget;
pub async fn run_fleet_tool_mcp(args: FleetToolArgs, remote_hint: Option<&RemoteSubagentTarget>) -> anyhow::Result<String>;
```
`exec`/`tool` default timeout 30 s, parallel 64 (clamped 1..=128); `prompt` timeout in seconds with 1800 s default.

### tools::browser
```rust
pub const BROWSER_TOOL: &str = "browser";
pub const BROWSER_IMAGE_ENV: &str = "MINI_HARNESS_BROWSER_IMAGE";
pub fn schema() -> Value;
pub struct BrowserSlot { /* private */ }
impl BrowserSlot {
    pub fn new() -> Self; // Default
    pub fn holder(&self) -> &str;
    pub async fn close(&self);
    pub async fn run(&self, scope: &ScopeSet, raw: &Value) -> anyhow::Result<BrowserOutput>;
}
```
Requires an operator-configured digest-pinned image and an active browser grant; project `net_policy`/`podman_policy` are the ceiling.

### tools::container
```rust
pub const CONTAINER_RUN_TOOL: &str = "container_run";
pub fn container_run_tool_schema() -> Value;
pub async fn run_container_tool(guard: &WorkspaceGuard, raw_args: &Value, project_id: &str, approver: (&Broker, &EscalationBinding)) -> anyhow::Result<String>;
```
`PodmanPolicy::Off` denies; `Ask` always routes to a decider; long requests are refused so approvals show whole.

### tools::bug_report
```rust
pub const BUG_REPORT_TOOL: &str = "bug_report";
pub const BUG_TITLE_MAX_CHARS: usize = 200;
pub const BUG_DETAIL_MAX_CHARS: usize = 6000;
pub struct BugReport { pub title: String, pub detail: Option<String>, pub role: Option<String> }
pub type BugFuture<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;
pub trait BugSink: Send + Sync { fn report(&self, report: BugReport) -> BugFuture<'_>; }
pub fn with_role(sink: Arc<dyn BugSink>, role: &str) -> Arc<dyn BugSink>;
pub async fn with_bug_sink<F: Future>(sink: Option<Arc<dyn BugSink>>, fut: F) -> F::Output;
pub fn current_bug_sink() -> Option<Arc<dyn BugSink>>;
pub fn schema() -> Value;
pub async fn run_bug_report(sink: &dyn BugSink, raw: &Value) -> ToolResult;
```
Agent arguments are only `title` and `detail` (unknown fields rejected). Unlike `telegram_reply` and `knowledge`, subagents inherit the sink (spawned jobs, pooled resumes and broker-forwarded runs of a subagent included); advisor, oneshot and fork-base sessions do not get it.

### tools::knowledge
```rust
pub const KNOWLEDGE_TOOL: &str = "knowledge";
pub type KnowledgeFuture<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;
pub trait KnowledgeSink: Send + Sync { fn call(&self, args: Value) -> KnowledgeFuture<'_>; }
pub async fn with_knowledge_sink<F: Future>(sink: Option<Arc<dyn KnowledgeSink>>, fut: F) -> F::Output;
pub fn current_knowledge_sink() -> Option<Arc<dyn KnowledgeSink>>;
pub fn schema() -> Value; // actions: index|search|get|upsert|link|unlink|links|delete|refresh
pub async fn run_knowledge(sink: &dyn KnowledgeSink, raw: &Value) -> ToolResult;
```
Never inherited by subagents/advisor/fork-base/forwarded sessions.

### tools::bug_report
```rust
pub const BUG_REPORT_TOOL: &str = "bug_report";
pub const BUG_TITLE_MAX_CHARS: usize = 200;
pub const BUG_DETAIL_MAX_CHARS: usize = 6000;
pub struct BugReport { pub title: String, pub detail: Option<String>, pub role: Option<String> }
pub type BugFuture<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>; // Ok = report id
pub trait BugSink: Send + Sync { fn report(&self, report: BugReport) -> BugFuture<'_>; }
pub fn with_role(sink: Arc<dyn BugSink>, role: &str) -> Arc<dyn BugSink>; // innermost role wins
pub async fn with_bug_sink<F: Future>(sink: Option<Arc<dyn BugSink>>, fut: F) -> F::Output;
pub fn current_bug_sink() -> Option<Arc<dyn BugSink>>;
pub fn schema() -> Value; // required `title`, optional `detail`
pub async fn run_bug_report(sink: &dyn BugSink, raw: &Value) -> ToolResult; // rejects unknown fields, truncates
```
Inherited by subagents, including pooled (rebound on reuse) and broker-forwarded runs (the caller's sink, none for an unknown caller). Advisor, fork-base and oneshot sessions get none.

### tools::tg_reply
```rust
pub const TELEGRAM_REPLY_TOOL: &str = "telegram_reply";
pub type TgReplyFuture<'a> = Pin<Box<dyn Future<Output = Result<(), TgSendError>> + Send + 'a>>;
pub trait TgReplySink: Send + Sync { fn send(&self, text: String) -> TgReplyFuture<'_>; }
pub async fn with_tg_reply<F: Future>(sink: Option<Arc<dyn TgReplySink>>, fut: F) -> F::Output;
pub fn current_tg_reply() -> Option<Arc<dyn TgReplySink>>;
pub fn schema() -> Value; // only required `text`; no chat_id/target
pub fn truncate_chars(s: &str, max_chars: usize) -> String;
pub fn format_send_error(err: &TgSendError) -> String;
pub async fn run_tg_reply(sink: &dyn TgReplySink, raw: &Value) -> ToolResult;
```

### tools::web
```rust
pub const WEB_SEARCH_TOOL: &str = "web_search";
pub const WEB_FETCH_TOOL: &str = "web_fetch";
pub fn web_search_schema() -> Value; // query, max_results
pub fn web_fetch_schema() -> Value;  // url, max_chars
pub async fn run_web_tool(name: &str, scope: &ScopeSet, raw: &Value) -> anyhow::Result<String>;
```
Both refused while `scope.net_policy() == NetPolicy::Off`; unknown fields rejected; output is untrusted data.

## usage (`crate::usage`)

```rust
pub enum UsageKind { Session, Subagent } // Default = Session
pub struct UsageEntry {
    pub kind: UsageKind, pub backend: String, pub model: String, pub role: String,
    pub turns: u64, pub total: TokenUsage, /* order: private */
}
pub struct UsageTracker { /* Mutex<Inner> */ }
impl UsageTracker {
    pub fn record_turn(&self, session_id: &str, kind: UsageKind, backend: &str, model: &str, usage: Option<TokenUsage>);
    pub fn record_task_tree(&self, root: u64, total: TokenUsage, tasks: usize);
    pub fn task_tree(&self, root: u64) -> Option<(TokenUsage, usize)>;
    pub fn set_role(&self, session_id: &str, role: &str);
    pub fn record_fork(&self, ok: bool);
    pub fn fork_fallbacks(&self) -> u64;
    pub fn entry(&self, session_id: &str) -> Option<UsageEntry>;
    pub fn to_json(&self) -> Value; // task_trees, total, session_total, subagent_total, sessions, subagents, forks, fork_fallbacks
    pub fn report_lines(&self) -> Vec<String>;
}
pub fn tracker() -> &'static UsageTracker;
pub fn format_usage_line(u: &TokenUsage) -> String;
```
Process-wide singleton; at most 256 finished entries are retained per list (totals never dropped). JSON is shared by `GET /api/stats` (pool occupancy added by the caller).

## history (`crate::history`)

```rust
pub const HISTORY_DIR_ENV: &str = "MINI_HARNESS_HISTORY_DIR";
pub const CHECKPOINT_PREFIX: &str = "[checkpoint]";
pub const CHECKPOINT_MAX_CHARS: usize = 8_000;
pub const DEFAULT_COMPACT_STALE_TTL_SECS: u64 = 172_800;

pub enum HistoryEntry { // serde tag = "kind", snake_case
    Meta { session_id: String, backend: String, agent_name: String, cwd: String, model: Option<String>, created_at_secs: u64 },
    Turn { role: String, text: String, model: Option<String>, ts_secs: u64 },
    Tool { name: String, summary: String, is_error: bool, ts_secs: u64 },
    Subagent { session_id: String, backend: String, model: Option<String>, worker: Option<String>, task_summary: String, status: String, ts_secs: u64, role: Option<String> },
}

pub struct SessionSummary {
    pub session_id: String, pub backend: String, pub agent_name: String, pub cwd: String,
    pub model: Option<String>, pub updated_at_secs: u64, pub turn_count: usize, pub preview: String,
}

pub struct HistoryStore { /* dir */ }
impl HistoryStore {
    pub fn default_store() -> Self;
    pub fn new(dir: PathBuf) -> Self;
    pub fn dir(&self) -> &Path;
    pub fn session_path(&self, session_id: &str) -> PathBuf;
    pub fn subagent_turns_path(&self, session_id: &str) -> PathBuf;
    pub fn init_session(&self, session_id: &str, backend: &str, agent_name: &str, cwd: &Path, model: Option<&str>) -> Result<()>;
    pub fn append_entry(&self, session_id: &str, entry: &HistoryEntry) -> Result<()>;
    pub fn append_turn(&self, session_id: &str, role: &str, text: &str, model: Option<&str>) -> Result<()>;
    pub fn append_tool(&self, session_id: &str, name: &str, summary: &str, is_error: bool) -> Result<()>;
    pub fn append_subagent(&self, parent_session_id: &str, session_id: &str, backend: &str, model: Option<&str>, worker: Option<&str>, task_summary: &str, status: &str) -> Result<()>;
    pub fn append_subagent_with_role(&self, parent_session_id: &str, session_id: &str, backend: &str, model: Option<&str>, worker: Option<&str>, task_summary: &str, status: &str, role: Option<&str>) -> Result<()>;
    pub fn append_subagent_turn(&self, session_id: &str, user_prompt: &str, assistant_output: &str) -> Result<()>;
    pub fn load_subagent_turns(&self, session_id_or_prefix: &str) -> Option<(String, Vec<(String, String)>)>;
    pub fn load_entries(&self, session_id: &str) -> Result<Vec<HistoryEntry>>;
    pub fn list_sessions(&self, cwd_filter: Option<&Path>, limit: usize) -> Result<Vec<SessionSummary>>;
    pub fn resolve_session_id(&self, id_or_prefix: &str) -> Result<String>;
    pub fn latest_session_for_cwd(&self, cwd: &Path) -> Result<Option<SessionSummary>>;
    pub fn format_replay_context(entries: &[HistoryEntry], max_chars: usize) -> String;
}

pub fn cwd_matches(stored_cwd: &str, filter: &Path, canonical_filter: Option<&Path>) -> bool;
pub fn last_activity_secs(entries: &[HistoryEntry], fallback_mtime_secs: Option<u64>, now_secs: u64) -> Option<u64>;
pub fn is_session_stale(last_secs: Option<u64>, now_secs: u64, ttl_secs: u64) -> bool;
pub fn is_checkpoint_entry(entry: &HistoryEntry) -> bool; // only role == "system"
pub fn format_checkpoint_data_block(summary: &str) -> String;
pub fn build_checkpoint_summary(entries: &[HistoryEntry], extra_lines: &[String], max_chars: usize) -> String;
```
Paths: `MINI_HARNESS_HISTORY_DIR`, else platform data dir. JSONL, one entry per line; session ids are sanitized for filenames.

## Stability notes

- Breaking-change policy: the crate is `publish = false` and versioned with the workspace; section-level notes should be added here when a public signature changes.
- Excluded from this contract: `pub(crate)`/`pub(super)` items, test-only helpers (`*_tests`, `#[cfg(test)]` modules), and fields marked private with `/* private */` above.
- `CallbackHandler::new`, `spawn_dispatcher`, `spawn_local_mcp_bridge`, `run_mcp_proxy_stdio_with_tools/_with_schemas`, and the `resolve_role*`/`eval*` families take additional parameters that are stable but omitted here for brevity; see the source signatures.
