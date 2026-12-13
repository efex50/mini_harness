#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! `knowledge`: explicit opt-in MCP tool allowing a Middle Manager task session
//! on a worker to read and update its project's knowledge base via a server-scoped sink.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use harness_core::tools::ToolResult;
use serde_json::{Value, json};

pub const KNOWLEDGE_TOOL: &str = "knowledge";

pub type KnowledgeFuture<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;

pub trait KnowledgeSink: Send + Sync {
    fn call(&self, args: Value) -> KnowledgeFuture<'_>;
}

tokio::task_local! {
    static OPENING_KNOWLEDGE: Option<Arc<dyn KnowledgeSink>>;
}

/// Sessions opened inside `fut` receive `sink` as their `knowledge` sink.
/// Subagent, advisor, fork-base, and broker-forwarded sessions explicitly scope
/// this to `None` so `knowledge` is never inherited.
pub async fn with_knowledge_sink<F: Future>(
    sink: Option<Arc<dyn KnowledgeSink>>,
    fut: F,
) -> F::Output {
    OPENING_KNOWLEDGE.scope(sink, fut).await
}

/// Returns the `KnowledgeSink` scoped for the currently opening session, if any.
pub fn current_knowledge_sink() -> Option<Arc<dyn KnowledgeSink>> {
    OPENING_KNOWLEDGE.try_with(Clone::clone).ok().flatten()
}

/// JSON schema for the Middle Manager `knowledge` tool.
///
/// The server always scopes calls to the task's own project; `project_id` is never trusted to
/// cross project boundaries.
pub fn schema() -> Value {
    json!({
        "name": KNOWLEDGE_TOOL,
        "description": "Search, read, create/update, link, inspect links, delete, or refresh this project's FTS5-indexed knowledge base (wiki). Calls are automatically scoped to this project.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["index", "search", "get", "upsert", "link", "unlink", "links", "delete", "refresh"],
                    "description": "Knowledge base operation to perform."
                },
                "slug": {
                    "type": "string",
                    "description": "Page slug within the project (e.g. 'architecture' or 'arch/fleet')."
                },
                "parent_slug": {
                    "type": "string",
                    "description": "Optional parent page slug for hierarchical docs."
                },
                "kind": {
                    "type": "string",
                    "enum": ["architecture", "decision", "runbook", "note", "reference"],
                    "description": "Page category for upsert or search filter."
                },
                "title": {
                    "type": "string",
                    "description": "Page title (for upsert)."
                },
                "body": {
                    "type": "string",
                    "description": "Markdown page body (for upsert)."
                },
                "query": {
                    "type": "string",
                    "description": "Full-text search query (for search)."
                },
                "limit": {
                    "type": "integer",
                    "description": "Max results (for search, 1-50)."
                },
                "link_kind": {
                    "type": "string",
                    "enum": ["page", "repo_file", "url"],
                    "description": "Link target type (for link/unlink)."
                },
                "relation": {
                    "type": "string",
                    "enum": ["child", "reference", "depends_on", "related"],
                    "description": "Link relation (for link/unlink)."
                },
                "target_slug": {
                    "type": "string",
                    "description": "Target page slug within this project (for link/unlink)."
                },
                "target_ref": {
                    "type": "string",
                    "description": "Target repo file path or URL (for link/unlink)."
                },
                "label": {
                    "type": "string",
                    "description": "Optional short link label."
                }
            },
            "required": ["action"]
        }
    })
}

/// Executes `knowledge` against `sink`.
pub async fn run_knowledge(sink: &dyn KnowledgeSink, raw: &Value) -> ToolResult {
    let Some(obj) = raw.as_object() else {
        return ToolResult::err(format!(
            "invalid arguments for {KNOWLEDGE_TOOL}: expected JSON object"
        ));
    };
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if action.is_empty() {
        return ToolResult::err(format!(
            "invalid arguments for {KNOWLEDGE_TOOL}: missing non-empty `action`"
        ));
    }
    match sink.call(raw.clone()).await {
        Ok(text) => ToolResult::ok(text),
        Err(msg) => ToolResult::err(msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeSink {
        result: Result<String, String>,
    }

    impl KnowledgeSink for FakeSink {
        fn call(&self, _args: Value) -> KnowledgeFuture<'_> {
            let res = self.result.clone();
            Box::pin(async move { res })
        }
    }

    #[test]
    fn schema_has_expected_name_and_action_enum() {
        let s = schema();
        assert_eq!(s["name"], KNOWLEDGE_TOOL);
        assert_eq!(s["inputSchema"]["required"], json!(["action"]));
    }

    #[tokio::test]
    async fn run_knowledge_validates_and_forwards() {
        let ok_sink = FakeSink {
            result: Ok("{\"ok\":true}".to_string()),
        };
        let bad_type = run_knowledge(&ok_sink, &json!("nope")).await;
        assert!(bad_type.is_error);

        let missing_act = run_knowledge(&ok_sink, &json!({})).await;
        assert!(missing_act.is_error);

        let ok = run_knowledge(&ok_sink, &json!({ "action": "index" })).await;
        assert!(!ok.is_error);
        assert_eq!(ok.output, "{\"ok\":true}");

        let err_sink = FakeSink {
            result: Err("forbidden".to_string()),
        };
        let err = run_knowledge(&err_sink, &json!({ "action": "index" })).await;
        assert!(err.is_error);
        assert_eq!(err.output, "forbidden");
    }

    #[tokio::test]
    async fn task_local_scoping_allows_explicit_clearing() {
        let sink: Arc<dyn KnowledgeSink> = Arc::new(FakeSink {
            result: Ok("ok".to_string()),
        });
        assert!(current_knowledge_sink().is_none());
        with_knowledge_sink(Some(sink), async {
            assert!(current_knowledge_sink().is_some());
            with_knowledge_sink(None, async {
                assert!(current_knowledge_sink().is_none());
            })
            .await;
            assert!(current_knowledge_sink().is_some());
        })
        .await;
        assert!(current_knowledge_sink().is_none());
    }
}
