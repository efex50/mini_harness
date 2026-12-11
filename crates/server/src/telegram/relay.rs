//! Dedicated bounded consumer for Middle Manager -> Telegram relayed messages (`fleet/tg_send`).
//!
//! Security contract:
//! - Model output is NEVER treated as raw HTML: it is redacted first and converted from safe
//!   Markdown into Telegram HTML (raw HTML tags escaped, unsafe URL schemes rejected).
//! - Relayed messages carry a fixed `📁 <b>{project_id}</b>` header, NO `reply_markup`, and
//!   link previews disabled.
//! - Oversized HTML output is chunked with `split_html_preserving_pre` (`<= MAX_CHUNK_CHARS`)
//!   while keeping formatting tags balanced across chunk boundaries.
//! - Uses its own bounded mpsc channel (cap 64), never `admin_events_tx`.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::sync::Arc;

use harness_core::fleet::proto::{TgSendError, TgSendOutcome};
use tokio::sync::{mpsc, oneshot, watch};

use crate::fleet::server::origin::RelayTarget;
use crate::telegram::TelegramHub;
use crate::telegram::client::TelegramError;
use crate::telegram::render::{
    MAX_CHUNK_CHARS, escape_html, markdown_to_telegram_html, redact_for_telegram,
    split_html_preserving_pre,
};

/// Bounded capacity of the server-internal MM -> Telegram relay channel.
pub const RELAY_CHANNEL_CAP: usize = 64;

/// One authorized relay request queued from `fleet/tg_send` to the Telegram consumer.
pub struct RelayRequest {
    pub target: RelayTarget,
    pub text: String,
    pub reply_tx: oneshot::Sender<TgSendOutcome>,
}

/// Formats a relayed Middle Manager message with its fixed project header, redacting secrets
/// (including the bot token if configured) and rendering safe Telegram HTML from Markdown.
pub fn format_relay_html(project_id: &str, text: &str, bot_token: Option<&str>) -> String {
    let redacted = redact_for_telegram(text, bot_token);
    let md_html = markdown_to_telegram_html(&redacted);
    format!("📁 <b>{}</b>\n{}", escape_html(project_id), md_html)
}

/// Maps a `TelegramHub::send_html_no_preview` error into a wire-level [`TgSendOutcome`].
pub(crate) fn map_telegram_error(err: &TelegramError) -> TgSendOutcome {
    match err {
        TelegramError::RateLimited {
            retry_after_secs, ..
        } => TgSendOutcome::Denied {
            reason: TgSendError::RateLimited {
                retry_after_secs: u32::try_from(*retry_after_secs).unwrap_or(u32::MAX),
            },
        },
        _ => TgSendOutcome::Denied {
            reason: TgSendError::Unavailable,
        },
    }
}

/// Background consumer draining [`RelayRequest`]s until shutdown or channel close.
pub(crate) async fn run_relay_consumer(
    hub: Arc<TelegramHub>,
    mut rx: mpsc::Receiver<RelayRequest>,
    mut sd: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = sd.changed() => {
                if *sd.borrow() {
                    break;
                }
            }
            maybe_req = rx.recv() => {
                let Some(req) = maybe_req else {
                    break;
                };
                let html = format_relay_html(&req.target.project_id, &req.text, hub.token_str());
                let chunks = split_html_preserving_pre(&html, MAX_CHUNK_CHARS);
                let mut outcome = TgSendOutcome::Sent;
                for chunk in chunks {
                    if let Err(ref err) = hub
                        .send_html_no_preview(
                            req.target.chat_id,
                            req.target.thread_id,
                            None,
                            chunk,
                        )
                        .await
                    {
                        outcome = map_telegram_error(err);
                        break;
                    }
                }
                let _ = req.reply_tx.send(outcome);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_relay_html_escapes_and_redacts_secrets() {
        let secret = format!("mht_{}", "a1".repeat(32));
        let token = "123456:ABC-DEF_secret_bot_token";
        let input = format!("<b>hi</b> {secret} and {token} <script>alert(1)</script>");
        let out = format_relay_html("mini_harness", &input, Some(token));
        assert!(out.starts_with("📁 <b>mini_harness</b>\n"));
        assert!(!out.contains(&secret));
        assert!(!out.contains(token));
        assert!(!out.contains("<script>"));
        assert!(out.contains("&lt;b&gt;hi&lt;/b&gt;"));
        assert!(out.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    }

    #[test]
    fn format_relay_html_renders_markdown_and_rejects_unsafe_links() {
        let input = "## Status\n- **done** `snake_case` [ok](https://example.com) [bad](javascript:alert(1))";
        let out = format_relay_html("mini_harness", input, None);
        assert!(out.starts_with("📁 <b>mini_harness</b>\n"));
        assert!(out.contains("<b>Status</b>"));
        assert!(out.contains("• <b>done</b> <code>snake_case</code>"));
        assert!(out.contains("<a href=\"https://example.com\">ok</a>"));
        assert!(!out.contains("javascript:alert(1)\">"));
        assert!(out.contains("[bad](javascript:alert(1))"));
    }

    #[test]
    fn map_telegram_error_maps_429_to_rate_limited() {
        let err = TelegramError::RateLimited {
            retry_after_secs: 17,
            description: "slow down".into(),
        };
        assert_eq!(
            map_telegram_error(&err),
            TgSendOutcome::Denied {
                reason: TgSendError::RateLimited {
                    retry_after_secs: 17
                }
            }
        );
        let other = TelegramError::Transport("timeout".into());
        assert_eq!(
            map_telegram_error(&other),
            TgSendOutcome::Denied {
                reason: TgSendError::Unavailable
            }
        );
    }
}
