#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! `telegram_reply`: explicit opt-in MCP tool allowing a task session to send
//! a reply back to the originating Telegram chat via a capability-bound sink.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use harness_core::fleet::proto::{TG_RELAY_MAX_CHARS, TgSendError};
use harness_core::tools::ToolResult;
use serde::Deserialize;
use serde_json::{Value, json};

pub const TELEGRAM_REPLY_TOOL: &str = "telegram_reply";

pub type TgReplyFuture<'a> = Pin<Box<dyn Future<Output = Result<(), TgSendError>> + Send + 'a>>;

pub trait TgReplySink: Send + Sync {
    fn send(&self, text: String) -> TgReplyFuture<'_>;
}

tokio::task_local! {
    static OPENING_TG_REPLY: Option<Arc<dyn TgReplySink>>;
}

/// Sessions opened inside `fut` receive `sink` as their `telegram_reply` sink.
/// Subagent, advisor, fork-base, and broker-forwarded sessions explicitly scope
/// this to `None` so `telegram_reply` is never inherited.
pub async fn with_tg_reply<F: Future>(sink: Option<Arc<dyn TgReplySink>>, fut: F) -> F::Output {
    OPENING_TG_REPLY.scope(sink, fut).await
}

/// Returns the `TgReplySink` scoped for the currently opening session, if any.
pub fn current_tg_reply() -> Option<Arc<dyn TgReplySink>> {
    OPENING_TG_REPLY.try_with(Clone::clone).ok().flatten()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TgReplyArgs {
    text: String,
}

/// JSON schema for `telegram_reply` (single required `text: string` field).
pub fn schema() -> Value {
    json!({
        "name": TELEGRAM_REPLY_TOOL,
        "description": format!(
            "Send a message back to the originating Telegram chat for this task. Text is trimmed and truncated to {TG_RELAY_MAX_CHARS} characters."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "text": {
                    "type": "string",
                    "description": "Message text to send to the originating Telegram chat."
                }
            },
            "required": ["text"],
            "additionalProperties": false
        }
    })
}

/// Truncates `s` to at most `max_chars` Unicode scalar values on a valid UTF-8 boundary.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

/// Maps a [`TgSendError`] to a short, readable tool result error string.
pub fn format_send_error(err: &TgSendError) -> String {
    match err {
        TgSendError::Expired => "telegram_reply failed: reply window expired".to_string(),
        TgSendError::Forbidden => {
            "telegram_reply failed: reply is forbidden for this task".to_string()
        }
        TgSendError::RateLimited { retry_after_secs } => {
            format!("telegram_reply failed: rate limited, retry after {retry_after_secs}s")
        }
        TgSendError::TooLarge => {
            "telegram_reply failed: message exceeds Telegram relay size limit".to_string()
        }
        TgSendError::Unavailable => {
            "telegram_reply failed: Telegram relay is currently unavailable".to_string()
        }
    }
}

/// Executes `telegram_reply` against `sink`.
pub async fn run_tg_reply(sink: &dyn TgReplySink, raw: &Value) -> ToolResult {
    let args: TgReplyArgs = match serde_json::from_value(raw.clone()) {
        Ok(v) => v,
        Err(e) => {
            return ToolResult::err(format!("invalid arguments for {TELEGRAM_REPLY_TOOL}: {e}"));
        }
    };
    let trimmed = args.text.trim();
    if trimmed.is_empty() {
        return ToolResult::err("telegram_reply text cannot be empty");
    }
    let text = truncate_chars(trimmed, TG_RELAY_MAX_CHARS);
    match sink.send(text).await {
        Ok(()) => ToolResult::ok("sent"),
        Err(err) => ToolResult::err(format_send_error(&err)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct RecordingSink {
        sent: Mutex<Vec<String>>,
        next_err: Mutex<Option<TgSendError>>,
    }

    impl RecordingSink {
        fn ok() -> Self {
            Self {
                sent: Mutex::new(Vec::new()),
                next_err: Mutex::new(None),
            }
        }

        fn failing(err: TgSendError) -> Self {
            Self {
                sent: Mutex::new(Vec::new()),
                next_err: Mutex::new(Some(err)),
            }
        }

        fn take_sent(&self) -> Vec<String> {
            std::mem::take(&mut self.sent.lock().unwrap())
        }
    }

    impl TgReplySink for RecordingSink {
        fn send(&self, text: String) -> TgReplyFuture<'_> {
            Box::pin(async move {
                if let Some(err) = self.next_err.lock().unwrap().take() {
                    return Err(err);
                }
                self.sent.lock().unwrap().push(text);
                Ok(())
            })
        }
    }

    #[test]
    fn tg_reply_schema_has_only_required_text_field() {
        let s = schema();
        assert_eq!(s["name"], TELEGRAM_REPLY_TOOL);
        let input = &s["inputSchema"];
        assert_eq!(input["type"], "object");
        assert_eq!(input["additionalProperties"], false);
        assert_eq!(input["required"], json!(["text"]));

        let props = input["properties"].as_object().unwrap();
        assert_eq!(props.len(), 1);
        assert_eq!(props["text"]["type"], "string");
        assert!(!props.contains_key("chat_id"));
        assert!(!props.contains_key("target"));
    }

    #[tokio::test]
    async fn tg_reply_rejects_empty_and_unknown_fields() {
        let sink = RecordingSink::ok();

        for empty in ["", "   ", "\n\t "] {
            let res = run_tg_reply(&sink, &json!({ "text": empty })).await;
            assert!(res.is_error, "expected error for {empty:?}");
            assert!(res.output.contains("empty"), "{}", res.output);
        }

        let unknown = run_tg_reply(&sink, &json!({ "text": "hi", "chat_id": 123 })).await;
        assert!(unknown.is_error);
        assert!(
            unknown.output.contains("unknown field"),
            "{}",
            unknown.output
        );

        let target = run_tg_reply(&sink, &json!({ "text": "hi", "target": "me" })).await;
        assert!(target.is_error);
        assert!(target.output.contains("unknown field"), "{}", target.output);

        let missing = run_tg_reply(&sink, &json!({})).await;
        assert!(missing.is_error);

        assert!(sink.take_sent().is_empty());
    }

    #[tokio::test]
    async fn tg_reply_trims_and_truncates_on_char_boundary() {
        let sink = RecordingSink::ok();

        // Build >3500 multi-byte UTF-8 characters ('ğ' is 2 bytes, '😀' is 4 bytes).
        let mut raw = String::from("  ");
        raw.push_str(&"ğ".repeat(TG_RELAY_MAX_CHARS - 1));
        raw.push('😀');
        raw.push_str("tail  ");

        let res = run_tg_reply(&sink, &json!({ "text": raw })).await;
        assert!(!res.is_error, "{}", res.output);
        assert_eq!(res.output, "sent");

        let sent = sink.take_sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].chars().count(), TG_RELAY_MAX_CHARS);
        assert!(sent[0].ends_with('😀'));
        assert!(!sent[0].contains("tail"));
        assert!(!sent[0].starts_with(' '));
    }

    #[tokio::test]
    async fn tg_reply_maps_all_send_error_variants() {
        let cases = [
            (TgSendError::Expired, "expired"),
            (TgSendError::Forbidden, "forbidden"),
            (
                TgSendError::RateLimited {
                    retry_after_secs: 42,
                },
                "42",
            ),
            (TgSendError::TooLarge, "size limit"),
            (TgSendError::Unavailable, "unavailable"),
        ];
        for (err, expected_substr) in cases {
            let sink = RecordingSink::failing(err);
            let res = run_tg_reply(&sink, &json!({ "text": "hello" })).await;
            assert!(res.is_error);
            assert!(
                res.output.to_ascii_lowercase().contains(expected_substr),
                "output `{}` missing `{expected_substr}`",
                res.output
            );
        }
    }

    #[tokio::test]
    async fn tg_reply_task_local_scoping_allows_stripping() {
        assert!(current_tg_reply().is_none());
        let sink: Arc<dyn TgReplySink> = Arc::new(RecordingSink::ok());
        with_tg_reply(Some(sink), async {
            assert!(current_tg_reply().is_some());
            with_tg_reply(None, async {
                assert!(current_tg_reply().is_none());
            })
            .await;
            assert!(current_tg_reply().is_some());
        })
        .await;
        assert!(current_tg_reply().is_none());
    }
}
