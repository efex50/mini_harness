//! Revision-bound multi-model design review (`docs/archive/design_loop_plan.md`).
//!
//! One non-voting Chair edits a single living draft; panelists vote on its exact SHA-256 through
//! validated payloads; a harness-owned ledger tracks every objection. The whole machine is
//! [`DesignLoopState`], persisted as JSON between events.

mod convergence;
mod parse;
mod state;
mod types;

pub use convergence::{converged, quorum};
pub use parse::{parse_fenced_edit, parse_fenced_review};
pub use state::DesignPromptConfig;
pub use types::*;

use serde_json::Value;

use self::state::artifact;
use crate::{ArtifactKey, Outcome, Workflow, WorkflowCtx, WorkflowEvent, WorkflowStep};

// Names the test module picks up through `use super::*`.
#[cfg(test)]
use self::state::data;
#[cfg(test)]
use crate::{
    AgentCall, AgentOutcome, AgentTarget, AgentUsage, ToolGrant, sha256_bytes, sha256_hex,
};

pub const DEFAULT_MAX_ROUNDS: u32 = 5;
pub const HARD_MAX_ROUNDS: u32 = 8;
pub const MAX_REVIEW_BYTES: usize = 16 * 1024;
pub const MAX_DRAFT_BYTES: usize = 128 * 1024;
/// Envelope cap for an edit payload: the draft plus JSON escaping and dispositions.
const MAX_EDIT_BYTES: usize = 4 * MAX_DRAFT_BYTES;
const MAX_TITLE_CHARS: usize = 120;
const MAX_TEXT_BYTES: usize = 2 * 1024;
const MAX_PROPOSED_BYTES: usize = 4 * 1024;
const ASK_TTL_SECS: u64 = 86_400;

#[derive(Debug, Clone, Copy, Default)]
pub struct DesignLoop;

impl Workflow for DesignLoop {
    fn name(&self) -> &'static str {
        "design_loop"
    }

    fn start(&self, ctx: &WorkflowCtx) -> (Value, Vec<WorkflowStep>) {
        let mut state = match DesignLoopState::new(ctx) {
            Ok(state) => state,
            Err(reason) => {
                return (
                    Value::Null,
                    vec![WorkflowStep::Done(Outcome::Failed { reason })],
                );
            }
        };
        let mut steps = Vec::new();
        artifact(
            &mut steps,
            ArtifactKey::Brief,
            state.brief.clone().into_bytes(),
        );
        state.call_chair(&mut steps, Resume::Draft);
        match crate::serialize_state(self.name(), &state) {
            Ok(value) => (value, steps),
            Err((err_state, fail_step)) => (err_state, vec![fail_step]),
        }
    }

    fn on_event(&self, state: &mut Value, ev: WorkflowEvent) -> Vec<WorkflowStep> {
        let mut typed: DesignLoopState = match serde_json::from_value(state.clone()) {
            Ok(typed) => typed,
            Err(e) => {
                let reason = format!("corrupt design_loop state: {e}");
                return vec![WorkflowStep::Done(Outcome::Failed { reason })];
            }
        };
        let steps = typed.handle(ev);
        match crate::serialize_state(self.name(), &typed) {
            Ok(value) => {
                *state = value;
                steps
            }
            Err((err_state, fail_step)) => {
                *state = err_state;
                vec![fail_step]
            }
        }
    }
}

#[cfg(test)]
mod tests;
