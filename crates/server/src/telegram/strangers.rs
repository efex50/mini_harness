//! Bounded inbox of private messages from people who are not allowlisted
//! (`<data>/telegram/unregistered.json`), read by `tg_contacts` and the host `tg-send` CLI.
//!
//! Security contract: recording never replies, activation/token messages are never stored, stored
//! strings are redacted, no file ids or contents are kept, and everything here is untrusted.

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use harness_core::sync::lock_or_recover;
use serde::{Deserialize, Serialize};

use crate::fleet::store_util::now_unix;
use crate::telegram::TelegramHub;
use crate::telegram::acl::{ACL_DIR, TelegramAcl};
use crate::telegram::activation::{is_known, is_secret_message, private_sender};
use crate::telegram::auth::{INBOUND_RATE_LIMIT_WINDOW, InboundRateLimiter};
use crate::telegram::config::TelegramConfig;
use crate::telegram::render::redact_for_telegram;
use crate::telegram::types::{Message, User};

const FILE_NAME: &str = "unregistered.json";
const VERSION: u32 = 1;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TEXT_CHARS: usize = 500;
const MAX_NAME_CHARS: usize = 100;
const MAX_PER_CHAT: usize = 10;
const MAX_TOTAL: usize = 200;
const MAX_AGE_SECS: i64 = 30 * 24 * 60 * 60;
/// Recorded messages per minute, per sender and overall.
const RATE_PER_SENDER: usize = 10;
const RATE_TOTAL: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StrangerMessage {
    pub chat_id: i64,
    pub user_id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub username: String,
    pub date: i64,
    pub message_id: i64,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub attachment: String,
}

#[derive(Serialize, Deserialize)]
struct InboxFile {
    version: u32,
    messages: Vec<StrangerMessage>,
}

/// Write serialization and flood limits of the inbox.
pub(super) struct StrangerInbox {
    write_lock: Arc<Mutex<()>>,
    per_sender: InboundRateLimiter,
    total: InboundRateLimiter,
}

impl Default for StrangerInbox {
    fn default() -> Self {
        Self {
            write_lock: Arc::default(),
            per_sender: InboundRateLimiter::new(RATE_PER_SENDER, INBOUND_RATE_LIMIT_WINDOW),
            total: InboundRateLimiter::new(RATE_TOTAL, INBOUND_RATE_LIMIT_WINDOW),
        }
    }
}

pub(crate) fn inbox_path(data_dir: &Path) -> PathBuf {
    data_dir.join(ACL_DIR).join(FILE_NAME)
}

/// Stored messages that are still young enough, oldest first. A missing or corrupt file is empty.
pub(crate) fn load(path: &Path, now: i64) -> Vec<StrangerMessage> {
    let read = || -> Option<InboxFile> {
        if !std::fs::symlink_metadata(path).ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .ok()?
            .take(MAX_FILE_BYTES)
            .read_to_end(&mut bytes)
            .ok()?;
        serde_json::from_slice(&bytes).ok()
    };
    let mut messages = read()
        .filter(|f| f.version == VERSION)
        .map(|f| f.messages)
        .unwrap_or_default();
    messages.retain(|m| m.date >= now.saturating_sub(MAX_AGE_SECS));
    messages
}

/// Adds `entry` and applies the age, per-chat and total limits.
fn append(path: &Path, entry: StrangerMessage, now: i64) -> std::io::Result<()> {
    let mut messages = load(path, now);
    messages.retain(|m| m.chat_id != entry.chat_id || m.message_id != entry.message_id);
    messages.push(entry);
    messages.sort_by_key(|m| m.date);
    // Newest first while counting, so the oldest are the ones dropped.
    messages.reverse();
    let mut per_chat: HashMap<i64, usize> = HashMap::new();
    messages.retain(|m| {
        let seen = per_chat.entry(m.chat_id).or_default();
        *seen += 1;
        *seen <= MAX_PER_CHAT
    });
    messages.truncate(MAX_TOTAL);
    messages.reverse();

    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    let bytes = serde_json::to_vec(&InboxFile {
        version: VERSION,
        messages,
    })?;
    // Created with mode 0600 and renamed over the old file.
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn attachment_kind(msg: &Message) -> &'static str {
    if !msg.photo.is_empty() {
        "photo"
    } else if msg.voice.is_some() {
        "voice"
    } else if msg.audio.is_some() {
        "audio"
    } else if msg.video_note.is_some() {
        "video_note"
    } else if msg.animation.is_some() {
        // Telegram sends animations with `document` set too.
        "animation"
    } else if msg.video.is_some() {
        "video"
    } else if msg.document.is_some() {
        "document"
    } else {
        ""
    }
}

fn entry(from: &User, msg: &Message, bot_token: Option<&str>, now: i64) -> StrangerMessage {
    // Redact before clipping, so a cut secret cannot slip past the redactor.
    let clean = |raw: &str, max: usize| clip(&redact_for_telegram(raw, bot_token), max);
    let name: String = format!(
        "{} {}",
        from.first_name,
        from.last_name.as_deref().unwrap_or_default()
    )
    .chars()
    .map(|c| if c.is_control() { ' ' } else { c })
    .collect();
    let text = msg.text.as_deref().or(msg.caption.as_deref());
    StrangerMessage {
        chat_id: msg.chat.id,
        user_id: from.id,
        name: clean(name.trim(), MAX_NAME_CHARS),
        username: clean(from.username.as_deref().unwrap_or_default(), MAX_NAME_CHARS),
        date: msg.date.unwrap_or(now),
        message_id: msg.message_id,
        text: clean(text.unwrap_or_default(), MAX_TEXT_CHARS),
        attachment: attachment_kind(msg).to_string(),
    }
}

/// The sender of `msg` when it is a private message that may be recorded.
fn stranger<'a>(hub: &TelegramHub, cfg: &TelegramConfig, msg: &'a Message) -> Option<&'a User> {
    if is_secret_message(msg) || TelegramAcl::is_static_chat(cfg, msg.chat.id) {
        return None;
    }
    private_sender(hub, msg).filter(|from| !is_known(hub, cfg, from.id))
}

pub(super) fn is_stranger(hub: &TelegramHub, cfg: &TelegramConfig, msg: &Message) -> bool {
    stranger(hub, cfg, msg).is_some()
}

/// Stores a refused message of a stranger; does nothing for anyone else. Never fails: a write
/// error is only logged, without message content.
pub(super) async fn record(hub: &TelegramHub, cfg: &TelegramConfig, msg: &Message) {
    let Some(data_dir) = cfg.data_dir.as_deref() else {
        return;
    };
    let Some(from) = stranger(hub, cfg, msg) else {
        return;
    };
    // Per sender first, so one sender cannot use up the overall allowance.
    let at = Instant::now();
    if !hub
        .stranger_inbox
        .per_sender
        .check_and_record_at(from.id, at)
        || !hub.stranger_inbox.total.check_and_record_at(0, at)
    {
        return;
    }
    let now = i64::try_from(now_unix()).unwrap_or(i64::MAX);
    let entry = entry(from, msg, cfg.bot_token.as_deref(), now);
    let path = inbox_path(data_dir);
    let lock = Arc::clone(&hub.stranger_inbox.write_lock);
    let written = tokio::task::spawn_blocking(move || {
        let _guard = lock_or_recover(&lock, "telegram stranger inbox");
        append(&path, entry, now)
    })
    .await;
    match written {
        Ok(Ok(())) => {}
        Ok(Err(err)) => eprintln!(
            "[telegram] could not store an unregistered message: {}",
            err.kind()
        ),
        Err(_) => eprintln!("[telegram] storing an unregistered message failed"),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const NOW: i64 = 1_700_000_000;

    fn message(chat_id: i64, message_id: i64, date: i64) -> StrangerMessage {
        StrangerMessage {
            chat_id,
            user_id: chat_id,
            name: "Veli".to_string(),
            username: String::new(),
            date,
            message_id,
            text: "hi".to_string(),
            attachment: String::new(),
        }
    }

    #[test]
    fn inbox_keeps_the_newest_per_chat_and_overall() {
        let dir = tempfile::tempdir().unwrap();
        let path = inbox_path(dir.path());
        append(&path, message(1, 1, NOW), NOW).unwrap();
        for i in 0..25 {
            append(&path, message(2, i, NOW + i), NOW + i).unwrap();
        }
        let stored = load(&path, NOW + 25);
        assert_eq!(stored.len(), 1 + MAX_PER_CHAT);
        assert_eq!(
            stored[0].chat_id, 1,
            "a chatty sender must not push others out"
        );
        assert_eq!(stored[1].message_id, 15);
        assert_eq!(stored.last().unwrap().message_id, 24);

        for chat in 100..350 {
            append(&path, message(chat, 1, NOW + chat), NOW + chat).unwrap();
        }
        let stored = load(&path, NOW + 350);
        assert_eq!(stored.len(), MAX_TOTAL);
        assert_eq!(stored[0].chat_id, 150);
        assert_eq!(stored.last().unwrap().chat_id, 349);
    }

    #[test]
    fn inbox_drops_old_entries_and_survives_a_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = inbox_path(dir.path());
        append(&path, message(1, 1, NOW), NOW).unwrap();
        let later = NOW + MAX_AGE_SECS + 1;
        assert!(load(&path, later).is_empty());
        append(&path, message(2, 1, later), later).unwrap();
        assert_eq!(load(&path, later).len(), 1);

        for corrupt in ["{not json", r#"{"version":2,"messages":[]}"#] {
            std::fs::write(&path, corrupt).unwrap();
            assert!(load(&path, later).is_empty());
            append(&path, message(3, 1, later), later).unwrap();
            assert_eq!(load(&path, later).len(), 1);
        }
    }

    #[test]
    fn inbox_file_is_private_and_has_the_shared_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = inbox_path(dir.path());
        append(&path, message(7, 5, NOW), NOW).unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            raw,
            json!({ "version": 1, "messages": [{
                "chat_id": 7, "user_id": 7, "name": "Veli", "username": "", "date": NOW,
                "message_id": 5, "text": "hi", "attachment": "",
            }] })
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn stored_strings_are_redacted_and_clipped() {
        let secret = "mht_deadbeefcafe0123456789abcdef";
        let msg: Message = serde_json::from_value(json!({
            "message_id": 5,
            "chat": { "id": 50, "type": "private" },
            "from": {
                "id": 50, "is_bot": false,
                "first_name": "n".repeat(300), "last_name": "x",
            },
            "caption": format!("{secret} {}", "ğ".repeat(600)),
            "document": { "file_id": "FILEID" },
        }))
        .unwrap();
        let stored = entry(msg.from.as_ref().unwrap(), &msg, None, NOW);
        assert!(!stored.text.contains(secret), "{}", stored.text);
        assert_eq!(stored.text.chars().count(), MAX_TEXT_CHARS);
        assert_eq!(stored.name.chars().count(), MAX_NAME_CHARS);
        assert_eq!(stored.attachment, "document");
        assert_eq!(stored.date, NOW);
        assert!(!serde_json::to_string(&stored).unwrap().contains("FILEID"));
    }
}
