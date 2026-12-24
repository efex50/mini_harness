//! Built-in `"direct"` workflow: one handoff envelope to the Middle Manager, one strict report.

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{Outcome, Workflow, WorkflowCtx, WorkflowEvent, WorkflowStep};

const MAX_REPORT_BYTES: usize = 32 * 1024;
const ASK_TTL_SECS: u64 = 86_400;
const BEST_JUDGEMENT: &str = "Use your best judgement";
const CANCEL: &str = "Cancel";
const CANONICAL_REPORT_KEYS: [&str; 6] = [
    "status",
    "summary",
    "changed_files",
    "tests",
    "open_questions",
    "question_options",
];
const DEFAULT_SUBAGENT_TOOL: &str = "subagent";
const DEFAULT_EXTERNAL_CLI_POLICY: &str = "Do NOT run external agent CLIs via bash `-p` (e.g. `agy -p`, `claude -p`, `codex -p`, `codex exec`, `mini_harness -p`) on your own. ONLY invoke an external CLI agent via shell `-p` if explicitly requested in the prompt (e.g. \"şu ajanı şu komutla dene\").";

pub const ORCHESTRATION_INSTRUCTIONS: &str = "\
## Orchestration Rules
- Act strictly as a Project Manager / Orchestrator: do NOT perform all codebase exploration, architecture design, implementation, and review monolithically in your own session (that burns a single account's 5-hour quota).
- ALWAYS delegate work to role subagents via the `subagent` tool: `fast` (quick codebase scanning, searches, summaries, mechanical checks), `designer` (architecture, specs, prompt/UI design), `coder` (code implementation and tests), `advisor` (senior review, second opinion, hard trade-offs), and `research` (web research when available locally). Reuse a worker via `resume_session` for sequential work; spawn separate workers only for parallel tasks.
- Do NOT run external agent CLIs via bash `-p` (e.g. `agy -p`, `claude -p`, `codex -p`, `codex exec`, `mini_harness -p`) on your own. ONLY invoke an external CLI agent via shell `-p` if explicitly requested in the prompt (e.g. \"şu ajanı şu komutla dene\").
";

/// Caller-injected orchestration facts for [`orchestration_instructions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OrchestrationPromptParams {
    pub subagent_tool: String,
    pub roles: Vec<String>,
    pub external_cli_policy: String,
}

impl Default for OrchestrationPromptParams {
    fn default() -> Self {
        Self {
            subagent_tool: DEFAULT_SUBAGENT_TOOL.to_string(),
            roles: vec![
                "fast".to_string(),
                "designer".to_string(),
                "coder".to_string(),
                "advisor".to_string(),
                "research".to_string(),
            ],
            external_cli_policy: DEFAULT_EXTERNAL_CLI_POLICY.to_string(),
        }
    }
}

fn role_description(role: &str) -> Option<&'static str> {
    match role {
        "fast" => Some("quick codebase scanning, searches, summaries, mechanical checks"),
        "designer" => Some("architecture, specs, prompt/UI design"),
        "coder" => Some("code implementation and tests"),
        "advisor" => Some("senior review, second opinion, hard trade-offs"),
        "research" => Some("web research when available locally"),
        _ => None,
    }
}

fn format_role_list(roles: &[String]) -> String {
    let formatted: Vec<String> = roles
        .iter()
        .map(|role| role.trim())
        .filter(|role| !role.is_empty())
        .map(|role| match role_description(role) {
            Some(desc) => format!("`{role}` ({desc})"),
            None => format!("`{role}`"),
        })
        .collect();
    match formatted.len() {
        0 => String::new(),
        1 => formatted[0].clone(),
        2 => format!("{} and {}", formatted[0], formatted[1]),
        n => format!(
            "{}, and {}",
            formatted[..n - 1].join(", "),
            formatted[n - 1]
        ),
    }
}

/// Renders the `## Orchestration Rules` section deterministically for `params` (LF-only).
pub fn orchestration_instructions(params: &OrchestrationPromptParams) -> String {
    let tool = match params.subagent_tool.trim() {
        "" => DEFAULT_SUBAGENT_TOOL,
        non_empty => non_empty,
    };
    let roles_list = format_role_list(&params.roles);
    let delegation_line = if roles_list.is_empty() {
        format!(
            "- ALWAYS delegate work to role subagents via the `{tool}` tool. Reuse a worker via `resume_session` for sequential work; spawn separate workers only for parallel tasks.\n"
        )
    } else {
        format!(
            "- ALWAYS delegate work to role subagents via the `{tool}` tool: {roles_list}. Reuse a worker via `resume_session` for sequential work; spawn separate workers only for parallel tasks.\n"
        )
    };
    let policy = match params.external_cli_policy.trim() {
        "" => DEFAULT_EXTERNAL_CLI_POLICY,
        non_empty => non_empty,
    };
    format!(
        "## Orchestration Rules\n\
         - Act strictly as a Project Manager / Orchestrator: do NOT perform all codebase exploration, architecture design, implementation, and review monolithically in your own session (that burns a single account's 5-hour quota).\n\
         {delegation_line}\
         - {policy}\n"
    )
    .replace("\r\n", "\n")
}

fn build_report_instructions() -> String {
    let statuses = ReportStatus::ALL
        .iter()
        .map(|status| format!("\"{}\"", status.as_str()))
        .collect::<Vec<_>>()
        .join(" | ");
    let mut fields = String::new();
    let mut example_pairs = Vec::with_capacity(CANONICAL_REPORT_KEYS.len());
    for key in CANONICAL_REPORT_KEYS {
        let (desc, example_val) = match key {
            "status" => (
                format!("(required): `{statuses}`"),
                format!("\"{}\"", ReportStatus::Done.as_str()),
            ),
            "summary" => (
                "(required): string summarizing the outcome, blocker, or failure".to_string(),
                "\"Implemented the requested change and verified tests.\"".to_string(),
            ),
            "changed_files" => (
                "(optional): string array of modified file paths (default `[]`)".to_string(),
                "[\"src/lib.rs\"]".to_string(),
            ),
            "tests" => (
                "(optional): string, object, or array describing test verification".to_string(),
                "\"cargo test passed\"".to_string(),
            ),
            "open_questions" => (
                "(optional): string array of questions for the human (default `[]`)".to_string(),
                "[]".to_string(),
            ),
            "question_options" => (
                "(optional): up to six concrete answers matching `open_questions`, each up to 60 characters (default `[]`)".to_string(),
                "[]".to_string(),
            ),
            _ => (
                "(optional): additional report field".to_string(),
                "null".to_string(),
            ),
        };
        fields.push_str(&format!("- `{key}` {desc}\n"));
        example_pairs.push(format!("\"{key}\":{example_val}"));
    }
    let status_key = CANONICAL_REPORT_KEYS
        .iter()
        .copied()
        .find(|key| *key == "status")
        .unwrap_or(CANONICAL_REPORT_KEYS[0]);
    format!(
        "## Final Report Format\n\
         End your final message with a ```handoff_report fenced block containing a single strict JSON object.\n\
         Fields:\n\
         {fields}\n\
         Even if blocked, failed, or a tool call was denied, you MUST still end your final message with a valid ```handoff_report JSON block using `\"{status_key}\": \"{}\"` or `\"{}\"`.\n\n\
         Example:\n\
         ```handoff_report\n\
         {{{}}}\n\
         ```\n",
        ReportStatus::Blocked.as_str(),
        ReportStatus::Failed.as_str(),
        example_pairs.join(","),
    )
}

/// Renders the `## Final Report Format` section from [`CANONICAL_REPORT_KEYS`] and
/// [`ReportStatus::ALL`] once and caches the result for prefix stability.
pub fn report_instructions() -> &'static str {
    static REPORT_INSTRUCTIONS_CACHE: OnceLock<String> = OnceLock::new();
    REPORT_INSTRUCTIONS_CACHE.get_or_init(build_report_instructions)
}

/// `ctx.input` is either a plain string (the spec) or this object.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectInput {
    #[serde(default)]
    pub title: String,
    pub spec: String,
    #[serde(default)]
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub orchestration: OrchestrationPromptParams,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportStatus {
    Done,
    Partial,
    Blocked,
    Failed,
}

impl ReportStatus {
    pub const ALL: &'static [Self] = &[Self::Done, Self::Partial, Self::Blocked, Self::Failed];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Partial => "partial",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
        }
    }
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
    #[serde(default, deserialize_with = "deserialize_question_options")]
    pub question_options: Vec<String>,
}

fn deserialize_question_options<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let mut options = Vec::new();
    for label in Vec::<String>::deserialize(deserializer)? {
        let label: String = label.trim().chars().take(60).collect();
        let label = label.trim_end();
        if !label.is_empty()
            && !label.eq_ignore_ascii_case(BEST_JUDGEMENT)
            && !label.eq_ignore_ascii_case(CANCEL)
            && !options.iter().any(|option: &String| option == label)
        {
            options.push(label.to_string());
            if options.len() == 6 {
                break;
            }
        }
    }
    Ok(options)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportSource {
    FencedHandoffReport,
    FallbackJsonFence,
    FallbackTrailingJson,
}

impl ReportSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FencedHandoffReport => "fenced_handoff_report",
            Self::FallbackJsonFence => "fallback_json_fence",
            Self::FallbackTrailingJson => "fallback_trailing_json",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExtractedReport {
    pub report: HandoffReport,
    pub raw_value: Value,
    pub source: ReportSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportExtractError {
    EmptyOutput,
    Oversized {
        bytes: usize,
        max_bytes: usize,
    },
    InvalidJson {
        source_label: &'static str,
        error: String,
        raw_block: String,
    },
    InvalidSchema {
        source_label: &'static str,
        error: String,
        raw_block: String,
    },
    MissingReport,
}

impl std::fmt::Display for ReportExtractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyOutput => {
                write!(f, "manager produced empty output (missing handoff_report)")
            }
            Self::Oversized { bytes, max_bytes } => {
                write!(
                    f,
                    "handoff_report payload is {bytes} bytes, exceeding {max_bytes}-byte limit"
                )
            }
            Self::InvalidJson {
                source_label,
                error,
                ..
            } => write!(f, "invalid JSON in {source_label} block: {error}"),
            Self::InvalidSchema {
                source_label,
                error,
                ..
            } => write!(f, "invalid schema in {source_label} block: {error}"),
            Self::MissingReport => write!(
                f,
                "no handoff_report block or fallback JSON report found in manager output"
            ),
        }
    }
}

impl std::error::Error for ReportExtractError {}

struct FencedBlock<'a> {
    info_token: &'a str,
    body: String,
}

fn parse_fence_line(line: &str) -> Option<(char, usize, &str)> {
    let trimmed = line.trim_start_matches(|c| matches!(c, ' ' | '\t'));
    let marker = match trimmed.as_bytes().first() {
        Some(b'`') => '`',
        Some(b'~') => '~',
        _ => return None,
    };
    let len = trimmed.bytes().take_while(|&b| b as char == marker).count();
    if len < 3 {
        return None;
    }
    let info = trimmed[len..].trim();
    if marker == '`' && info.contains('`') {
        return None;
    }
    Some((marker, len, info))
}

fn collect_fenced_blocks(text: &str) -> Vec<FencedBlock<'_>> {
    let mut blocks = Vec::new();
    let mut open: Option<(char, usize, &str, Vec<&str>)> = None;
    for line in text.lines() {
        let found = parse_fence_line(line);
        match open.take() {
            None => {
                if let Some((marker, len, info)) = found {
                    let info_token = info.split_whitespace().next().unwrap_or("");
                    open = Some((marker, len, info_token, Vec::new()));
                }
            }
            Some((marker, len, info_token, mut body_lines)) => {
                if found.is_some_and(|(m, l, i)| m == marker && l >= len && i.is_empty()) {
                    blocks.push(FencedBlock {
                        info_token,
                        body: body_lines.join("\n"),
                    });
                } else {
                    body_lines.push(line);
                    open = Some((marker, len, info_token, body_lines));
                }
            }
        }
    }
    if let Some((_, _, info_token, body_lines)) = open {
        blocks.push(FencedBlock {
            info_token,
            body: body_lines.join("\n"),
        });
    }
    blocks
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn validate_and_project_report(
    value: Value,
    require_non_empty_summary: bool,
) -> Result<(HandoffReport, Value), String> {
    let Some(obj) = value.as_object() else {
        return Err(format!(
            "expected JSON object, got {}",
            json_type_name(&value)
        ));
    };

    let Some(status_val) = obj.get("status") else {
        return Err("missing required field `status`".into());
    };
    serde_json::from_value::<ReportStatus>(status_val.clone())
        .map_err(|e| format!("invalid `status` field: {e}"))?;

    let Some(summary_val) = obj.get("summary") else {
        return Err("missing required field `summary`".into());
    };
    let Some(summary_str) = summary_val.as_str() else {
        return Err(format!(
            "field `summary` must be a string, got {}",
            json_type_name(summary_val)
        ));
    };
    if require_non_empty_summary && summary_str.trim().is_empty() {
        return Err("field `summary` must not be empty".into());
    }

    let mut projected = Map::new();
    for key in CANONICAL_REPORT_KEYS {
        if let Some(v) = obj.get(key) {
            projected.insert(key.to_string(), v.clone());
        }
    }
    let raw_value = Value::Object(projected);
    let report: HandoffReport = serde_json::from_value(raw_value.clone())
        .map_err(|e| format!("invalid report fields: {e}"))?;
    Ok((report, raw_value))
}

fn is_unescaped_quote(bytes: &[u8], quote_idx: usize) -> bool {
    let mut backslashes = 0usize;
    let mut j = quote_idx;
    while j > 0 && bytes[j - 1] == b'\\' {
        backslashes += 1;
        j -= 1;
    }
    backslashes % 2 == 0
}

fn find_trailing_json_object(text: &str) -> Option<&str> {
    let trimmed = text.trim_end();
    if !trimmed.ends_with('}') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let min_start = bytes.len().saturating_sub(MAX_REPORT_BYTES);
    let mut depth = 0usize;
    let mut in_string = false;
    let mut i = bytes.len();
    while i > min_start {
        i -= 1;
        match bytes[i] {
            b'"' if is_unescaped_quote(bytes, i) => {
                in_string = !in_string;
            }
            b'}' if !in_string => {
                depth += 1;
            }
            b'{' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return Some(&trimmed[i..]);
                }
            }
            _ => {}
        }
    }
    None
}

pub fn extract_report_from_text(text: &str) -> Result<ExtractedReport, ReportExtractError> {
    let blocks = collect_fenced_blocks(text);

    // Pass 1: Explicit ```handoff_report (or ~~~handoff_report) fenced block (last wins).
    if let Some(block) = blocks
        .iter()
        .rfind(|b| b.info_token.eq_ignore_ascii_case("handoff_report"))
    {
        let raw_block = block.body.trim().to_string();
        if raw_block.len() > MAX_REPORT_BYTES {
            return Err(ReportExtractError::Oversized {
                bytes: raw_block.len(),
                max_bytes: MAX_REPORT_BYTES,
            });
        }
        let value: Value =
            serde_json::from_str(&raw_block).map_err(|e| ReportExtractError::InvalidJson {
                source_label: "handoff_report",
                error: e.to_string(),
                raw_block: raw_block.clone(),
            })?;
        let (report, raw_value) = validate_and_project_report(value, false).map_err(|error| {
            ReportExtractError::InvalidSchema {
                source_label: "handoff_report",
                error,
                raw_block: raw_block.clone(),
            }
        })?;
        let serialized_len = raw_value.to_string().len();
        if serialized_len > MAX_REPORT_BYTES {
            return Err(ReportExtractError::Oversized {
                bytes: serialized_len,
                max_bytes: MAX_REPORT_BYTES,
            });
        }
        return Ok(ExtractedReport {
            report,
            raw_value,
            source: ReportSource::FencedHandoffReport,
        });
    }

    // Pass 2: Fallback `json` or unlabeled fenced blocks from last to first.
    for block in blocks.iter().rev() {
        if !block.info_token.is_empty() && !block.info_token.eq_ignore_ascii_case("json") {
            continue;
        }
        let body = block.body.trim();
        if body.is_empty() || body.len() > MAX_REPORT_BYTES {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(body) else {
            continue;
        };
        let Ok((report, raw_value)) = validate_and_project_report(value, true) else {
            continue;
        };
        if raw_value.to_string().len() > MAX_REPORT_BYTES {
            continue;
        }
        return Ok(ExtractedReport {
            report,
            raw_value,
            source: ReportSource::FallbackJsonFence,
        });
    }

    // Pass 3: Fallback trailing bare JSON object.
    if let Some((report, raw_value)) = find_trailing_json_object(text)
        .and_then(|candidate| serde_json::from_str::<Value>(candidate).ok())
        .and_then(|value| validate_and_project_report(value, true).ok())
        .filter(|(_, raw_value)| raw_value.to_string().len() <= MAX_REPORT_BYTES)
    {
        return Ok(ExtractedReport {
            report,
            raw_value,
            source: ReportSource::FallbackTrailingJson,
        });
    }

    if text.trim().is_empty() {
        Err(ReportExtractError::EmptyOutput)
    } else {
        Err(ReportExtractError::MissingReport)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DirectState {
    id: String,
    asks: u32,
    pending_ask: Option<String>,
    #[serde(default)]
    pending_question: Option<PendingQuestion>,
    #[serde(default)]
    unanswered_questions: Vec<String>,
    done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingQuestion {
    options: Vec<String>,
    questions: Vec<String>,
}

fn normalized_questions(questions: &[String]) -> Vec<String> {
    let mut normalized: Vec<_> = questions
        .iter()
        .map(|question| question.trim())
        .filter(|question| !question.is_empty())
        .map(str::to_lowercase)
        .collect();
    normalized.sort_unstable();
    normalized.dedup();
    normalized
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
    out.push('\n');
    out.push_str(&orchestration_instructions(&input.orchestration));
    out.push('\n');
    out.push_str(report_instructions());
    out
}

fn parse_report(value: Value) -> Result<HandoffReport, String> {
    if value.is_null() {
        return Err(
            "invalid handoff report: missing structured handoff_report block (received null)"
                .into(),
        );
    }
    if value.to_string().len() > MAX_REPORT_BYTES {
        return Err("handoff report exceeds 32 KiB".into());
    }
    serde_json::from_value(value).map_err(|e| format!("invalid handoff report: {e}"))
}

impl DirectState {
    fn finish(&mut self, outcome: Outcome) -> Vec<WorkflowStep> {
        self.done = true;
        self.pending_ask = None;
        self.pending_question = None;
        self.unanswered_questions.clear();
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
                let questions = normalized_questions(&report.open_questions);
                let repeated = !questions.is_empty() && questions == self.unanswered_questions;
                self.unanswered_questions.clear();
                if !questions.is_empty() && !repeated {
                    self.asks += 1;
                    let ask_id = format!("{}:ask{}", self.id, self.asks);
                    self.pending_ask = Some(ask_id.clone());
                    let mut options = report.question_options.clone();
                    options.extend([BEST_JUDGEMENT.into(), CANCEL.into()]);
                    self.pending_question = Some(PendingQuestion {
                        options: report.question_options,
                        questions,
                    });
                    return vec![WorkflowStep::AskHuman {
                        ask_id,
                        question: format!(
                            "{}\n\nOpen questions:\n- {}\n\nA free-text reply is also accepted.",
                            report.summary,
                            report.open_questions.join("\n- ")
                        ),
                        options,
                        ttl_secs: ASK_TTL_SECS,
                    }];
                }
                match report.status {
                    ReportStatus::Failed | ReportStatus::Blocked => self.finish(Outcome::Failed {
                        reason: if repeated {
                            format!(
                                "{}\n\nUnanswered questions:\n- {}",
                                report.summary,
                                report.open_questions.join("\n- ")
                            )
                        } else {
                            report.summary
                        },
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
                let best_judgement_index = self
                    .pending_question
                    .as_ref()
                    .map_or(0, |pending| pending.options.len());
                if choice == Some(best_judgement_index + 1) {
                    return self.finish(Outcome::Cancelled {
                        reason: "cancelled by human".into(),
                    });
                }
                let answer = match (text, choice) {
                    (Some(text), _) if !text.trim().is_empty() => text,
                    (_, Some(index)) if index == best_judgement_index => {
                        if let Some(pending) = &mut self.pending_question {
                            self.unanswered_questions = std::mem::take(&mut pending.questions);
                            "The human did not answer. Use your best judgement and decide yourself. Do not ask the same questions again.".into()
                        } else {
                            "Continue using your best judgement.".into()
                        }
                    }
                    (_, Some(index)) if index < best_judgement_index => {
                        let option = &self
                            .pending_question
                            .as_ref()
                            .expect("pending question")
                            .options[index];
                        let quoted = Value::String(option.clone()).to_string();
                        format!(
                            "The human chose the following answer:\n<data source=\"human_choice\">\n{}\n</data>",
                            quoted.replace('<', "\\u003c")
                        )
                    }
                    _ => return vec![WorkflowStep::Wait],
                };
                self.pending_ask = None;
                self.pending_question = None;
                vec![WorkflowStep::PromptManager(format!(
                    "# Handoff {}: human reply\n\n{answer}\n\nContinue and end your final message with a new ```handoff_report block.\n\n{}",
                    self.id,
                    report_instructions(),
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
            pending_question: None,
            unanswered_questions: Vec::new(),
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn extracts_canonical_handoff_report_and_takes_last_block() {
        let text = "\
            Earlier draft:\n\
            ```handoff_report\n\
            {\"status\":\"failed\",\"summary\":\"stale\"}\n\
            ```\n\
            Final summary:\n\
            ```handoff_report\n\
            {\"status\":\"done\",\"summary\":\"all good\",\"changed_files\":[\"a.rs\"],\"tests\":{\"passed\":3},\"open_questions\":[]}\n\
            ```\n";
        let extracted = extract_report_from_text(text).expect("valid report");
        assert_eq!(extracted.source, ReportSource::FencedHandoffReport);
        assert_eq!(extracted.source.as_str(), "fenced_handoff_report");
        assert_eq!(extracted.report.status, ReportStatus::Done);
        assert_eq!(extracted.report.summary, "all good");
        assert_eq!(extracted.report.changed_files, vec!["a.rs".to_string()]);
        assert_eq!(extracted.report.tests, json!({ "passed": 3 }));
        assert!(extracted.report.open_questions.is_empty());
        assert!(parse_report(extracted.raw_value).is_ok());
    }

    #[test]
    fn extracts_tolerant_fence_variants_and_projects_extra_fields() {
        let spaced_and_crlf = "Done.\r\n  ```   HANDOFF_REPORT  \r\n{\r\n  \"status\": \"partial\",\r\n  \"summary\": \"step 1\",\r\n  \"extra_notes\": \"ignored\",\r\n  \"duration_ms\": 42\r\n}\r\n  ```  \r\n";
        let extracted = extract_report_from_text(spaced_and_crlf).expect("tolerant fence");
        assert_eq!(extracted.source, ReportSource::FencedHandoffReport);
        assert_eq!(extracted.report.status, ReportStatus::Partial);
        assert_eq!(extracted.report.summary, "step 1");
        assert!(extracted.raw_value.get("extra_notes").is_none());
        assert!(extracted.raw_value.get("duration_ms").is_none());
        assert!(parse_report(extracted.raw_value).is_ok());

        let tilde = "~~~handoff_report\n{\"status\":\"blocked\",\"summary\":\"need auth\"}\n~~~\n";
        let extracted = extract_report_from_text(tilde).expect("tilde fence");
        assert_eq!(extracted.source, ReportSource::FencedHandoffReport);
        assert_eq!(extracted.report.status, ReportStatus::Blocked);
        assert_eq!(extracted.report.summary, "need auth");

        let unclosed_eof =
            "Summary:\n```handoff_report\n{\"status\":\"failed\",\"summary\":\"tool denied\"}";
        let extracted = extract_report_from_text(unclosed_eof).expect("unclosed EOF fence");
        assert_eq!(extracted.source, ReportSource::FencedHandoffReport);
        assert_eq!(extracted.report.status, ReportStatus::Failed);
        assert_eq!(extracted.report.summary, "tool denied");
    }

    #[test]
    fn extracts_fallback_json_and_unlabeled_fences() {
        let json_fence = "\
            ```json\n\
            {\"status\":\"done\",\"summary\":\"earlier report\",\"extra\":1}\n\
            ```\n\
            ```json\n\
            {\"status\":\"done\",\"summary\":\"\"}\n\
            ```\n\
            ```JSON\n\
            {\"unrelated\":true}\n\
            ```\n";
        let extracted = extract_report_from_text(json_fence).expect("fallback json fence");
        assert_eq!(extracted.source, ReportSource::FallbackJsonFence);
        assert_eq!(extracted.source.as_str(), "fallback_json_fence");
        assert_eq!(extracted.report.status, ReportStatus::Done);
        assert_eq!(extracted.report.summary, "earlier report");
        assert!(extracted.raw_value.get("extra").is_none());

        let unlabeled =
            "Result:\n```\n{\"status\":\"partial\",\"summary\":\"unlabeled ok\"}\n```\n";
        let extracted = extract_report_from_text(unlabeled).expect("unlabeled fence");
        assert_eq!(extracted.source, ReportSource::FallbackJsonFence);
        assert_eq!(extracted.report.status, ReportStatus::Partial);
        assert_eq!(extracted.report.summary, "unlabeled ok");

        let non_json_lang =
            "```rust\n{\"status\":\"done\",\"summary\":\"not a report fence\"}\n```\n";
        assert_eq!(
            extract_report_from_text(non_json_lang).unwrap_err(),
            ReportExtractError::MissingReport
        );
    }

    #[test]
    fn extracts_fallback_trailing_bare_json_with_braces_and_escapes() {
        let text = concat!(
            "Finished processing {draft} prose \"quote.\n",
            "{\"status\":\"done\",\"summary\":\"handled {braces} and \\\"quotes\\\" and C:\\\\\",",
            "\"changed_files\":[\"src/main.rs\"],\"tests\":[\"unit\"],\"extra_meta\":{\"k\":1}}\n  "
        );
        let extracted = extract_report_from_text(text).expect("trailing bare JSON");
        assert_eq!(extracted.source, ReportSource::FallbackTrailingJson);
        assert_eq!(extracted.source.as_str(), "fallback_trailing_json");
        assert_eq!(extracted.report.status, ReportStatus::Done);
        assert_eq!(
            extracted.report.summary,
            "handled {braces} and \"quotes\" and C:\\"
        );
        assert_eq!(
            extracted.report.changed_files,
            vec!["src/main.rs".to_string()]
        );
        assert!(extracted.raw_value.get("extra_meta").is_none());
        assert!(parse_report(extracted.raw_value).is_ok());

        let oversized_trailing = format!(
            "{{\"status\":\"done\",\"summary\":\"{}\"}}",
            "a".repeat(MAX_REPORT_BYTES + 64)
        );
        assert_eq!(
            extract_report_from_text(&oversized_trailing).unwrap_err(),
            ReportExtractError::MissingReport
        );
    }

    #[test]
    fn explicit_malformed_handoff_report_never_falls_back() {
        let bad_json = "\
            ```json\n\
            {\"status\":\"done\",\"summary\":\"valid fallback\"}\n\
            ```\n\
            ```handoff_report\n\
            {not valid json\n\
            ```\n\
            {\"status\":\"done\",\"summary\":\"trailing fallback\"}";
        let err = extract_report_from_text(bad_json).unwrap_err();
        assert!(matches!(
            err,
            ReportExtractError::InvalidJson {
                source_label: "handoff_report",
                ..
            }
        ));
        assert!(err.to_string().contains("handoff_report"));

        for bad_body in [
            "null",
            "[1, 2]",
            "{\"status\":\"unknown\",\"summary\":\"x\"}",
            "{\"summary\":\"missing status\"}",
            "{\"status\":\"done\"}",
            "{\"status\":\"done\",\"summary\":123}",
        ] {
            let input = format!(
                "```json\n{{\"status\":\"done\",\"summary\":\"fallback\"}}\n```\n\
                 ```handoff_report\n{bad_body}\n```\n"
            );
            let err = extract_report_from_text(&input).unwrap_err();
            assert!(
                matches!(
                    err,
                    ReportExtractError::InvalidSchema {
                        source_label: "handoff_report",
                        ..
                    }
                ),
                "expected InvalidSchema for `{bad_body}`, got {err:?}"
            );
            assert!(err.to_string().contains("handoff_report"));
        }
    }

    #[test]
    fn oversized_handoff_report_returns_oversized() {
        let big = "x".repeat(MAX_REPORT_BYTES + 10);
        let text = format!("```handoff_report\n{{\"status\":\"done\",\"summary\":\"{big}\"}}\n```");
        let err = extract_report_from_text(&text).unwrap_err();
        match &err {
            ReportExtractError::Oversized { bytes, max_bytes } => {
                assert!(*bytes > MAX_REPORT_BYTES);
                assert_eq!(*max_bytes, MAX_REPORT_BYTES);
            }
            other => panic!("expected Oversized, got {other:?}"),
        }
        assert!(err.to_string().contains("32768"));
    }

    #[test]
    fn empty_and_missing_outputs_return_expected_errors() {
        assert_eq!(
            extract_report_from_text("").unwrap_err(),
            ReportExtractError::EmptyOutput
        );
        assert_eq!(
            extract_report_from_text("   \r\n\t  ").unwrap_err(),
            ReportExtractError::EmptyOutput
        );
        assert_eq!(
            extract_report_from_text("All tasks finished cleanly.").unwrap_err(),
            ReportExtractError::MissingReport
        );
        assert_eq!(
            extract_report_from_text("{\"foo\":\"bar\"}").unwrap_err(),
            ReportExtractError::MissingReport
        );
    }

    #[test]
    fn direct_on_event_null_report_gives_clear_error() {
        let ctx = WorkflowCtx {
            id: "h-null".into(),
            now_ms: 1000,
            input: json!("do something"),
        };
        let (mut state, _) = Direct.start(&ctx);
        let steps = Direct.on_event(&mut state, WorkflowEvent::ManagerReport(Value::Null));
        match steps.as_slice() {
            [WorkflowStep::Done(Outcome::Failed { reason })] => {
                assert!(
                    reason.contains("missing structured handoff_report block (received null)"),
                    "unexpected reason: {reason}"
                );
                assert!(!reason.contains("invalid type: null"));
            }
            other => panic!("expected Done(Failed), got {other:?}"),
        }
    }

    fn extract_backticked_tokens(text: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find('`') {
            let after = &rest[start + 1..];
            let Some(end) = after.find('`') else {
                break;
            };
            out.push(&after[..end]);
            rest = &after[end + 1..];
        }
        out
    }

    fn has_template_placeholder(text: &str) -> bool {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'{' {
                let mut j = i + 1;
                if j < bytes.len() && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'_') {
                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                    {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'}' {
                        return true;
                    }
                }
            }
            i += 1;
        }
        false
    }

    fn extract_report_field_keys(prompt: &str) -> Vec<&str> {
        let (_, fields_tail) = prompt.split_once("Fields:\n").expect("Fields section");
        let (fields_block, _) = fields_tail
            .split_once("\n\nEven if")
            .expect("Fields section terminator");
        fields_block
            .lines()
            .filter_map(|line| {
                let rest = line.strip_prefix("- `")?;
                let (key, _) = rest.split_once('`')?;
                Some(key)
            })
            .collect()
    }

    fn extract_status_union(prompt: &str) -> Vec<&str> {
        let status_line = prompt
            .lines()
            .find(|line| line.starts_with("- `status` "))
            .expect("status field line");
        let (_, after_colon) = status_line.split_once(": `").expect("status union ticks");
        let (union, _) = after_colon.split_once('`').expect("closing backtick");
        union
            .split(" | ")
            .map(|token| token.trim_matches('"'))
            .collect()
    }

    fn extract_orchestration_roles(prompt: &str) -> Vec<&str> {
        let delegation_line = prompt
            .lines()
            .find(|line| line.starts_with("- ALWAYS delegate work to role subagents via the "))
            .expect("delegation line");
        let (_, after_tool) = delegation_line
            .split_once(" tool: ")
            .expect("delegation roles");
        let (roles_part, _) = after_tool
            .split_once(". Reuse a worker")
            .expect("delegation roles end");
        extract_backticked_tokens(roles_part)
    }

    #[test]
    fn direct_start_and_human_reply_prompts_match_registries_and_are_deterministic() {
        let ctx = WorkflowCtx {
            id: "h-1".into(),
            now_ms: 1000,
            input: json!({
                "title": "Fix BUG-001",
                "spec": "Implement extraction",
                "acceptance": ["Tests pass"]
            }),
        };
        let (mut state, steps) = Direct.start(&ctx);
        let (_, steps_again) = Direct.start(&ctx);
        assert_eq!(steps, steps_again, "Direct::start must be deterministic");
        let prompt = match steps.as_slice() {
            [WorkflowStep::PromptManager(prompt)] => prompt,
            other => panic!("expected PromptManager, got {other:?}"),
        };

        assert!(!prompt.contains('\r'), "prompt must be LF-only");
        assert!(
            !has_template_placeholder(prompt),
            "leftover placeholder in prompt:\n{prompt}"
        );
        assert!(std::ptr::eq(report_instructions(), report_instructions()));
        assert_eq!(
            orchestration_instructions(&OrchestrationPromptParams::default()),
            ORCHESTRATION_INSTRUCTIONS
        );

        let expected_statuses: Vec<&str> = ReportStatus::ALL.iter().map(|s| s.as_str()).collect();
        for status in ReportStatus::ALL {
            assert_eq!(
                serde_json::to_value(status).unwrap(),
                json!(status.as_str()),
                "ReportStatus::as_str must match serde"
            );
        }
        assert_eq!(
            extract_report_field_keys(prompt),
            CANONICAL_REPORT_KEYS,
            "start prompt report fields must match CANONICAL_REPORT_KEYS"
        );
        assert_eq!(
            extract_status_union(prompt),
            expected_statuses,
            "start prompt status union must match ReportStatus::ALL"
        );
        let default_params = OrchestrationPromptParams::default();
        assert_eq!(
            extract_orchestration_roles(prompt),
            default_params
                .roles
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            "start prompt orchestration roles must match params"
        );
        assert!(prompt.contains(&format!("via the `{}` tool:", default_params.subagent_tool)));
        assert!(prompt.contains(&default_params.external_cli_policy));

        let example = extract_report_from_text(prompt).expect("example JSON in prompt is valid");
        assert_eq!(example.report.status, ReportStatus::Done);

        let ask_steps = Direct.on_event(
            &mut state,
            WorkflowEvent::ManagerReport(json!({
                "status": "partial",
                "summary": "Need decision",
                "open_questions": ["Proceed?"]
            })),
        );
        let ask_id = match ask_steps.as_slice() {
            [WorkflowStep::AskHuman { ask_id, .. }] => ask_id.clone(),
            other => panic!("expected AskHuman, got {other:?}"),
        };

        let reply_steps = Direct.on_event(
            &mut state,
            WorkflowEvent::HumanReply {
                ask_id,
                choice: Some(0),
                text: Some("Yes, proceed.".into()),
                now_ms: 2000,
            },
        );
        let reply_prompt = match reply_steps.as_slice() {
            [WorkflowStep::PromptManager(prompt)] => prompt,
            other => panic!("expected PromptManager on reply, got {other:?}"),
        };
        assert_eq!(
            extract_report_field_keys(reply_prompt),
            CANONICAL_REPORT_KEYS
        );
        assert_eq!(extract_status_union(reply_prompt), expected_statuses);
        assert!(!has_template_placeholder(reply_prompt));
    }

    fn open_report(status: &str, questions: Value, options: Value) -> WorkflowEvent {
        WorkflowEvent::ManagerReport(json!({
            "status": status,
            "summary": "Need a decision",
            "open_questions": questions,
            "question_options": options,
        }))
    }

    fn direct_state() -> Value {
        Direct
            .start(&WorkflowCtx {
                id: "test".into(),
                now_ms: 0,
                input: json!("Work"),
            })
            .0
    }

    fn reply(choice: Option<usize>, text: Option<&str>) -> WorkflowEvent {
        WorkflowEvent::HumanReply {
            ask_id: "test:ask1".into(),
            choice,
            text: text.map(str::to_string),
            now_ms: 1,
        }
    }

    #[test]
    fn report_keeps_the_first_six_distinct_bounded_options() {
        let long = "ö".repeat(61);
        let report = json!({
            "status": "blocked",
            "summary": "Need a decision",
            "open_questions": ["Which region?"],
            "question_options": [" ", "Europe", " Europe ", long, "A", "B", "C", "D", "E"],
        });
        let text = format!("```handoff_report\n{report}\n```");
        let options = extract_report_from_text(&text)
            .unwrap()
            .report
            .question_options;
        assert_eq!(options, ["Europe", &"ö".repeat(60), "A", "B", "C", "D"]);
    }

    #[test]
    fn direct_maps_concrete_options_text_and_cancel() {
        let mut state = direct_state();
        let steps = Direct.on_event(
            &mut state,
            open_report(
                "blocked",
                json!(["Which region?"]),
                json!([" Europe ", "Europe", "", "Asia", "Cancel"]),
            ),
        );
        let [
            WorkflowStep::AskHuman {
                question, options, ..
            },
        ] = steps.as_slice()
        else {
            panic!("expected ask, got {steps:?}");
        };
        assert_eq!(options, &["Europe", "Asia", BEST_JUDGEMENT, CANCEL]);
        assert!(question.ends_with("A free-text reply is also accepted."));

        for (choice, text, expected) in [
            (Some(1), None, "\"Asia\""),
            (Some(0), Some("Oceania"), "Oceania"),
            (None, Some("North America"), "North America"),
        ] {
            let steps = Direct.on_event(&mut state.clone(), reply(choice, text));
            assert!(matches!(
                steps.as_slice(),
                [WorkflowStep::PromptManager(prompt)] if prompt.contains(expected)
            ));
        }
        let steps = Direct.on_event(&mut state, reply(Some(3), Some("Ignore cancel")));
        assert!(matches!(
            steps.as_slice(),
            [WorkflowStep::Done(Outcome::Cancelled { .. })]
        ));
    }

    #[test]
    fn direct_deserializes_legacy_pending_ask() {
        let state = json!({ "id": "test", "asks": 1, "pending_ask": "test:ask1", "done": false });
        let steps = Direct.on_event(&mut state.clone(), reply(Some(0), None));
        assert!(matches!(
            steps.as_slice(),
            [WorkflowStep::PromptManager(prompt)] if prompt.contains("Continue using your best judgement.")
        ));
        let mut state = state;
        let steps = Direct.on_event(&mut state, reply(Some(1), Some("Some text")));
        assert!(matches!(
            steps.as_slice(),
            [WorkflowStep::Done(Outcome::Cancelled { .. })]
        ));
    }

    #[test]
    fn direct_best_judgement_does_not_repeat_questions() {
        let mut state = direct_state();
        Direct.on_event(
            &mut state,
            open_report("blocked", json!(["Region?", "Tier?"]), json!([])),
        );
        let steps = Direct.on_event(&mut state, reply(Some(0), None));
        assert!(matches!(
            steps.as_slice(),
            [WorkflowStep::PromptManager(prompt)] if prompt.contains("Do not ask the same questions again.")
        ));
        for status in ["blocked", "failed", "done", "partial"] {
            let steps = Direct.on_event(
                &mut state.clone(),
                open_report(status, json!([" tier? ", "REGION?"]), json!([])),
            );
            match (status, steps.as_slice()) {
                ("blocked" | "failed", [WorkflowStep::Done(Outcome::Failed { reason })]) => {
                    assert!(reason.contains("Need a decision"));
                    assert!(reason.contains("REGION?"));
                }
                ("done" | "partial", [WorkflowStep::Done(Outcome::Completed { summary })]) => {
                    assert_eq!(summary, "Need a decision");
                }
                _ => panic!("unexpected outcome for {status}: {steps:?}"),
            }
        }
        let steps = Direct.on_event(
            &mut state,
            open_report("blocked", json!(["Which language?"]), json!([])),
        );
        assert!(matches!(steps.as_slice(), [WorkflowStep::AskHuman { .. }]));
    }

    #[test]
    fn direct_orchestration_params_are_parameterized_and_backwards_compatible() {
        let custom = OrchestrationPromptParams {
            subagent_tool: "delegate".into(),
            roles: vec!["fast".into(), "qa".into(), "coder".into()],
            external_cli_policy: "Custom CLI ban.\r\nSecond line.".into(),
        };
        let rendered_a = orchestration_instructions(&custom);
        let rendered_b = orchestration_instructions(&custom);
        assert_eq!(rendered_a, rendered_b);
        assert!(!rendered_a.contains('\r'));
        assert!(!has_template_placeholder(&rendered_a));

        let ctx = WorkflowCtx {
            id: "h-custom".into(),
            now_ms: 1000,
            input: json!({
                "title": "Custom params",
                "spec": "Run with injected registry",
                "acceptance": [],
                "orchestration": custom,
            }),
        };
        let (_, steps) = Direct.start(&ctx);
        let prompt = match steps.as_slice() {
            [WorkflowStep::PromptManager(prompt)] => prompt,
            other => panic!("expected PromptManager, got {other:?}"),
        };
        assert!(prompt.contains("via the `delegate` tool:"));
        assert_eq!(
            extract_orchestration_roles(prompt),
            vec!["fast", "qa", "coder"]
        );
        assert!(prompt.contains("- Custom CLI ban.\nSecond line.\n"));

        let string_ctx = WorkflowCtx {
            id: "h-str".into(),
            now_ms: 1000,
            input: json!("Plain spec"),
        };
        let (_, str_steps) = Direct.start(&string_ctx);
        let str_prompt = match str_steps.as_slice() {
            [WorkflowStep::PromptManager(prompt)] => prompt,
            other => panic!("expected PromptManager, got {other:?}"),
        };
        assert!(str_prompt.contains(ORCHESTRATION_INSTRUCTIONS));

        let bad_ctx = WorkflowCtx {
            id: "h-bad".into(),
            now_ms: 1000,
            input: json!({
                "spec": "x",
                "orchestration": { "bogus": 1 }
            }),
        };
        let (_, bad_steps) = Direct.start(&bad_ctx);
        assert!(matches!(
            bad_steps.as_slice(),
            [WorkflowStep::Done(Outcome::Failed { .. })]
        ));
    }
}
