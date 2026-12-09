//! Built-in `"direct"` workflow: one handoff envelope to the Middle Manager, one strict report.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Outcome, Workflow, WorkflowCtx, WorkflowEvent, WorkflowStep};

const MAX_REPORT_BYTES: usize = 32 * 1024;
const ASK_TTL_SECS: u64 = 86_400;

/// `ctx.input` is either a plain string (the spec) or this object.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectInput {
    #[serde(default)]
    pub title: String,
    pub spec: String,
    #[serde(default)]
    pub acceptance: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportStatus {
    Done,
    Partial,
    Blocked,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffReport {
    pub status: ReportStatus,
    pub summary: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub tests: Value,
    #[serde(default)]
    pub open_questions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DirectState {
    id: String,
    asks: u32,
    pending_ask: Option<String>,
    done: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Direct;

fn envelope(id: &str, input: &DirectInput) -> String {
    let mut out = format!("# Handoff {id}: {}\n\n{}\n", input.title, input.spec);
    if !input.acceptance.is_empty() {
        out.push_str("\n## Acceptance\n");
        for item in &input.acceptance {
            out.push_str(&format!("- {item}\n"));
        }
    }
    out.push_str(
        "\nEnd your final message with a ```handoff_report block containing strict JSON: \
         {\"status\":\"done|partial|blocked|failed\",\"summary\":\"...\",\"changed_files\":[],\
         \"tests\":\"...\",\"open_questions\":[]}\n",
    );
    out
}

fn parse_report(value: Value) -> Result<HandoffReport, String> {
    if value.to_string().len() > MAX_REPORT_BYTES {
        return Err("handoff report exceeds 32 KiB".into());
    }
    serde_json::from_value(value).map_err(|e| format!("invalid handoff report: {e}"))
}

impl DirectState {
    fn finish(&mut self, outcome: Outcome) -> Vec<WorkflowStep> {
        self.done = true;
        self.pending_ask = None;
        vec![WorkflowStep::Done(outcome)]
    }

    fn handle(&mut self, ev: WorkflowEvent) -> Vec<WorkflowStep> {
        if self.done {
            return vec![WorkflowStep::Wait];
        }
        match ev {
            WorkflowEvent::Cancel => self.finish(Outcome::Cancelled {
                reason: "cancelled".into(),
            }),
            WorkflowEvent::ManagerReport(value) if self.pending_ask.is_none() => {
                let report = match parse_report(value) {
                    Ok(report) => report,
                    Err(reason) => return self.finish(Outcome::Failed { reason }),
                };
                if !report.open_questions.is_empty() {
                    self.asks += 1;
                    let ask_id = format!("{}:ask{}", self.id, self.asks);
                    self.pending_ask = Some(ask_id.clone());
                    return vec![WorkflowStep::AskHuman {
                        ask_id,
                        question: format!(
                            "{}\n\nOpen questions:\n- {}",
                            report.summary,
                            report.open_questions.join("\n- ")
                        ),
                        options: vec!["continue".into(), "cancel".into()],
                        ttl_secs: ASK_TTL_SECS,
                    }];
                }
                match report.status {
                    ReportStatus::Failed | ReportStatus::Blocked => self.finish(Outcome::Failed {
                        reason: report.summary,
                    }),
                    ReportStatus::Done | ReportStatus::Partial => self.finish(Outcome::Completed {
                        summary: report.summary,
                    }),
                }
            }
            WorkflowEvent::HumanReply {
                ask_id,
                choice,
                text,
                ..
            } if self.pending_ask.as_deref() == Some(ask_id.as_str()) => {
                if choice == Some(1) {
                    return self.finish(Outcome::Cancelled {
                        reason: "cancelled by human".into(),
                    });
                }
                if choice.is_some_and(|c| c > 1) || (choice.is_none() && text.is_none()) {
                    return vec![WorkflowStep::Wait];
                }
                self.pending_ask = None;
                vec![WorkflowStep::PromptManager(format!(
                    "# Handoff {}: human reply\n\n{}\n\nContinue and end with a new \
                     ```handoff_report block.\n",
                    self.id,
                    text.unwrap_or_else(|| "Continue using your best judgement.".into())
                ))]
            }
            _ => vec![WorkflowStep::Wait],
        }
    }
}

impl Workflow for Direct {
    fn name(&self) -> &'static str {
        "direct"
    }

    fn start(&self, ctx: &WorkflowCtx) -> (Value, Vec<WorkflowStep>) {
        let input = match &ctx.input {
            Value::String(spec) => Ok(DirectInput {
                spec: spec.clone(),
                ..DirectInput::default()
            }),
            other => serde_json::from_value::<DirectInput>(other.clone()),
        };
        let input = match input {
            Ok(input) => input,
            Err(e) => {
                let reason = format!("invalid direct input: {e}");
                return (
                    Value::Null,
                    vec![WorkflowStep::Done(Outcome::Failed { reason })],
                );
            }
        };
        let state = DirectState {
            id: ctx.id.clone(),
            asks: 0,
            pending_ask: None,
            done: false,
        };
        let steps = vec![WorkflowStep::PromptManager(envelope(&ctx.id, &input))];
        match crate::serialize_state(self.name(), &state) {
            Ok(value) => (value, steps),
            Err((err_state, fail_step)) => (err_state, vec![fail_step]),
        }
    }

    fn on_event(&self, state: &mut Value, ev: WorkflowEvent) -> Vec<WorkflowStep> {
        let mut typed: DirectState = match serde_json::from_value(state.clone()) {
            Ok(typed) => typed,
            Err(e) => {
                let reason = format!("corrupt direct state: {e}");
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
