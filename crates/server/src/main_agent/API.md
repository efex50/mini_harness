<!-- synced_at: 18a5c08 -->

### main_agent

[Source](../../src/main_agent/mod.rs)

`MainAgentHub` serializes turn start on a non-reentrant Tokio mutex. Prompt admission returns `PromptOutcome` (`Started` or `Queued` when a turn is already running) and can fail with `Invalid`; the retained `Busy` error variant is no longer produced by admission. The shared inbox persists to `inbox.json` under `MainAgentOptions.root` when configured (memory-only otherwise). Main events remain isolated from web-agent events. `FullAuto` resets to `Ask` on restart.

`pub use store::{MainAgentStore, PersistedAcpSession, valid_slug}`

`pub use workflow::{DesignConfig, Handoff, HandoffRequest, PanelConfig, PanelistConfig}`

```rust
pub fn resolve_main_agent_target_with_eval<F>( rc_path: Option<&Path>, settings: &HarnessSettings, fallback_backend: BackendPreset, candidate_eval: F, ) -> MainAgentTarget where F: Fn(&str, Option<&str>, Option<&str>) -> CandidateQuotaEval,;
pub fn resolve_main_agent_target_with_health<F>( rc_path: Option<&Path>, settings: &HarnessSettings, fallback_backend: BackendPreset, candidate_health: F, ) -> MainAgentTarget where F: Fn(&str, Option<&str>, Option<&str>) -> BackendHealth,;
pub fn resolve_main_agent_target( rc_path: Option<&Path>, settings: &HarnessSettings, fallback_backend: BackendPreset, ) -> MainAgentTarget;
```

#### MainApprovalMode

Which Main Agent tool calls skip the human approval prompt. Only a human can change it.

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MainApprovalMode {
    Ask,
    AutoSafe,
    AutoAll,
    FullAuto,
}
```

```rust
impl MainApprovalMode {
    pub fn parse(raw: &str) -> Option<Self>;
}
```

```rust
impl std::fmt::Display for MainApprovalMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
```

#### MainEvent

One redacted event frame for every attached frontend (type alias of [`harness_wire::main_events::MainEventFrame`](../../../harness-wire/API.md#maineventframe); see [`MainEventBody`](../../../harness-wire/API.md#maineventbody) for all 28 typed payload variants).

```rust
pub type MainEvent = harness_wire::main_events::MainEventFrame;
```

```rust
impl TurnEvent for MainEvent {
    fn payload(&self) -> &Value;
}
```

#### PromptOutcome

Admission result for `prompt*`, `steer` and `interrupt`.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PromptOutcome {
    Started,
    Queued {
        id: u64,
        position: usize,
        kind: harness_core::inbox::InboxKind,
    },
}
```

#### PromptError

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptError {
    Busy,
    Invalid(String),
}
```

```rust
impl std::fmt::Display for PromptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
```

#### ToolAsk

```rust
#[derive(Debug, Clone, Serialize)]
pub struct ToolAsk {
    pub ask_id: String,
    pub question: String,
    pub options: Vec<String>,
    pub expires_at: u64,
}
```

#### MainStatus

```rust
#[derive(Debug, Clone, Serialize)]
pub struct MainStatus {
    pub busy: bool,
    pub backend: String,
    pub model: Option<String>,
    pub approval_mode: MainApprovalMode,
    pub pending_approvals: Vec<PendingApprovalView>,
    pub asks: Vec<Value>,
    pub queued: usize,
    pub queued_items: Vec<harness_core::inbox::InboxMessage>,
}
```

#### MainAgentTarget

Resolved backend/account/model/reasoning target for the Main Agent.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainAgentTarget {
    pub backend: BackendPreset,
    pub account: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<String>,
}
```

#### MainAgentOptions

Everything about the Main Agent that is not already in `AdminAgentConfig`.

```rust
#[derive(Debug, Clone, Default)]
pub struct MainAgentOptions {
    pub root: Option<PathBuf>,
    pub design: DesignConfig,
    pub compact_stale_ttl_secs: Option<u64>,
    pub db: Option<Arc<crate::db::ServerDb>>,
    pub manager_timeout_secs: Option<u64>,
}
```

#### MainAgentHub

```rust
pub struct MainAgentHub { /* opaque */ }
```

```rust
impl MainAgentHub {
    pub async fn manager_knowledge_call( &self, project_id: &str, manager_id: Option<&str>, args: &Value, ) -> anyhow::Result<String>;
}
```

```rust
impl MainAgentHub {
    pub fn new( core: AdminCore, mut agent_cfg: AdminAgentConfig, options: MainAgentOptions, ) -> anyhow::Result<Arc<Self>>;
    pub fn agent(&self) -> &Arc<AdminAgent>;
    pub fn configured_manager_timeout_secs(&self) -> Option<u64>;
    pub fn store(&self) -> &MainAgentStore;
    pub fn db(&self) -> Option<Arc<crate::db::ServerDb>>;
    pub fn kb(&self) -> Option<Arc<crate::knowledge::KnowledgeStore>>;
    pub fn bugs(&self) -> Option<Arc<crate::bugs::store::BugStore>>;
    pub fn bugs_config(&self) -> &Arc<std::sync::RwLock<crate::bugs::BugsConfig>>;
    pub fn bug_autofix(&self) -> &Arc<crate::bugs::autofix::AutoFixCoordinator>;
    // `new` also starts the bug triage worker (`bugs::judge`); `bug_report(report)` without
    // kind, severity or component is queued for it.
    pub fn project_notes(&self) -> &Arc<project_notes::ProjectNoteRing>;
    pub fn approval_mode(&self) -> MainApprovalMode;
    pub fn full_auto_principal_name(&self) -> Option<String>;
    pub fn set_approval_mode(&self, mode: MainApprovalMode) -> anyhow::Result<()>;
    pub fn set_approval_mode_by( &self, mode: MainApprovalMode, principal: Option<AdminPrincipal>, ) -> anyhow::Result<()>;
    pub fn compact_stale_ttl_override(&self) -> Option<u64>;
    pub fn configure_update(&self, cfg: crate::update::UpdateConfig, data_dir: PathBuf);
    pub fn update_settings(&self) -> Option<(crate::update::UpdateConfig, PathBuf)>;
    pub fn subscribe( &self, since: Option<u64>, ) -> (Vec<MainEvent>, broadcast::Receiver<MainEvent>);
    pub fn history(&self, limit: usize) -> Vec<HistoryEntry>;
    pub fn skill_dir(&self) -> skills::SkillDir;
    pub fn inbox(&self) -> Arc<harness_core::inbox::AgentInbox>;
    pub fn queue_list(&self) -> Vec<harness_core::inbox::InboxMessage>;
    pub fn queue_clear(&self) -> usize;
    pub fn queue_drop(&self, id: u64) -> Option<harness_core::inbox::InboxMessage>;
    pub async fn prompt( &self, text: &str, principal: AdminPrincipal, source: &str, ) -> Result<PromptOutcome, PromptError>;
    pub async fn prompt_with( &self, text: &str, attachments: Vec<Value>, principal: AdminPrincipal, source: &str, ) -> Result<PromptOutcome, PromptError>;
    pub async fn prompt_with_mode( &self, text: &str, attachments: Vec<Value>, principal: AdminPrincipal, source: &str, reply_chat: Option<i64>, kind: harness_core::inbox::InboxKind, ) -> Result<PromptOutcome, PromptError>;
    pub async fn steer( &self, text: &str, principal: AdminPrincipal, source: &str, reply_chat: Option<i64>, ) -> Result<PromptOutcome, PromptError>;
    pub async fn interrupt( self: &Arc<Self>, text: &str, principal: AdminPrincipal, source: &str, reply_chat: Option<i64>, ) -> Result<PromptOutcome, PromptError>;
    pub fn resolve_main_target(&self) -> MainAgentTarget;
    pub async fn cancel(&self) -> bool;
    pub fn approve( &self, req_id: &str, allow: bool, approver: &AdminPrincipal, source: &str, ) -> ApproveOutcome;
    pub fn answer_ask( self: &Arc<Self>, ask_id: &str, choice: Option<usize>, text: Option<String>, actor: AuditActor, ) -> bool;
    pub fn status(&self) -> MainStatus;
}
```

- `new` — Must be called inside a tokio runtime.
- `set_approval_mode` — Persists first; the active mode only changes when the write succeeded. Rejects `MainApprovalMode::FullAuto`: use `Self::set_approval_mode_by` with an Admin principal.
- `set_approval_mode_by` — Persists first; the active mode only changes when the write succeeded. Enabling `MainApprovalMode::FullAuto` requires an Admin-level human principal.
- `prompt` / `prompt_with` / `prompt_with_mode` — Start a turn when idle or enqueue a `Queued` (or explicit `Steer`) inbox item when busy. `prompt_with_mode` accepts the delivery `InboxKind`.
- `steer` — Immediate guidance: starts a turn when idle; when busy enqueues a `Steer` item injected into the next tool result as `<queued_messages>` (or drained at turn end).
- `interrupt` — Urgent steer: starts a turn when idle; when busy promotes a `Queued` item to the front, marks it `[interrupt ...]`, cancels the running turn and lets the post-turn inbox drain start the follow-up in the same session.
- `queue_list` / `queue_clear` / `queue_drop` — Inspect, clear or remove pending inbox items and emit/persist `queue_updated`.
```rust
impl MainAgentHub {
    pub fn list_handoffs(&self) -> Vec<Handoff>;
    pub fn handoff(&self, id: &str) -> Option<Handoff>;
    pub fn handoff_transcript(&self, id: &str) -> Option<HandoffTranscript>;
    pub fn start_handoff( self: &Arc<Self>, req: HandoffRequest, origin: Origin, ) -> Result<Handoff, String>;
    pub fn deliver(self: &Arc<Self>, id: &str, event: WorkflowEvent);
    pub fn cancel_handoff(self: &Arc<Self>, id: &str) -> bool;
    pub fn answer_handoff_ask( self: &Arc<Self>, ask_id: &str, choice: Option<usize>, text: Option<String>, actor: AuditActor, ) -> bool;
    pub fn launch_bug_fix_handoff( self: &Arc<Self>, bug: &crate::bugs::Bug, prompt: String, origin: Origin, reply_chat_id: Option<i64>, ) -> Result<Handoff, String>;
}
```

- `answer_handoff_ask` — A human's answer to a workflow `AskHuman`. Returns `false` when nothing was pending.
- `launch_bug_fix_handoff` — Launches a `direct` Middle Manager fix handoff on `mini-harness` / `mini_harness`, persists `fix_handoff_id` on both `BugStore` and `AutoFixCoordinator`, and spawns a completion watcher that verifies `changed_files` against the protected-path deny list.  Caller must already have acquired the single-flight slot via `self.bug_autofix().start_fix_attempt(...)`. On launch failure, this method rolls back the slot and returns the bug to `BugStatus::Open`.

Related server types — [`AdminAgent`](../admin/API.md#adminagent), [`AdminAgentConfig`](../admin/API.md#adminagentconfig), [`AdminCore`](../fleet/API.md#admincore), [`AdminPrincipal`](../admin/API.md#adminprincipal), [`ApproveOutcome`](../admin/API.md#approveoutcome), [`AuditActor`](../fleet/API.md#auditactor), [`AutoFixCoordinator`](../bugs/API.md#autofixcoordinator), [`Bug`](../bugs/API.md#bug), [`BugStore`](../bugs/API.md#bugstore), [`BugsConfig`](../bugs/API.md#bugsconfig), [`DesignConfig`](#designconfig), [`Handoff`](#handoff), [`HandoffRequest`](#handoffrequest), [`HandoffTranscript`](#handofftranscript), [`KnowledgeStore`](../knowledge/API.md#knowledgestore), [`MainAgentStore`](#mainagentstore), [`Origin`](../provision/API.md#origin), [`PendingApprovalView`](../admin/API.md#pendingapprovalview), [`ProjectNoteRing`](#projectnotering), [`ServerDb`](../db/API.md#serverdb), [`SkillDir`](#skilldir), [`UpdateConfig`](../update/API.md#updateconfig).

Workspace types → [crates/harness-agent/API.md#BackendHealth](../../../harness-agent/API.md#toolsroles), [crates/harness-agent/API.md#BackendPreset](../../../harness-agent/API.md#backendpreset), [crates/harness-agent/API.md#CandidateQuotaEval](../../../harness-agent/API.md#accountsweight), [crates/harness-agent/API.md#HarnessSettings](../../../harness-agent/API.md#harnesssettings), [crates/harness-agent/API.md#HistoryEntry](../../../harness-agent/API.md#history-cratehistory), [crates/harness-wire/API.md#MainEventFrame](../../../harness-wire/API.md#maineventframe), [crates/workflow-core/API.md#WorkflowEvent](../../../workflow-core/API.md#enum-workflowevent).

### main_agent::project_notes

[Source](../../src/main_agent/project_notes.rs)

#### NoteOutcome

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteOutcome {
    Ok,
    Error,
    Cancelled,
}
```

#### ProjectNote

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectNote {
    pub project_id: String,
    pub at: u64,
    pub chat_id: i64,
    pub outcome: NoteOutcome,
    pub summary: String,
}
```

#### ProjectNoteRing

```rust
#[derive(Default)]
pub struct ProjectNoteRing { /* opaque */ }
```

```rust
impl ProjectNoteRing {
    pub fn new() -> Self;
    pub fn push(&self, mut note: ProjectNote);
    pub fn render_for_chat(&self, target_chat_id: Option<i64>) -> Option<String>;
}
```

- `render_for_chat` — `None` when there are no notes. Summaries appear only for notes of `target_chat_id`.

### main_agent::schedule

[Source](../../src/main_agent/schedule.rs)

```rust
pub const MAX_SCHEDULES: usize = 32;
pub const MIN_DELAY_SECS: u64 = 10;
pub const MAX_DELAY_SECS: u64;
pub const MIN_INTERVAL_SECS: u64 = 60;
pub const MAX_PROMPT_BYTES: usize = 4096;
```

#### MainSchedule

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MainSchedule {
    pub id: String,
    pub label: String,
    pub prompt: String,
    pub next_fire_unix: u64,
    pub interval_secs: Option<u64>,
    pub reply_chat_id: Option<i64>,
    pub created_by: String,
    #[serde(default = "default_level")]
    pub level: AdminLevel,
    pub created_at: u64,
}
```

#### NewSchedule

```rust
pub struct NewSchedule {
    pub label: String,
    pub prompt: String,
    pub delay_secs: u64,
    pub interval_secs: Option<u64>,
    pub reply_chat_id: Option<i64>,
    pub created_by: String,
    pub level: AdminLevel,
}
```

#### ScheduleStore

```rust
pub struct ScheduleStore { /* opaque */ }
```

```rust
impl ScheduleStore {
    pub fn open(path: PathBuf) -> anyhow::Result<Self>;
    pub fn open_with_db(path: PathBuf, db: Arc<crate::db::ServerDb>) -> anyhow::Result<Self>;
    pub fn list(&self) -> Vec<MainSchedule>;
    pub fn get(&self, id: &str) -> Option<MainSchedule>;
    pub fn create(&self, new: NewSchedule, now: u64) -> anyhow::Result<MainSchedule>;
    pub fn cancel(&self, id: &str) -> anyhow::Result<bool>;
    pub fn next_due(&self, now: u64) -> Option<MainSchedule>;
    pub fn advance(&self, id: &str, now: u64);
}
```

Related server types — [`AdminLevel`](../fleet/API.md#adminlevel), [`ServerDb`](../db/API.md#serverdb).

### main_agent::skills

[Source](../../src/main_agent/skills.rs)

```rust
pub const MAX_PROJECT_SKILLS: usize = 32;
pub const MAX_PROJECT_SKILL_BYTES: usize;
pub fn pushed_for_project(token_store: Option<&Path>, project_id: &str) -> Vec<PushedSkill>;
```

#### SkillView

```rust
#[derive(Debug, Clone, Serialize)]
pub struct SkillView {
    pub name: String,
    pub description: String,
    pub sha256: String,
    pub content: String,
}
```

#### SkillDir

One skills directory: `<store root>/<rel>`.

```rust
pub struct SkillDir { /* opaque */ }
```

```rust
impl SkillDir {
    pub fn main(main_root: &Path) -> Self;
    pub fn project(token_store: Option<&Path>, project_id: &str) -> Option<Self>;
    pub fn index(&self) -> SkillIndex;
    pub fn list(&self) -> Vec<SkillView>;
    pub fn put(&self, name: &str, content: &str) -> Result<SkillView, SkillError>;
    pub fn delete(&self, name: &str) -> Result<bool, SkillError>;
}
```

- `project` — `<data>/projects/<project_id>/skills`; `None` for memory-only servers or a bad id.

Workspace types → [crates/harness-agent/API.md#SkillIndex](../../../harness-agent/API.md#skills-crateskills).

### main_agent::store

[Source](../../src/main_agent/store.rs)

```rust
pub const MEMORY_TOTAL_MAX_BYTES: usize;
pub const MEMORY_ENTRY_MAX_BYTES: usize;
pub fn valid_slug(s: &str) -> bool;
```

#### PersistedAcpSession

Persisted ACP session metadata for restarting the Main Agent via `session/load`.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAcpSession {
    pub session_id: String,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}
```

#### MainAgentStore

```rust
pub struct MainAgentStore { /* opaque */ }
```

```rust
impl MainAgentStore {
    pub fn new(root: PathBuf) -> Self;
    pub fn root(&self) -> &Path;
    pub fn dir(&self, rel: &str) -> anyhow::Result<PathBuf>;
    pub fn write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()>;
    pub fn read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>>;
    pub fn list(&self, rel: &str) -> Vec<String>;
    pub fn history(&self) -> anyhow::Result<HistoryStore>;
    pub fn restrict_history(&self, history: &HistoryStore, session_id: &str);
    pub fn memory_write(&self, name: &str, content: &str) -> anyhow::Result<()>;
    pub fn memory_read(&self, name: &str) -> anyhow::Result<Option<String>>;
    pub fn memory_delete(&self, name: &str) -> anyhow::Result<bool>;
    pub fn memory_all(&self) -> Vec<(String, String)>;
    pub fn memory_snapshot(&self) -> String;
    pub fn save_acp_session(&self, session: &PersistedAcpSession) -> anyhow::Result<()>;
    pub fn load_acp_session(&self) -> anyhow::Result<Option<PersistedAcpSession>>;
    pub fn load_matching_acp_session( &self, backend: &str, account: Option<&str>, ) -> Option<PersistedAcpSession>;
    pub fn clear_acp_session(&self);
    pub fn artifact_path(design_id: &str, key: &ArtifactKey) -> anyhow::Result<String>;
}
```

- `load_matching_acp_session` — Returns the persisted ACP session only when it matches `(backend, account)`.

Workspace types → [crates/workflow-core/API.md#ArtifactKey](../../../workflow-core/API.md#enum-artifactkey), [crates/harness-agent/API.md#HistoryStore](../../../harness-agent/API.md#history-cratehistory).

### main_agent::tools

[Source](../../src/main_agent/tools.rs)

```rust
pub const MAIN_TOOL_NAMES: &[&str]; // re-exported from crate::ops::MAIN_TOOL_NAMES
pub fn main_tool_names() -> impl Iterator<Item = &'static str>;
pub fn is_main_tool(name: &str) -> bool;
pub fn worker_proxy_schemas() -> Vec<Value>;
pub fn main_tool_schemas() -> Vec<Value>;
pub fn required_approval(name: &str, args: &Value) -> Option<AdminLevel>;
```

Thin wrapper over [`crate::ops`](../../API.md#ops): `MAIN_TOOL_NAMES`, `main_tool_names`, `is_main_tool`, `main_tool_schemas`, and `required_approval` (via `ops::main_orchestration_required_approval`) delegate to `ops`, while `worker_proxy_schemas()` generates `worker_<name>` schemas from `harness_core::tools::remote_workspace_tools()`. `MAIN_DIRECTIVE` (`LazyLock` via `render_main_directive` in `main_agent/mod.rs`) renders tool lists from `main_tool_names()` alongside `worker_*` proxy names, `harness_agent::backends::selection::EXTERNAL_CLI_EXAMPLES`, and the Middle Manager subagent role list from `SUBAGENT_ROLES` (excluding `ROLE_CUSTOM`). `MainApprovalMode::allows` delegates to `ops::main_mode_allows` (`AutoModePolicy::Covered` by default; `ExcludedFromAutoAll` keeps human gates on `admin_tokens`, `provision`, `update_request`, unregistered `tg_send` recipients and `tg_contacts` `add` under `AutoAll`), and under Admin-enabled `MainApprovalMode::FullAuto`, `provision(action="request")` also auto-approves the newly created request under the enabling Admin principal (leaving prior `PendingHuman` requests pending).

Related server types — [`AdminLevel`](../fleet/API.md#adminlevel).

### main_agent::workflow

[Source](../../src/main_agent/workflow.rs)

#### PanelistConfig

One `[[design.panels.<name>.panelist]]`.

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PanelistConfig {
    pub id: String,
    pub target: String,
    pub fallback: Vec<String>,
    pub reasoning: Option<String>,
}
```

#### PanelConfig

One `[design.panels.<name>]`.

```rust
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PanelConfig {
    pub cfg: LoopCfg,
    pub budget: Budget,
    pub grounding_project: bool,
    pub panelists: Vec<PanelistConfig>,
}
```

#### DesignConfig

Operator-only design configuration from `serve.toml`.

```rust
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DesignConfig {
    pub panels: BTreeMap<String, PanelConfig>,
    pub custom_backends: BTreeMap<String, CustomBackendSpec>,
}
```

```rust
impl DesignConfig {
    pub fn validate(&self) -> anyhow::Result<()>;
}
```

#### HandoffState

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffState {
    Running,
    AwaitingHuman,
    Done,
    Failed,
    Cancelled,
}
```

```rust
impl HandoffState {
    pub fn is_terminal(self) -> bool;
}
```

#### PendingAsk

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingAsk {
    pub ask_id: String,
    pub question: String,
    pub options: Vec<String>,
    pub expires_at: u64,
}
```

#### Handoff

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Handoff {
    pub id: String,
    pub workflow: String,
    pub project_id: Option<String>,
    pub title: String,
    pub panel: Option<String>,
    pub state: HandoffState,
    pub workflow_state: Value,
    pub outcome: Option<Outcome>,
    pub asks: Vec<PendingAsk>,
    pub outstanding: Vec<WorkflowStep>,
    pub origin: Origin,
    #[serde(default)]
    pub reply_chat_id: Option<i64>,
    #[serde(default)]
    pub last_report_changed_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    pub created_at: u64,
    pub updated_at: u64,
}
```

#### HandoffTranscript

Persisted execution diagnostics and redacted raw output for one Middle Manager run.

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HandoffTranscript {
    pub handoff_id: String,
    pub project_id: Option<String>,
    pub session_id: Option<String>,
    pub resumed_from: Option<String>,
    pub retried_fresh_session: bool,
    pub stop_reason: Option<String>,
    pub duration_ms: Option<u64>,
    pub dropped_events: u64,
    pub task_error: Option<String>,
    pub report_source: Option<String>,
    pub report_error: Option<String>,
    pub blocked_tools: Vec<String>,
    pub errors: Vec<String>,
    pub tool_trace: Vec<String>,
    pub raw_output: String,
    pub recorded_at: u64,
}
```

#### HandoffRequest

Fields a model may supply. Permission, escape policy and targets are not among them.

```rust
#[derive(Debug, Clone, Default, Deserialize)]
pub struct HandoffRequest {
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub title: String,
    pub spec: String,
    #[serde(default)]
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub workflow: Option<String>,
    #[serde(default)]
    pub panel: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}
```

Related server types — [`Origin`](../provision/API.md#origin).

Workspace types → [crates/harness-agent/API.md#CustomBackendSpec](../../../harness-agent/API.md#other-types), [crates/workflow-core/API.md#LoopCfg](../../../workflow-core/API.md#configuration-types-design_looptypes), [crates/workflow-core/API.md#Outcome](../../../workflow-core/API.md#enum-outcome), [crates/workflow-core/API.md#WorkflowStep](../../../workflow-core/API.md#enum-workflowstep).

