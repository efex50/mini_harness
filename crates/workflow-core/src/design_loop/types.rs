use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{DEFAULT_MAX_ROUNDS, DesignPromptConfig};
use crate::{AgentTarget, AgentUsage};

// ---------------------------------------------------------------------------------------------
// Configuration and input
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuorumMode {
    #[default]
    #[serde(alias = "2/3")]
    TwoThirds,
    Unanimous,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoundMode {
    #[default]
    Parallel,
    Sequential,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnUnavailable {
    #[default]
    Pause,
    Drop,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChairSpec {
    #[default]
    Initiator,
    Main,
    Manager,
    /// That panelist edits and loses its vote.
    Panelist(String),
    /// Path 2: a configured `backend/model`.
    Model(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoopCfg {
    pub max_rounds: u32,
    pub quorum_mode: QuorumMode,
    pub min_voters: u32,
    pub mode: RoundMode,
    pub on_unavailable: OnUnavailable,
    pub chair: ChairSpec,
}

impl Default for LoopCfg {
    fn default() -> Self {
        Self {
            max_rounds: DEFAULT_MAX_ROUNDS,
            quorum_mode: QuorumMode::default(),
            min_voters: 2,
            mode: RoundMode::default(),
            on_unavailable: OnUnavailable::default(),
            chair: ChairSpec::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Budget {
    pub per_call_timeout_secs: u64,
    pub max_calls: u32,
    pub max_tokens: Option<u64>,
    pub max_cost_usd: Option<f64>,
    pub calls_used: u32,
    pub tokens_used: u64,
    pub cost_used_usd: f64,
    pub warned: bool,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            per_call_timeout_secs: 600,
            max_calls: 40,
            max_tokens: None,
            max_cost_usd: None,
            calls_used: 0,
            tokens_used: 0,
            cost_used_usd: 0.0,
            warned: false,
        }
    }
}

impl Budget {
    pub(super) fn charge(&mut self, usage: &AgentUsage) {
        self.tokens_used = self
            .tokens_used
            .saturating_add(usage.tokens_in)
            .saturating_add(usage.tokens_out);
        if usage.cost_usd.is_finite() && usage.cost_usd > 0.0 {
            self.cost_used_usd += usage.cost_usd;
        }
    }

    pub(super) fn allows(&self, calls: u32) -> bool {
        self.calls_used.saturating_add(calls) <= self.max_calls
            && self.max_tokens.is_none_or(|m| self.tokens_used < m)
            && self.max_cost_usd.is_none_or(|m| self.cost_used_usd < m)
    }

    pub(super) fn near_limit(&self) -> bool {
        u64::from(self.calls_used) * 5 >= u64::from(self.max_calls) * 4
            || self
                .max_tokens
                .is_some_and(|m| self.tokens_used >= m / 5 * 4)
            || self
                .max_cost_usd
                .is_some_and(|m| self.cost_used_usd >= m * 0.8)
    }

    /// Human-approved "+50%".
    pub(super) fn extend(&mut self) {
        self.max_calls = self
            .calls_used
            .max(self.max_calls)
            .saturating_add((self.max_calls / 2).max(10));
        if let Some(m) = self.max_tokens {
            let base = m.max(self.tokens_used);
            self.max_tokens = Some(base.saturating_add((m / 2).max(1)));
        }
        if let Some(m) = self.max_cost_usd {
            self.max_cost_usd = Some(m.max(self.cost_used_usd) + (m / 2.0).max(1.0));
        }
        self.warned = false;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PanelistSpec {
    pub id: String,
    pub spec_ref: String,
}

fn default_initiator() -> AgentTarget {
    AgentTarget::Main
}

/// `WorkflowCtx::input` for `design_loop`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesignLoopInput {
    pub brief: String,
    pub panelists: Vec<PanelistSpec>,
    #[serde(default = "default_initiator")]
    pub initiator: AgentTarget,
    #[serde(default)]
    pub cfg: LoopCfg,
    #[serde(default)]
    pub budget: Budget,
    #[serde(default)]
    pub prompt_config: Option<DesignPromptConfig>,
}

// ---------------------------------------------------------------------------------------------
// Turn payloads
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approve,
    RequestChanges,
    Comment,
    Abstain,
    Escalate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueSeverity {
    Blocking,
    NonBlocking,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckedSection {
    pub section: String,
    #[serde(default)]
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Alternative {
    pub label: String,
    #[serde(default)]
    pub tradeoff: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewIssue {
    pub severity: IssueSeverity,
    #[serde(default)]
    pub section: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub proposed_text: Option<String>,
    #[serde(default)]
    pub alternatives: Vec<Alternative>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateAction {
    Verify,
    Reopen,
    Withdraw,
    Insist,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueUpdate {
    pub id: String,
    pub action: UpdateAction,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Escalation {
    pub question: String,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesignReviewPayload {
    pub call_id: String,
    pub draft_sha: String,
    pub verdict: Verdict,
    #[serde(default)]
    pub checked: Vec<CheckedSection>,
    #[serde(default)]
    pub issues: Vec<NewIssue>,
    #[serde(default)]
    pub issue_updates: Vec<IssueUpdate>,
    #[serde(default)]
    pub escalation: Option<Escalation>,
    #[serde(default)]
    pub notes_to_self: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispositionAction {
    Accepted,
    Rejected,
    NeedsHuman,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Disposition {
    pub id: String,
    pub action: DispositionAction,
    #[serde(default)]
    pub rationale: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesignEditPayload {
    pub base_sha: String,
    pub draft_markdown: String,
    #[serde(default)]
    pub dispositions: Vec<Disposition>,
    #[serde(default)]
    pub changelog: String,
}

// ---------------------------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueState {
    Open,
    Addressed,
    Disputed,
    NeedsHuman,
    Closed,
    Decided,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub id: String,
    pub severity: IssueSeverity,
    pub state: IssueState,
    /// Real panelist id. Anonymized only in peer-facing prompts.
    pub raiser: String,
    pub round: u32,
    pub section: String,
    pub title: String,
    pub body: String,
    pub evidence: Vec<String>,
    pub proposed_text: Option<String>,
    pub alternatives: Vec<Alternative>,
    /// Options of an `escalate` verdict.
    pub escalation_options: Vec<String>,
    pub chair_rationale: Option<String>,
    pub addressed_rev: Option<u32>,
    pub reopen_count: u32,
}

impl Issue {
    pub(super) fn unresolved(&self) -> bool {
        !matches!(self.state, IssueState::Closed | IssueState::Decided)
    }

    pub(super) fn blocks(&self) -> bool {
        self.severity == IssueSeverity::Blocking && self.unresolved()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub id: String,
    pub issue_id: Option<String>,
    pub choice: String,
    pub note: Option<String>,
    pub by: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    pub issues: Vec<Issue>,
    pub decisions: Vec<Decision>,
}

impl Ledger {
    pub fn open_blocking(&self) -> usize {
        self.issues.iter().filter(|i| i.blocks()).count()
    }

    pub fn needs_human(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.state == IssueState::NeedsHuman)
            .count()
    }

    pub(super) fn get_mut(&mut self, id: &str) -> Option<&mut Issue> {
        self.issues.iter_mut().find(|i| i.id == id)
    }

    pub(super) fn decide(
        &mut self,
        issue_id: Option<String>,
        choice: String,
        note: Option<String>,
    ) {
        if let Some(issue) = issue_id.as_deref().and_then(|id| self.get_mut(id)) {
            issue.state = IssueState::Decided;
        }
        self.decisions.push(Decision {
            id: format!("D-{}", self.decisions.len() + 1),
            issue_id,
            choice,
            note,
            by: "human".into(),
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevMeta {
    pub rev: u32,
    pub sha: String,
    pub round: u32,
    pub changelog: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoteRecord {
    pub round: u32,
    pub rev_sha: String,
    pub verdict: Verdict,
    /// This vote's `checked[]` met the configured `min_coverage_pct` of top-level sections.
    pub substantive_pass: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelistState {
    pub id: String,
    pub spec_ref: String,
    pub effective_target: Option<String>,
    pub dropped: bool,
    pub notes_to_self: String,
    pub last_vote: Option<VoteRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AwaitReason {
    Issue {
        issue_id: String,
    },
    /// Stalemate or round cap with nothing left to decide issue by issue.
    Stalled {
        why: String,
    },
    Budget,
    Unavailable {
        panelist: String,
    },
    ChairFailed {
        detail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resume {
    Draft,
    Review { round: u32 },
    Integrate { round: u32 },
    Freeze,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Drafting,
    Reviewing {
        round: u32,
    },
    Integrating {
        round: u32,
    },
    Freeze,
    AwaitHuman {
        ask_id: String,
        reason: AwaitReason,
        resume: Resume,
    },
    Adopting,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HumanAction {
    Decide,
    Continue,
    FinalizeDraft,
    Retry,
    Drop,
    Adopt,
    SaveOnly,
    Reopen,
    Abort,
}

/// The outstanding `AskHuman`; `actions[i]` is the meaning of `options[i]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAsk {
    pub ask_id: String,
    pub deadline_ms: u64,
    pub options: Vec<String>,
    pub actions: Vec<HumanAction>,
}

/// Bookkeeping for the current review round.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoundState {
    pub round: u32,
    /// `call_id -> panelist id`.
    pub pending: BTreeMap<String, String>,
    pub done: BTreeSet<String>,
    pub attempts: BTreeMap<String, u32>,
    /// Validation error of a panelist's first invalid output.
    pub invalid: BTreeMap<String, String>,
    pub unavailable: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChairState {
    pub pending: Option<String>,
    pub calls: u32,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesignLoopState {
    pub id: String,
    pub now_ms: u64,
    pub brief: String,
    pub cfg: LoopCfg,
    pub budget: Budget,
    #[serde(default)]
    pub prompt_config: DesignPromptConfig,
    pub chair: AgentTarget,
    pub phase: Phase,
    /// Voting panelists only; a panelist acting as Chair is not listed.
    pub panelists: Vec<PanelistState>,
    pub draft: String,
    pub current_rev: u32,
    pub current_sha: String,
    pub rc_sha: Option<String>,
    pub revisions: Vec<RevMeta>,
    pub ledger: Ledger,
    pub round: u32,
    pub round_limit: u32,
    pub round_state: RoundState,
    pub chair_state: ChairState,
    /// `(draft sha, blocking issue ids)` at the end of each review round.
    pub signatures: Vec<(String, Vec<String>)>,
    pub main_notes: Vec<String>,
    pub ask: Option<PendingAsk>,
    pub asks: u32,
    pub final_sha: Option<String>,
}
