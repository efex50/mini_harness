//! Telegram Bot API HTTP client built directly on `harness_core::httpc`.
//!
//! Security guarantees:
//! - [`BotToken`] redacts `Debug`/`Display` (`"bot***"`) and wipes its backing bytes on `Drop`.
//! - No error message or log ever includes the bot token or request URL path.
//! - Multipart uploads use a cryptographically random 16-byte hex boundary, strictly sanitized
//!   `[A-Za-z0-9._-]` filenames, and a 50 MiB payload cap.

use std::fmt;
use std::sync::atomic::{Ordering, compiler_fence};
use std::time::Duration;

use harness_core::fleet::redact::redact_secrets_with_extra;
use harness_core::httpc::{self, Url};
use ring::rand::{SecureRandom, SystemRandom};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::telegram::config::DEFAULT_API_BASE;
use crate::telegram::types::{
    AnswerCallbackQueryRequest, ApiResponse, BotCommand, BotMe, EditMessageTextRequest, FileInfo,
    InlineKeyboardMarkup, LinkPreviewOptions, Message, SendChatActionRequest, SendMessageRequest,
    Update,
};

pub const POLL_RESPONSE_MAX_BYTES: usize = 1024 * 1024;
pub const SEND_RESPONSE_MAX_BYTES: usize = 256 * 1024;
pub const SEND_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_DOCUMENT_BYTES: usize = 50 * 1024 * 1024;
const DOCUMENT_UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// Largest inbound file (the Bot API's own `getFile` limit).
pub const MAX_DOWNLOAD_BYTES: usize = 20 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

/// Telegram bot token wrapper that never formats its secret and wipes memory on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct BotToken(String);

impl BotToken {
    pub fn new(raw: impl Into<String>) -> Result<Self, TelegramError> {
        let s = raw.into().trim().to_string();
        if s.is_empty()
            || s.chars()
                .any(|c| c.is_control() || c.is_whitespace() || c == '/')
        {
            return Err(TelegramError::InvalidInput(
                "bot token is empty or contains invalid characters".to_string(),
            ));
        }
        Ok(Self(s))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for BotToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("bot***")
    }
}

impl fmt::Display for BotToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("bot***")
    }
}

impl Drop for BotToken {
    fn drop(&mut self) {
        // SAFETY: Setting every byte to 0 is always valid UTF-8.
        let bytes = unsafe { self.0.as_bytes_mut() };
        for b in bytes.iter_mut() {
            // Volatile write prevents the optimizer from eliding the zeroization.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        compiler_fence(Ordering::SeqCst);
    }
}

/// Typed Telegram Bot API error; all variants are strictly scrubbed of the bot token and URL path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramError {
    /// HTTP 409 Conflict (another poller or active webhook).
    Conflict { description: String },
    /// HTTP 429 Too Many Requests with `retry_after` seconds.
    RateLimited {
        retry_after_secs: u64,
        description: String,
    },
    /// Non-2xx or `ok: false` API response.
    Api {
        status: u16,
        error_code: Option<i64>,
        description: String,
    },
    /// Network, DNS, TLS, timeout, or HTTP framing error.
    Transport(String),
    /// Invalid caller input (e.g. oversized document or bad base URL).
    InvalidInput(String),
}

impl TelegramError {
    /// Returns `true` when Telegram rejected a message due to HTML entity parsing failure
    /// (`HTTP 400` / `error_code == 400` with `"can't parse entities"`).
    pub fn is_parse_entities_error(&self) -> bool {
        match self {
            TelegramError::Api {
                status,
                error_code,
                description,
            } => {
                (*status == 400 || *error_code == Some(400))
                    && description
                        .to_ascii_lowercase()
                        .contains("can't parse entities")
            }
            _ => false,
        }
    }
}

impl fmt::Display for TelegramError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TelegramError::Conflict { description } => {
                write!(f, "telegram 409 conflict: {description}")
            }
            TelegramError::RateLimited {
                retry_after_secs,
                description,
            } => write!(
                f,
                "telegram 429 rate limited (retry_after={retry_after_secs}s): {description}"
            ),
            TelegramError::Api {
                status,
                error_code,
                description,
            } => write!(
                f,
                "telegram API error (status={status}, code={error_code:?}): {description}"
            ),
            TelegramError::Transport(msg) => write!(f, "telegram transport error: {msg}"),
            TelegramError::InvalidInput(msg) => write!(f, "telegram invalid input: {msg}"),
        }
    }
}

impl std::error::Error for TelegramError {}

#[derive(Clone)]
pub struct TelegramClient {
    token: BotToken,
    api_base: String,
}

impl fmt::Debug for TelegramClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramClient")
            .field("token", &self.token)
            .field("api_base", &self.api_base)
            .finish()
    }
}

impl TelegramClient {
    pub fn new(token: BotToken, api_base: Option<String>) -> Result<Self, TelegramError> {
        let base = api_base
            .unwrap_or_else(|| DEFAULT_API_BASE.to_string())
            .trim()
            .trim_end_matches('/')
            .to_string();
        let parsed = Url::parse(&base).map_err(|e| {
            TelegramError::InvalidInput(scrub_error(&e.to_string(), token.expose()))
        })?;
        let is_local = matches!(parsed.host.as_str(), "127.0.0.1" | "localhost" | "::1");
        if !parsed.https && !is_local {
            return Err(TelegramError::InvalidInput(
                "telegram api_base must use https:// (http:// is allowed only for loopback tests)"
                    .to_string(),
            ));
        }
        Ok(Self {
            token,
            api_base: base,
        })
    }

    pub fn token_str(&self) -> &str {
        self.token.expose()
    }

    fn build_method_url(&self, method: &str, query: Option<&str>) -> Result<Url, TelegramError> {
        let raw = match query {
            Some(q) if !q.is_empty() => {
                format!(
                    "{}/bot{}/{}?{}",
                    self.api_base,
                    self.token.expose(),
                    method,
                    q
                )
            }
            _ => format!("{}/bot{}/{}", self.api_base, self.token.expose(), method),
        };
        Url::parse(&raw).map_err(|_| {
            TelegramError::InvalidInput(format!("failed to construct Telegram URL for `{method}`"))
        })
    }

    async fn call_raw<T: DeserializeOwned>(
        &self,
        http_method: &str,
        tg_method: &str,
        query: Option<&str>,
        headers: &[(String, String)],
        body: &[u8],
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<T, TelegramError> {
        let url = self.build_method_url(tg_method, query)?;
        let addrs = url
            .resolve_with_timeout(timeout.min(SEND_TIMEOUT))
            .await
            .map_err(|e| {
                TelegramError::Transport(scrub_error(&format!("{e:#}"), self.token.expose()))
            })?;
        let resp = httpc::request_with_timeout(
            &url,
            &addrs,
            http_method,
            headers,
            body,
            timeout,
            max_bytes,
        )
        .await
        .map_err(|e| {
            TelegramError::Transport(scrub_error(&format!("{e:#}"), self.token.expose()))
        })?;

        let parsed = serde_json::from_slice::<ApiResponse<T>>(&resp.body);
        match parsed {
            Ok(api) if api.ok && (200..300).contains(&resp.status) => {
                api.result.ok_or_else(|| TelegramError::Api {
                    status: resp.status,
                    error_code: api.error_code,
                    description: format!("missing result field in `{tg_method}` response"),
                })
            }
            Ok(api) => {
                let code = api.error_code.unwrap_or(i64::from(resp.status));
                let desc = scrub_error(
                    api.description.as_deref().unwrap_or("telegram API error"),
                    self.token.expose(),
                );
                if resp.status == 409 || code == 409 {
                    return Err(TelegramError::Conflict { description: desc });
                }
                if resp.status == 429 || code == 429 {
                    let retry_after = api
                        .parameters
                        .and_then(|p| p.retry_after)
                        .unwrap_or(5)
                        .clamp(1, 300);
                    return Err(TelegramError::RateLimited {
                        retry_after_secs: retry_after,
                        description: desc,
                    });
                }
                Err(TelegramError::Api {
                    status: resp.status,
                    error_code: api.error_code,
                    description: desc,
                })
            }
            Err(_) => {
                if resp.status == 409 {
                    return Err(TelegramError::Conflict {
                        description: "HTTP 409 Conflict".to_string(),
                    });
                }
                if resp.status == 429 {
                    return Err(TelegramError::RateLimited {
                        retry_after_secs: 5,
                        description: "HTTP 429 Too Many Requests".to_string(),
                    });
                }
                Err(TelegramError::Api {
                    status: resp.status,
                    error_code: None,
                    description: format!(
                        "malformed JSON response from Telegram `{tg_method}` (HTTP {})",
                        resp.status
                    ),
                })
            }
        }
    }

    async fn post_json<Req: serde::Serialize, Resp: DeserializeOwned>(
        &self,
        tg_method: &str,
        req: &Req,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Resp, TelegramError> {
        let body = serde_json::to_vec(req).map_err(|e| {
            TelegramError::InvalidInput(scrub_error(&e.to_string(), self.token.expose()))
        })?;
        let headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        self.call_raw("POST", tg_method, None, &headers, &body, timeout, max_bytes)
            .await
    }

    pub async fn get_me(&self) -> Result<BotMe, TelegramError> {
        self.call_raw(
            "GET",
            "getMe",
            None,
            &[],
            &[],
            SEND_TIMEOUT,
            SEND_RESPONSE_MAX_BYTES,
        )
        .await
    }

    /// Long-polls Telegram for updates (`timeout_secs` defaults to 25 -> 35s HTTP timeout, 1 MiB cap).
    pub async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_secs: u64,
    ) -> Result<Vec<Update>, TelegramError> {
        let mut query = format!(
            "timeout={timeout_secs}&limit=20&allowed_updates=%5B%22message%22%2C%22callback_query%22%5D"
        );
        if let Some(off) = offset {
            query = format!("offset={off}&{query}");
        }
        let http_timeout = Duration::from_secs(timeout_secs.saturating_add(10).max(10));
        self.call_raw(
            "GET",
            "getUpdates",
            Some(&query),
            &[],
            &[],
            http_timeout,
            POLL_RESPONSE_MAX_BYTES,
        )
        .await
    }

    pub async fn send_message(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        reply_to: Option<i64>,
        html_text: String,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> Result<Message, TelegramError> {
        let req = SendMessageRequest {
            chat_id,
            message_thread_id: thread_id,
            text: html_text,
            parse_mode: "HTML",
            reply_to_message_id: reply_to,
            reply_markup,
            link_preview_options: None,
        };
        self.post_json("sendMessage", &req, SEND_TIMEOUT, SEND_RESPONSE_MAX_BYTES)
            .await
    }

    /// Sends an HTML message with no inline keyboard and link previews explicitly disabled.
    pub async fn send_message_no_preview(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        reply_to: Option<i64>,
        html_text: String,
    ) -> Result<Message, TelegramError> {
        let req = SendMessageRequest {
            chat_id,
            message_thread_id: thread_id,
            text: html_text,
            parse_mode: "HTML",
            reply_to_message_id: reply_to,
            reply_markup: None,
            link_preview_options: Some(LinkPreviewOptions { is_disabled: true }),
        };
        self.post_json("sendMessage", &req, SEND_TIMEOUT, SEND_RESPONSE_MAX_BYTES)
            .await
    }

    pub async fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        html_text: String,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> Result<Value, TelegramError> {
        let req = EditMessageTextRequest {
            chat_id,
            message_id,
            text: html_text,
            parse_mode: "HTML",
            reply_markup,
        };
        self.post_json(
            "editMessageText",
            &req,
            SEND_TIMEOUT,
            SEND_RESPONSE_MAX_BYTES,
        )
        .await
    }

    pub async fn answer_callback_query(
        &self,
        callback_query_id: impl Into<String>,
        text: Option<String>,
        show_alert: bool,
    ) -> Result<bool, TelegramError> {
        let req = AnswerCallbackQueryRequest {
            callback_query_id: callback_query_id.into(),
            text,
            show_alert: show_alert.then_some(true),
        };
        self.post_json(
            "answerCallbackQuery",
            &req,
            SEND_TIMEOUT,
            SEND_RESPONSE_MAX_BYTES,
        )
        .await
    }

    pub async fn send_chat_action(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        action: impl Into<String>,
    ) -> Result<bool, TelegramError> {
        let req = SendChatActionRequest {
            chat_id,
            message_thread_id: thread_id,
            action: action.into(),
        };
        self.post_json(
            "sendChatAction",
            &req,
            SEND_TIMEOUT,
            SEND_RESPONSE_MAX_BYTES,
        )
        .await
    }

    /// Deletes one message (used to remove a pasted login code from the chat).
    pub async fn delete_message(
        &self,
        chat_id: i64,
        message_id: i64,
    ) -> Result<bool, TelegramError> {
        self.post_json(
            "deleteMessage",
            &json!({ "chat_id": chat_id, "message_id": message_id }),
            SEND_TIMEOUT,
            SEND_RESPONSE_MAX_BYTES,
        )
        .await
    }

    pub async fn delete_webhook(&self, drop_pending_updates: bool) -> Result<bool, TelegramError> {
        self.post_json(
            "deleteWebhook",
            &json!({ "drop_pending_updates": drop_pending_updates }),
            SEND_TIMEOUT,
            SEND_RESPONSE_MAX_BYTES,
        )
        .await
    }

    pub async fn get_my_commands(&self) -> Result<Vec<BotCommand>, TelegramError> {
        self.post_json(
            "getMyCommands",
            &json!({}),
            SEND_TIMEOUT,
            SEND_RESPONSE_MAX_BYTES,
        )
        .await
    }

    pub async fn set_my_commands(&self, commands: &[BotCommand]) -> Result<(), TelegramError> {
        BotCommand::validate_list(commands).map_err(TelegramError::InvalidInput)?;
        let _: bool = self
            .post_json(
                "setMyCommands",
                &json!({ "commands": commands }),
                SEND_TIMEOUT,
                SEND_RESPONSE_MAX_BYTES,
            )
            .await?;
        Ok(())
    }

    pub async fn delete_my_commands(&self) -> Result<(), TelegramError> {
        let _: bool = self
            .post_json(
                "deleteMyCommands",
                &json!({}),
                SEND_TIMEOUT,
                SEND_RESPONSE_MAX_BYTES,
            )
            .await?;
        Ok(())
    }

    /// Deletes the command menu for one scope. `scope` and `language_code` are sent only when set.
    pub async fn delete_my_commands_in_scope(
        &self,
        scope: Option<Value>,
        language_code: Option<&str>,
    ) -> Result<(), TelegramError> {
        let mut body = json!({});
        if let Some(scope) = scope {
            body["scope"] = scope;
        }
        if let Some(language_code) = language_code {
            body["language_code"] = json!(language_code);
        }
        let _: bool = self
            .post_json(
                "deleteMyCommands",
                &body,
                SEND_TIMEOUT,
                SEND_RESPONSE_MAX_BYTES,
            )
            .await?;
        Ok(())
    }

    /// Sets the command menu for one scope. `scope` is sent only when set.
    pub async fn set_my_commands_in_scope(
        &self,
        commands: &[BotCommand],
        scope: Option<Value>,
    ) -> Result<(), TelegramError> {
        BotCommand::validate_list(commands).map_err(TelegramError::InvalidInput)?;
        let mut body = json!({ "commands": commands });
        if let Some(scope) = scope {
            body["scope"] = scope;
        }
        let _: bool = self
            .post_json(
                "setMyCommands",
                &body,
                SEND_TIMEOUT,
                SEND_RESPONSE_MAX_BYTES,
            )
            .await?;
        Ok(())
    }

    /// Sets the chat menu button for the default (`None`) or one chat.
    pub async fn set_chat_menu_button(
        &self,
        chat_id: Option<i64>,
        menu_type: &str,
    ) -> Result<(), TelegramError> {
        let mut body = json!({ "menu_button": { "type": menu_type } });
        if let Some(chat_id) = chat_id {
            body["chat_id"] = json!(chat_id);
        }
        let _: bool = self
            .post_json(
                "setChatMenuButton",
                &body,
                SEND_TIMEOUT,
                SEND_RESPONSE_MAX_BYTES,
            )
            .await?;
        Ok(())
    }

    pub async fn get_file(&self, file_id: &str) -> Result<FileInfo, TelegramError> {
        self.post_json(
            "getFile",
            &json!({ "file_id": file_id }),
            SEND_TIMEOUT,
            SEND_RESPONSE_MAX_BYTES,
        )
        .await
    }

    /// Fetches a file named by [`Self::get_file`]. Errors are fixed strings, so neither the
    /// token nor the path can leak through them.
    pub async fn download_file(
        &self,
        file_path: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, TelegramError> {
        let safe = !file_path.is_empty()
            && !file_path.starts_with('/')
            && !file_path.contains("..")
            && file_path
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'));
        if !safe {
            return Err(TelegramError::InvalidInput(
                "unsafe file path from Telegram".to_string(),
            ));
        }
        let max_bytes = max_bytes.min(MAX_DOWNLOAD_BYTES);
        let fail = || TelegramError::Transport("file download failed".to_string());
        let url = Url::parse(&format!(
            "{}/file/bot{}/{file_path}",
            self.api_base,
            self.token.expose()
        ))
        .map_err(|_| fail())?;
        let addrs = url
            .resolve_with_timeout(SEND_TIMEOUT)
            .await
            .map_err(|_| fail())?;
        // The cap covers the whole response, so leave room for headers and chunk framing.
        let resp = httpc::request_with_timeout(
            &url,
            &addrs,
            "GET",
            &[],
            &[],
            DOWNLOAD_TIMEOUT,
            max_bytes + 64 * 1024,
        )
        .await
        .map_err(|_| fail())?;
        if resp.status != 200 {
            return Err(TelegramError::Api {
                status: resp.status,
                error_code: None,
                description: "file download rejected".to_string(),
            });
        }
        if resp.body.len() > max_bytes {
            return Err(TelegramError::InvalidInput(
                "file exceeds the size cap".to_string(),
            ));
        }
        Ok(resp.body)
    }

    /// Uploads an attachment via `multipart/form-data` (50 MiB cap).
    pub async fn send_document(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        reply_to: Option<i64>,
        caption_html: Option<&str>,
        filename: &str,
        bytes: &[u8],
    ) -> Result<Message, TelegramError> {
        if bytes.len() > MAX_DOCUMENT_BYTES {
            return Err(TelegramError::InvalidInput(format!(
                "document exceeds {} byte cap",
                MAX_DOCUMENT_BYTES
            )));
        }
        let safe_name = sanitize_filename(filename);
        let boundary = random_boundary()?;
        let mut body = Vec::with_capacity(bytes.len() + 512);

        push_multipart_field(&mut body, &boundary, "chat_id", &chat_id.to_string());
        if let Some(tid) = thread_id {
            push_multipart_field(&mut body, &boundary, "message_thread_id", &tid.to_string());
        }
        if let Some(reply) = reply_to {
            push_multipart_field(
                &mut body,
                &boundary,
                "reply_to_message_id",
                &reply.to_string(),
            );
        }
        if let Some(cap) = caption_html.filter(|c| !c.is_empty()) {
            push_multipart_field(&mut body, &boundary, "caption", cap);
            push_multipart_field(&mut body, &boundary, "parse_mode", "HTML");
        }
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"document\"; filename=\"{safe_name}\"\r\n\
                 Content-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let headers = vec![(
            "Content-Type".to_string(),
            format!("multipart/form-data; boundary={boundary}"),
        )];
        self.call_raw(
            "POST",
            "sendDocument",
            None,
            &headers,
            &body,
            DOCUMENT_UPLOAD_TIMEOUT,
            SEND_RESPONSE_MAX_BYTES,
        )
        .await
    }
}

fn push_multipart_field(out: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    out.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
    );
    out.extend_from_slice(value.as_bytes());
    out.extend_from_slice(b"\r\n");
}

fn random_boundary() -> Result<String, TelegramError> {
    let mut buf = [0u8; 16];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| TelegramError::Transport("failed to generate random boundary".to_string()))?;
    let mut hex = String::with_capacity(38);
    hex.push_str("mh_tg_");
    for b in buf {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(hex)
}

/// Strictly sanitizes a filename to `[A-Za-z0-9._-]`, preventing header/path injection.
pub fn sanitize_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "output.txt".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Scrubs any occurrence of `token` (and general secret patterns) from error messages.
pub fn scrub_error(msg: &str, token: &str) -> String {
    let scrubbed = redact_secrets_with_extra(msg, &[token]);
    // Also strip any `/bot.../` path segment defensively.
    if let Some(idx) = scrubbed.find("/bot") {
        let prefix = &scrubbed[..idx];
        let rest = &scrubbed[idx + 4..];
        let tail = rest
            .find(['/', '?', ' ', '\r', '\n'])
            .map(|end| &rest[end..])
            .unwrap_or("");
        return format!("{prefix}/bot[REDACTED]{tail}");
    }
    scrubbed
}
