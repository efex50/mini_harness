<!-- synced_at: e13b42b -->
# workflow-core — API

Public contract, verified from `crates/workflow-core/src`. Everything is re-exported at the crate
root except where a module path is given. `pub(crate)` helpers, private fields and test helpers are
excluded. Types defined in another crate are linked as `→ crates/<x>/API.md#Type`.

Conventions: most enums are `#[serde(rename_all = "snake_case")]`; payload structs use
`#[serde(deny_unknown_fields)]` unless noted.

## Crate root (`src/lib.rs`)

### `trait Workflow`
```rust
pub trait Workflow: Send + Sync {
    fn name(&self) -> &'static str;
    fn start(&self, ctx: &WorkflowCtx) -> (Value, Vec<WorkflowStep>);
    fn on_event(&self, state: &mut Value, ev: WorkflowEvent) -> Vec<WorkflowStep>;
}
```
- `Send + Sync` required. `start` returns the serialized initial state plus effects; `on_event`
  mutates the JSON state in place and returns effects.

### `struct WorkflowCtx`
```rust
pub struct WorkflowCtx { pub id: String, pub now_ms: u64, pub input: Value }
```
Derives `Debug, Clone, PartialEq, Serialize, Deserialize`. `input` is the workflow-specific input.

### `enum WorkflowStep`
```rust
pub enum WorkflowStep {
    PromptManager(String),
    PromptMain(String),
    AskHuman { ask_id: String, question: String, options: Vec<String>, ttl_secs: u64 },
    RunAgents(Vec<AgentCall>),
    WriteArtifact { key: ArtifactKey, bytes: Vec<u8>, sha256: [u8; 32] },
    Emit(ProgressNote),
    Wait,
    Done(Outcome),
}
```
`Done` is terminal. `RunAgents` may run concurrently; deliver exactly one `AgentResult` per
`call_id`. `WriteArtifact` is confirmed by `ArtifactWritten`.

### `struct AgentCall`
```rust
pub struct AgentCall {
    pub call_id: String, pub target: AgentTarget, pub prompt: String,
    pub tools: ToolGrant, pub output: OutputContract, pub timeout_secs: u64,
}
```

### `enum AgentTarget`
```rust
pub enum AgentTarget {
    Main, Manager,
    ChairIsolated { initiator: Box<AgentTarget> },
    Panelist { id: String, spec_ref: String },
}
```
`ChairIsolated`: a snapshot/fork seeded from `initiator`; never resume/mutate the initiator's live
session. `spec_ref` resolves only against operator configuration.

### `enum ToolGrant`
`None | ReadOnly | DesignReview | DesignEdit` (`Copy`).

### `enum OutputContract`
`ToolCall(String)` (validated tool input; fenced block of the same name is fallback) |
`Fenced(String)` | `Text`.

### `enum ArtifactKey`
```rust
pub enum ArtifactKey {
    Brief, Draft(u32), Ledger,
    Review { round: u32, panelist: String }, Final,
}
```
Derives `Ord`; usable as a sorted key.

### `struct ProgressNote`
```rust
pub struct ProgressNote { pub phase: String, pub summary: String }
```

### `enum Outcome`
```rust
pub enum Outcome {
    Completed { summary: String },
    Adopted { sha256: String, artifact_key: ArtifactKey, summary: String },
    SavedOnly { sha256: String, artifact_key: ArtifactKey },
    Cancelled { reason: String },
    Failed { reason: String },
}
```

### `enum WorkflowEvent`
```rust
pub enum WorkflowEvent {
    ManagerReport(Value),
    HumanReply { ask_id: String, choice: Option<usize>, text: Option<String>, now_ms: u64 },
    MainNote(String),
    Timeout { now_ms: u64 },
    AgentResult { call_id: String, now_ms: u64, outcome: AgentOutcome },
    ArtifactWritten { key: ArtifactKey, ok: bool },
    Cancel,
}
```

### `enum AgentOutcome`
```rust
pub enum AgentOutcome {
    Ok { payload: Value, text_tail: String, usage: AgentUsage, effective_target: String },
    Failed { kind: FailKind, detail: String },
}
```
`payload` is validated tool-call input, or `null` to fall back to the fenced block in `text_tail`.
`Failed` is reported only after the executor's fallback chain is exhausted.

### `enum FailKind`
`Quota | Timeout | InvalidOutput | BackendCrash | Unavailable`.

### `struct AgentUsage`
```rust
pub struct AgentUsage { pub tokens_in: u64, pub tokens_out: u64, pub cost_usd: f64 }
```
`Default` available.

### `struct WorkflowRegistry`
```rust
pub struct WorkflowRegistry(/* private BTreeMap<&'static str, Arc<dyn Workflow>> */);
impl WorkflowRegistry {
    pub fn new() -> Self;
    pub fn with_builtins() -> Self;
    pub fn register(&mut self, workflow: Arc<dyn Workflow>);
    pub fn get(&self, name: &str) -> Option<Arc<dyn Workflow>>;
    pub fn names(&self) -> Vec<&'static str>;
}
```
`with_builtins()` registers `direct` and `design_loop`. `register` replaces an entry with the same
`name()`; `names()` is sorted (BTreeMap order). `Default` = `new()`.

### Hashing
```rust
pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32];
pub fn sha256_hex(bytes: &[u8]) -> String; // lowercase hex
```

## Module `direct` (`src/direct.rs`)

### `struct Direct`
```rust
pub struct Direct; // Copy, Default
impl Workflow for Direct { /* name() == "direct" */ }
```
`ctx.input` is either a plain JSON string (the spec) or a `DirectInput` object.

### `struct DirectInput`
```rust
#[serde(deny_unknown_fields)]
pub struct DirectInput {
    pub title: String, pub spec: String, pub acceptance: Vec<String>,
    #[serde(default)] pub orchestration: OrchestrationPromptParams,
}
```
`Default` (`title`/`acceptance` empty, `orchestration` defaults to `OrchestrationPromptParams::default()`). `spec` is the task text.

### `struct OrchestrationPromptParams`
```rust
#[serde(default, deny_unknown_fields)]
pub struct OrchestrationPromptParams {
    pub subagent_tool: String,
    pub roles: Vec<String>,
    pub external_cli_policy: String,
}
```
`Default`: `subagent_tool = "subagent"`, `roles = ["fast", "designer", "coder", "advisor", "research"]`, and the built-in external-CLI policy. Caller-injected facts for `orchestration_instructions`.

### `enum ReportStatus`
`Done | Partial | Blocked | Failed`.

### `struct HandoffReport`
```rust
#[serde(deny_unknown_fields)]
pub struct HandoffReport {
    pub status: ReportStatus, pub summary: String,
    pub changed_files: Vec<String>, pub tests: Value, pub open_questions: Vec<String>, pub question_options: Vec<String>,
}
```
`changed_files`/`open_questions`/`question_options` default to empty; the ask offers `question_options` (at most 6), then "Use your best judgement" and "Cancel"; `tests` is free-form JSON.

### `enum ReportSource`
`FencedHandoffReport | FallbackJsonFence | FallbackTrailingJson`.
```rust
impl ReportSource { pub fn as_str(self) -> &'static str;
/* "fenced_handoff_report" | "fallback_json_fence" | "fallback_trailing_json" */ }
```

### `struct ExtractedReport`
```rust
pub struct ExtractedReport { pub report: HandoffReport, pub raw_value: Value, pub source: ReportSource }
```

### `enum ReportExtractError`
```rust
pub enum ReportExtractError {
    EmptyOutput,
    Oversized { bytes: usize, max_bytes: usize },
    InvalidJson { source_label: &'static str, error: String, raw_block: String },
    InvalidSchema { source_label: &'static str, error: String, raw_block: String },
    MissingReport,
}
```
Implements `Display + std::error::Error`.

### `fn extract_report_from_text`
```rust
pub fn extract_report_from_text(text: &str) -> Result<ExtractedReport, ReportExtractError>;
```
Pass order: explicit `handoff_report` fence (last wins) → `json`/unlabeled fence (last to first) →
trailing bare JSON object. Explicit `handoff_report`/schema errors are returned; fallback failures
are skipped. Report size cap is 32 KiB.

### Constants and prompt helpers
```rust
pub const ORCHESTRATION_INSTRUCTIONS: &str; // default ## Orchestration Rules section
pub fn orchestration_instructions(params: &OrchestrationPromptParams) -> String;
pub fn report_instructions() -> &'static str; // cached ## Final Report Format from CANONICAL_REPORT_KEYS and ReportStatus::ALL
```
`orchestration_instructions` renders `## Orchestration Rules` deterministically from `params` (LF-only, falling back to defaults when `subagent_tool` or `external_cli_policy` is blank). `report_instructions()` replaces a static `REPORT_INSTRUCTIONS` constant and caches the generated section via `OnceLock`.

## Module `design_loop` (`src/design_loop.rs`, re-exported)

### `struct DesignLoop`
```rust
pub struct DesignLoop; // Copy, Default
impl Workflow for DesignLoop { /* name() == "design_loop" */ }
```

### Constants
```rust
pub const DEFAULT_MAX_ROUNDS: u32 = 5;
pub const HARD_MAX_ROUNDS: u32 = 8;
pub const MAX_REVIEW_BYTES: usize = 16 * 1024;
pub const MAX_DRAFT_BYTES: usize = 128 * 1024;
```

### Consensus (`design_loop::convergence`)
```rust
pub fn quorum(mode: QuorumMode, active_voters: usize) -> usize;
pub fn converged(state: &DesignLoopState) -> bool;
```
`quorum`: `TwoThirds` = `max(2, ceil(2n/3))`, `Unanimous` = `n`. `converged` requires
`Phase::Reviewing`, no open blocking issues, no `needs_human`, `current_rev >= 2`, every active
panelist's last vote matching `current_sha` with `substantive_pass`, and enough `Approve`s.
`Abstain` never counts.

### Fenced payloads (`design_loop::parse`)
```rust
pub fn parse_fenced_review(text: &str) -> Result<DesignReviewPayload, String>;
pub fn parse_fenced_edit(text: &str) -> Result<DesignEditPayload, String>;
```
Both take the last fenced block (`design_review` / `design_edit`), reject unterminated blocks and
enforce `MAX_REVIEW_BYTES` / edit-envelope and `MAX_DRAFT_BYTES` caps.

### Configuration types (`design_loop::types`)
```rust
pub enum QuorumMode { TwoThirds /* default, alias "2/3" */, Unanimous }
pub enum RoundMode { Parallel /* default */, Sequential }
pub enum OnUnavailable { Pause /* default */, Drop }
pub enum ChairSpec { Initiator /* default */, Main, Manager, Panelist(String), Model(String) }

#[serde(default, deny_unknown_fields)]
pub struct LoopCfg {
    pub max_rounds: u32, pub quorum_mode: QuorumMode, pub min_voters: u32,
    pub mode: RoundMode, pub on_unavailable: OnUnavailable, pub chair: ChairSpec,
}
#[serde(default, deny_unknown_fields)]
pub struct Budget {
    pub per_call_timeout_secs: u64, pub max_calls: u32,
    pub max_tokens: Option<u64>, pub max_cost_usd: Option<f64>,
    pub calls_used: u32, pub tokens_used: u64, pub cost_used_usd: f64, pub warned: bool,
}
#[serde(deny_unknown_fields)]
pub struct PanelistSpec { pub id: String, pub spec_ref: String }
#[serde(deny_unknown_fields)]
pub struct DesignLoopInput {
    pub brief: String, pub panelists: Vec<PanelistSpec>,
    pub initiator: AgentTarget, // default Main
    pub cfg: LoopCfg, pub budget: Budget,
    #[serde(default)]
    pub prompt_config: Option<DesignPromptConfig>,
}
```
`LoopCfg` defaults: `max_rounds = DEFAULT_MAX_ROUNDS`, `TwoThirds`, `min_voters = 2`, `Parallel`,
`Pause`, `Initiator`. `Budget` defaults: 600 s/call, 40 calls, no token/cost cap, zero usage,
`warned = false`.

### `struct DesignPromptConfig`

```rust
#[serde(default, deny_unknown_fields)]
pub struct DesignPromptConfig {
    pub review_tool: String,
    pub edit_tool: String,
    pub min_coverage_pct: u8,
}
```

Import as `workflow_core::design_loop::DesignPromptConfig`. Defaults are `design_review`,
`design_edit`, and `60`. Omitted or `null` input configuration uses these defaults. Tool names
are trimmed, and blank names fall back to their defaults. The workflow persists the supplied
configuration and uses it for Chair and reviewer prompts and their tool-call contracts.
`min_coverage_pct` controls the threshold stated in the review prompt. The substantive-vote check
uses 60%, and the built-in fenced payload parsers accept the default labels.

### Turn payloads (`design_loop::types`)
```rust
pub enum Verdict { Approve, RequestChanges, Comment, Abstain, Escalate }
pub enum IssueSeverity { Blocking, NonBlocking }
#[serde(deny_unknown_fields)] pub struct CheckedSection { pub section: String, pub evidence: Vec<String> }
#[serde(deny_unknown_fields)] pub struct Alternative { pub label: String, pub tradeoff: String }
#[serde(deny_unknown_fields)]
pub struct NewIssue {
    pub severity: IssueSeverity, pub section: String, pub title: String, pub body: String,
    pub evidence: Vec<String>, pub proposed_text: Option<String>, pub alternatives: Vec<Alternative>,
}
pub enum UpdateAction { Verify, Reopen, Withdraw, Insist }
#[serde(deny_unknown_fields)] pub struct IssueUpdate { pub id: String, pub action: UpdateAction, pub note: String }
#[serde(deny_unknown_fields)] pub struct Escalation { pub question: String, pub options: Vec<String> }
#[serde(deny_unknown_fields)]
pub struct DesignReviewPayload {
    pub call_id: String, pub draft_sha: String, pub verdict: Verdict,
    pub checked: Vec<CheckedSection>, pub issues: Vec<NewIssue>,
    pub issue_updates: Vec<IssueUpdate>, pub escalation: Option<Escalation>, pub notes_to_self: String,
}
pub enum DispositionAction { Accepted, Rejected, NeedsHuman }
#[serde(deny_unknown_fields)]
pub struct Disposition { pub id: String, pub action: DispositionAction, pub rationale: String }
#[serde(deny_unknown_fields)]
pub struct DesignEditPayload {
    pub base_sha: String, pub draft_markdown: String,
    pub dispositions: Vec<Disposition>, pub changelog: String,
}
```

### State types (`design_loop::types`)
```rust
pub enum IssueState { Open, Addressed, Disputed, NeedsHuman, Closed, Decided }
pub struct Issue {
    pub id: String, pub severity: IssueSeverity, pub state: IssueState,
    pub raiser: String, pub round: u32, pub section: String, pub title: String, pub body: String,
    pub evidence: Vec<String>, pub proposed_text: Option<String>,
    pub alternatives: Vec<Alternative>, pub escalation_options: Vec<String>,
    pub chair_rationale: Option<String>, pub addressed_rev: Option<u32>, pub reopen_count: u32,
}
pub struct Decision { pub id: String, pub issue_id: Option<String>, pub choice: String, pub note: Option<String>, pub by: String }
pub struct Ledger { pub issues: Vec<Issue>, pub decisions: Vec<Decision> } // Default
impl Ledger {
    pub fn open_blocking(&self) -> usize;
    pub fn needs_human(&self) -> usize;
}
pub struct RevMeta { pub rev: u32, pub sha: String, pub round: u32, pub changelog: String }
pub struct VoteRecord { pub round: u32, pub rev_sha: String, pub verdict: Verdict, pub substantive_pass: bool, pub reason: Option<String> }
pub struct PanelistState { pub id: String, pub spec_ref: String, pub effective_target: Option<String>, pub dropped: bool, pub notes_to_self: String, pub last_vote: Option<VoteRecord> }
pub enum AwaitReason {
    Issue { issue_id: String }, Stalled { why: String }, Budget,
    Unavailable { panelist: String }, ChairFailed { detail: String },
}
pub enum Resume { Draft, Review { round: u32 }, Integrate { round: u32 }, Freeze }
pub enum Phase {
    Drafting, Reviewing { round: u32 }, Integrating { round: u32 }, Freeze,
    AwaitHuman { ask_id: String, reason: AwaitReason, resume: Resume }, Adopting, Done,
}
pub enum HumanAction { Decide, Continue, FinalizeDraft, Retry, Drop, Adopt, SaveOnly, Reopen, Abort }
pub struct PendingAsk { pub ask_id: String, pub deadline_ms: u64, pub options: Vec<String>, pub actions: Vec<HumanAction> }
pub struct RoundState { pub round: u32, pub pending: BTreeMap<String, String>, pub done: BTreeSet<String>, pub attempts: BTreeMap<String, u32>, pub invalid: BTreeMap<String, String>, pub unavailable: BTreeMap<String, String> }
pub struct ChairState { pub pending: Option<String>, pub calls: u32, pub error: Option<String> }
pub struct DesignLoopState {
    pub id: String, pub now_ms: u64, pub brief: String, pub cfg: LoopCfg, pub budget: Budget,
    #[serde(default)]
    pub prompt_config: DesignPromptConfig,
    pub chair: AgentTarget, pub phase: Phase, pub panelists: Vec<PanelistState>,
    pub draft: String, pub current_rev: u32, pub current_sha: String, pub rc_sha: Option<String>,
    pub revisions: Vec<RevMeta>, pub ledger: Ledger, pub round: u32, pub round_limit: u32,
    pub round_state: RoundState, pub chair_state: ChairState,
    pub signatures: Vec<(String, Vec<String>)>, pub main_notes: Vec<String>,
    pub ask: Option<PendingAsk>, pub asks: u32, pub final_sha: Option<String>,
}
impl DesignLoopState {
    pub fn new(ctx: &WorkflowCtx) -> Result<Self, String>;
}
```
`Action`s: `actions[i]` is the meaning of `options[i]` in a `PendingAsk`.
Persisted state that omits `prompt_config` loads with `DesignPromptConfig::default()`.

## Error conditions & preconditions

- `Direct::start` / `DesignLoop::start` return `WorkflowStep::Done(Outcome::Failed { reason })` on
  invalid input (state is `Value::Null`).
- `on_event` on unparseable state returns `Done(Failed { reason: "corrupt ... state: ..." })`.
- `DesignLoopState::new` errors: invalid input JSON, invalid/duplicate panelist id, chair panelist
  not in the panel, or fewer voting panelists than `min_voters`.
- All workflows are `Send + Sync`; no locks or async requirements.
