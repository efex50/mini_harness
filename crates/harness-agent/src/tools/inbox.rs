#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! `inbox`: opt-in MCP tool allowing an agent session to inspect (`peek`) or consume (`read`)
//! pending queued and steer messages delivered while it is working.

use std::future::Future;
use std::sync::Arc;

use harness_core::inbox::{AgentInbox, InboxKind, format_inbox_tool_output};
use harness_core::tools::ToolResult;
use serde_json::{Value, json};

pub const INBOX_TOOL: &str = "inbox";

#[derive(Clone, Copy)]
pub(crate) enum MessageMode {
    Normal(InboxKind),
    Interrupt,
}

impl MessageMode {
    pub(crate) fn parse(raw: &str) -> anyhow::Result<Self> {
        if raw.trim().eq_ignore_ascii_case("interrupt") {
            return Ok(Self::Interrupt);
        }
        InboxKind::parse_mode(raw).map(Self::Normal).map_err(|_| {
            anyhow::anyhow!(
                "invalid inbox mode `{}` (expected 'queue', 'steer', or 'interrupt')",
                raw.trim()
            )
        })
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Normal(kind) => kind.as_str(),
            Self::Interrupt => "interrupt",
        }
    }

    pub(crate) fn enqueue(
        self,
        inbox: &AgentInbox,
        from: &str,
        text: &str,
    ) -> anyhow::Result<(u64, usize, Self)> {
        // With no active turn to cancel, an interrupt is an ordinary queued message.
        let kind = match self {
            Self::Normal(kind) => kind,
            Self::Interrupt => InboxKind::Queued,
        };
        let msg = inbox.push(from, kind, text)?;
        Ok((msg.id, inbox.len(), Self::Normal(kind)))
    }
}

tokio::task_local! {
    static OPENING_INBOX: Option<Arc<AgentInbox>>;
}

/// Sessions opened inside `fut` receive `inbox` as their session inbox.
/// Child subagents, fork-bases, and advisors explicitly scope their own inbox (or `None`) so a
/// parent's inbox is never leaked to children.
pub async fn with_inbox<F: Future>(inbox: Option<Arc<AgentInbox>>, fut: F) -> F::Output {
    OPENING_INBOX.scope(inbox, fut).await
}

/// Returns the [`AgentInbox`] scoped for the currently opening session, if any.
pub fn current_inbox() -> Option<Arc<AgentInbox>> {
    OPENING_INBOX.try_with(Clone::clone).ok().flatten()
}

/// JSON schema for the `inbox` MCP tool.
pub fn schema() -> Value {
    json!({
        "name": INBOX_TOOL,
        "description": "Inspect or read pending queued/steer messages sent to this session while you are working.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["peek", "read"],
                    "description": "'peek' inspects pending messages without removing them; 'read' drains and returns all pending messages."
                }
            },
            "required": ["action"]
        }
    })
}

/// Executes an `inbox` tool call against `inbox`.
pub fn run_inbox(inbox: &AgentInbox, args: &Value) -> ToolResult {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    match action.to_ascii_lowercase().as_str() {
        "peek" => {
            let items = inbox.peek();
            ToolResult::ok(format_inbox_tool_output(&items, false))
        }
        "read" => {
            let items = inbox.read_all();
            ToolResult::ok(format_inbox_tool_output(&items, true))
        }
        "" => ToolResult::err("inbox requires `action` ('peek' or 'read')"),
        other => ToolResult::err(format!(
            "unknown inbox action `{other}` (expected 'peek' or 'read')"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::inbox::InboxKind;

    #[test]
    fn peek_does_not_consume_and_read_drains() {
        let inbox = AgentInbox::with_defaults();
        inbox.push("user", InboxKind::Queued, "follow up").unwrap();
        inbox
            .push("user", InboxKind::Steer, "also check docs")
            .unwrap();

        let peek = run_inbox(&inbox, &json!({ "action": "peek" }));
        assert!(!peek.is_error);
        assert!(peek.output.contains("Pending (peek) 2 message(s)"));
        assert!(peek.output.contains("follow up"));
        assert_eq!(inbox.len(), 2);

        let read = run_inbox(&inbox, &json!({ "action": "read" }));
        assert!(!read.is_error);
        assert!(read.output.contains("Read and drained 2 message(s)"));
        assert!(read.output.contains("also check docs"));
        assert!(inbox.is_empty());

        let empty = run_inbox(&inbox, &json!({ "action": "read" }));
        assert!(!empty.is_error);
        assert!(empty.output.contains("Inbox is empty"));
    }

    #[test]
    fn rejects_invalid_or_missing_action() {
        let inbox = AgentInbox::with_defaults();
        assert!(run_inbox(&inbox, &json!({})).is_error);
        assert!(run_inbox(&inbox, &json!({ "action": "clear" })).is_error);
    }
}
