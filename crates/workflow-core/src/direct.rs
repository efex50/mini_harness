//! Built-in `"direct"` workflow: one handoff envelope to the Middle Manager, one strict report.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{Outcome, Workflow, WorkflowCtx, WorkflowEvent, WorkflowStep};

const MAX_REPORT_BYTES: usize = 32 * 1024;
const ASK_TTL_SECS: u64 = 86_400;
const CANONICAL_REPORT_KEYS: [&str; 5] = [
    "status",
    "summary",
    "changed_files",
    "tests",
    "open_questions",
];

pub const ORCHESTRATION_INSTRUCTIONS: &str = "\
## Orchestration Rules
- Act strictly as a Project Manager / Orchestrator: do NOT perform all codebase exploration, architecture design, implementation, and review monolithically in your own session (that burns a single account's 5-hour quota).
- ALWAYS delegate work to role subagents via the `subagent` tool: `fast` (quick codebase scanning, searches, summaries, mechanical checks), `designer` (architecture, specs, prompt/UI design), `coder` (code implementation and tests), `advisor` (senior review, second opinion, hard trade-offs), and `research` (web research when available locally). Reuse a worker via `resume_session` for sequential work; spawn separate workers only for parallel tasks.
- Do NOT run external agent CLIs via bash `-p` (e.g. `agy -p`, `claude -p`, `codex -p`, `codex exec`, `mini_harness -p`) on your own. ONLY invoke an external CLI agent via shell `-p` if explicitly requested in the prompt (e.g. \"şu ajanı şu komutla dene\").
";

const REPORT_INSTRUCTIONS: &str = "\
## Final Report Format
End your final message with a ```handoff_report fenced block containing a single strict JSON object.
Fields:
- `status` (required): `\"done\" | \"partial\" | \"blocked\" | \"failed\"`
- `summary` (required): string summarizing the outcome, blocker, or failure
- `changed_files` (optional): string array of modified file paths (default `[]`)
- `tests` (optional): string, object, or array describing test verification
- `open_questions` (optional): string array of questions for the human (default `[]`)

Even if blocked, failed, or a tool call was denied, you MUST still end your final message with a valid ```handoff_report JSON block using `\"status\": \"blocked\"` or `\"failed\"`.

Example:
```handoff_report
{\"status\":\"done\",\"summary\":\"Implemented the requested change and verified tests.\",\"changed_files\":[\"src/lib.rs\"],\"tests\":\"cargo test passed\",\"open_questions\":[]}
```
";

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
    out.push('\n');
    out.push_str(ORCHESTRATION_INSTRUCTIONS);
    out.push('\n');
    out.push_str(REPORT_INSTRUCTIONS);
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
                    "# Handoff {}: human reply\n\n{}\n\nContinue and end your final message with a new ```handoff_report block.\n\n{REPORT_INSTRUCTIONS}",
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

    #[test]
    fn direct_start_and_human_reply_prompts_include_schema_and_blocker_instructions() {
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
        let prompt = match steps.as_slice() {
            [WorkflowStep::PromptManager(prompt)] => prompt,
            other => panic!("expected PromptManager, got {other:?}"),
        };
        for expected in [
            "```handoff_report",
            "status",
            "done",
            "partial",
            "blocked",
            "failed",
            "summary",
            "changed_files",
            "tests",
            "open_questions",
            "tool call was denied",
        ] {
            assert!(
                prompt.contains(expected),
                "start envelope missing `{expected}`:\n{prompt}"
            );
        }
        let example = extract_report_from_text(prompt).expect("example JSON in prompt is valid");
        assert_eq!(example.report.status, ReportStatus::Done);
        for expected in [
            "## Orchestration Rules",
            "`fast`",
            "`designer`",
            "`coder`",
            "`advisor`",
            "`agy -p`",
            "`claude -p`",
            "`codex -p`",
        ] {
            assert!(
                prompt.contains(expected),
                "start envelope missing orchestration rule `{expected}`:\n{prompt}"
            );
        }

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
        for expected in [
            "```handoff_report",
            "status",
            "summary",
            "changed_files",
            "tests",
            "open_questions",
            "blocked",
            "failed",
            "tool call was denied",
        ] {
            assert!(
                reply_prompt.contains(expected),
                "reply prompt missing `{expected}`:\n{reply_prompt}"
            );
        }
    }
}
