#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! `bug_report`: raw harness bug reports from the agents of a fleet task, delivered through a
//! task-scoped sink. Unlike the other attached sinks, subagents inherit it. The agent-facing
//! arguments are only `title` and `detail`; classification belongs to the server.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use harness_core::tools::ToolResult;
use serde::Deserialize;
use serde_json::{Value, json};

use super::tg_reply::truncate_chars;

pub const BUG_REPORT_TOOL: &str = "bug_report";

pub const BUG_TITLE_MAX_CHARS: usize = 200;
pub const BUG_DETAIL_MAX_CHARS: usize = 6000;

/// A validated report. `role` is informational and never comes from the agent.
#[derive(Clone, PartialEq, Eq)]
pub struct BugReport {
    pub title: String,
    pub detail: Option<String>,
    pub role: Option<String>,
}

/// Resolves to the report id, or an error message for the agent.
pub type BugFuture<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;

pub trait BugSink: Send + Sync {
    fn report(&self, report: BugReport) -> BugFuture<'_>;
}

struct RoleSink {
    inner: Arc<dyn BugSink>,
    role: String,
}

impl BugSink for RoleSink {
    fn report(&self, mut report: BugReport) -> BugFuture<'_> {
        // The wrapper closest to the reporter runs first, so a child's role wins.
        report.role.get_or_insert_with(|| self.role.clone());
        self.inner.report(report)
    }
}

/// `sink` tagging reports with `role` (unchanged when `role` is blank).
pub fn with_role(sink: Arc<dyn BugSink>, role: &str) -> Arc<dyn BugSink> {
    let role = role.trim();
    if role.is_empty() {
        return sink;
    }
    Arc::new(RoleSink {
        inner: sink,
        role: role.to_string(),
    })
}

tokio::task_local! {
    static OPENING_BUG_SINK: Option<Arc<dyn BugSink>>;
}

/// Sessions opened and subagent runs prepared inside `fut` receive `sink`. Task-locals do not
/// cross `tokio::spawn`, so spawned runs carry the captured sink themselves.
pub async fn with_bug_sink<F: Future>(sink: Option<Arc<dyn BugSink>>, fut: F) -> F::Output {
    OPENING_BUG_SINK.scope(sink, fut).await
}

/// Returns the `BugSink` scoped for the current task, if any.
pub fn current_bug_sink() -> Option<Arc<dyn BugSink>> {
    OPENING_BUG_SINK.try_with(Clone::clone).ok().flatten()
}

pub fn schema() -> Value {
    json!({
        "name": BUG_REPORT_TOOL,
        "description": "Report a suspected mini_harness bug, or a security/permission/sandbox restriction that blocks legitimate work. Do not work around the restriction. Report each problem once, then continue with what you can do or tell the user. Never include secrets or personal user content. Only for problems of the harness and its tools, not for bugs in the project being worked on.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "Short summary of the problem."
                },
                "detail": {
                    "type": "string",
                    "description": "What you did, what happened, and the exact error."
                }
            },
            "required": ["title"],
            "additionalProperties": false
        }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BugReportArgs {
    title: String,
    #[serde(default)]
    detail: Option<String>,
}

/// Executes `bug_report` against `sink`.
pub async fn run_bug_report(sink: &dyn BugSink, raw: &Value) -> ToolResult {
    let args: BugReportArgs = match serde_json::from_value(raw.clone()) {
        Ok(v) => v,
        Err(e) => {
            return ToolResult::err(format!("invalid arguments for {BUG_REPORT_TOOL}: {e}"));
        }
    };
    let title = args.title.trim();
    if title.is_empty() {
        return ToolResult::err("bug_report title cannot be empty");
    }
    let report = BugReport {
        title: truncate_chars(title, BUG_TITLE_MAX_CHARS),
        detail: args
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(|d| truncate_chars(d, BUG_DETAIL_MAX_CHARS)),
        role: None,
    };
    match sink.report(report).await {
        Ok(id) => ToolResult::ok(format!("bug report recorded: {id}")),
        Err(msg) => ToolResult::err(format!("bug report not recorded: {msg}")),
    }
}

/// Test double recording every report.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct RecordingBugSink(pub(crate) std::sync::Mutex<Vec<BugReport>>);

#[cfg(test)]
impl BugSink for RecordingBugSink {
    fn report(&self, report: BugReport) -> BugFuture<'_> {
        self.0.lock().unwrap().push(report);
        Box::pin(async { Ok("7".to_string()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_missing_blank_and_unknown_fields() {
        let sink = RecordingBugSink::default();
        for args in [
            json!({}),
            json!({ "title": "  " }),
            json!({ "title": "t", "severity": "high" }),
            json!({ "title": "t", "role": "coder" }),
            json!("t"),
        ] {
            assert!(run_bug_report(&sink, &args).await.is_error, "{args}");
        }
        assert!(sink.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn truncates_on_char_boundary_and_returns_the_id() {
        let sink = RecordingBugSink::default();
        let args = json!({
            "title": "ş".repeat(BUG_TITLE_MAX_CHARS + 5),
            "detail": "ğ".repeat(BUG_DETAIL_MAX_CHARS + 5),
        });
        let res = run_bug_report(&sink, &args).await;
        assert!(!res.is_error);
        assert_eq!(res.output, "bug report recorded: 7");
        let sent = sink.0.lock().unwrap();
        assert_eq!(sent[0].title.chars().count(), BUG_TITLE_MAX_CHARS);
        assert_eq!(
            sent[0].detail.as_ref().unwrap().chars().count(),
            BUG_DETAIL_MAX_CHARS
        );
    }

    #[tokio::test]
    async fn innermost_role_wins_and_scope_can_be_cleared() {
        let recording = Arc::new(RecordingBugSink::default());
        let sink: Arc<dyn BugSink> = recording.clone();
        let child = with_role(with_role(sink.clone(), "designer"), "coder");
        run_bug_report(child.as_ref(), &json!({ "title": "t" })).await;
        assert_eq!(
            recording.0.lock().unwrap()[0].role.as_deref(),
            Some("coder")
        );

        assert!(current_bug_sink().is_none());
        with_bug_sink(Some(sink), async {
            assert!(current_bug_sink().is_some());
            with_bug_sink(None, async { assert!(current_bug_sink().is_none()) }).await;
        })
        .await;
    }
}
