//! Sans-IO bounded FIFO inbox shared across agent sessions, subagents, MainAgent,
//! Telegram pools, and the Neovim bridge.
//!
//! Supports two delivery kinds:
//! - [`InboxKind::Queued`]: processed automatically on turn end (or earlier if the agent calls
//!   `inbox(action="read")`).
//! - [`InboxKind::Steer`]: immediate mid-turn guidance; injected into the next tool call result
//!   as a `<queued_messages>` block and also visible via `inbox(action="peek"|"read")`.

use std::collections::VecDeque;
use std::fmt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::fleet::redact::redact_secrets;
use crate::sync::lock_or_recover;

/// Default maximum number of pending messages per inbox.
pub const DEFAULT_MAX_ITEMS: usize = 32;
/// Default maximum combined UTF-8 payload bytes across all queued messages.
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 64 * 1024;
/// Default maximum UTF-8 bytes for a single queued message.
pub const DEFAULT_MAX_ITEM_BYTES: usize = 16 * 1024;

/// Delivery mode for an inbox message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxKind {
    Queued,
    Steer,
}

impl InboxKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Steer => "steer",
        }
    }

    /// Parses `"queue"` / `"queued"` or `"steer"` (case-insensitive).
    pub fn parse_mode(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "queue" | "queued" => Ok(Self::Queued),
            "steer" | "immediate" => Ok(Self::Steer),
            other => Err(format!(
                "invalid inbox mode `{other}` (expected 'queue' or 'steer')"
            )),
        }
    }
}

impl fmt::Display for InboxKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single message stored in an [`AgentInbox`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxMessage {
    pub id: u64,
    pub from: String,
    pub kind: InboxKind,
    pub text: String,
    /// Unix timestamp in seconds when the message was enqueued.
    pub ts: u64,
    /// When true (e.g. subagent/worker output), the body is wrapped in `<data from="...">`
    /// so it is treated as untrusted data rather than instructions.
    #[serde(default)]
    pub untrusted_data: bool,
}

/// Capacity limits enforced by [`AgentInbox`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxLimits {
    pub max_items: usize,
    pub max_total_bytes: usize,
    pub max_item_bytes: usize,
}

impl Default for InboxLimits {
    fn default() -> Self {
        Self {
            max_items: DEFAULT_MAX_ITEMS,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            max_item_bytes: DEFAULT_MAX_ITEM_BYTES,
        }
    }
}

/// Rejection reasons when pushing into an [`AgentInbox`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboxError {
    Empty,
    ItemTooLarge {
        bytes: usize,
        max: usize,
    },
    QueueFull {
        max_items: usize,
    },
    TotalBytesExceeded {
        bytes: usize,
        max_total_bytes: usize,
    },
    UnauthorizedSource(String),
}

impl fmt::Display for InboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "inbox message text cannot be empty"),
            Self::ItemTooLarge { bytes, max } => {
                write!(
                    f,
                    "inbox message too large ({bytes} bytes > max {max} bytes)"
                )
            }
            Self::QueueFull { max_items } => {
                write!(f, "inbox queue is full (max {max_items} items)")
            }
            Self::TotalBytesExceeded {
                bytes,
                max_total_bytes,
            } => write!(
                f,
                "inbox total bytes limit exceeded ({bytes} bytes > max {max_total_bytes} bytes)"
            ),
            Self::UnauthorizedSource(src) => {
                write!(f, "unauthorized inbox sender `{src}`")
            }
        }
    }
}

impl std::error::Error for InboxError {}

/// Serializable snapshot of an [`AgentInbox`] for persistence across restarts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxSnapshot {
    pub next_id: u64,
    pub items: Vec<InboxMessage>,
}

#[derive(Debug)]
struct Inner {
    next_id: u64,
    items: VecDeque<InboxMessage>,
    total_bytes: usize,
}

/// Thread-safe, bounded FIFO message inbox for a running or idle agent session.
#[derive(Debug)]
pub struct AgentInbox {
    limits: InboxLimits,
    inner: Mutex<Inner>,
}

impl Default for AgentInbox {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl AgentInbox {
    pub fn with_defaults() -> Self {
        Self::new(InboxLimits::default())
    }

    pub fn new(limits: InboxLimits) -> Self {
        Self {
            limits,
            inner: Mutex::new(Inner {
                next_id: 1,
                items: VecDeque::new(),
                total_bytes: 0,
            }),
        }
    }

    pub fn limits(&self) -> InboxLimits {
        self.limits
    }

    /// Enqueues a trusted message (e.g. from human user, Telegram admin, Neovim, parent agent).
    pub fn push(
        &self,
        from: impl Into<String>,
        kind: InboxKind,
        text: impl Into<String>,
    ) -> Result<InboxMessage, InboxError> {
        self.push_internal(from.into(), kind, text.into(), false, None, now_unix_secs())
    }

    /// Enqueues an untrusted data message (e.g. from a subagent/worker output) that will be
    /// rendered inside `<data from="...">...</data>`.
    pub fn push_untrusted(
        &self,
        from: impl Into<String>,
        kind: InboxKind,
        text: impl Into<String>,
    ) -> Result<InboxMessage, InboxError> {
        self.push_internal(from.into(), kind, text.into(), true, None, now_unix_secs())
    }

    /// Enqueues a message while validating `from` against an explicit allowlist of source prefixes
    /// (e.g. `&["user", "telegram:", "parent", "schedule:"]`).
    pub fn push_authorized(
        &self,
        from: impl Into<String>,
        kind: InboxKind,
        text: impl Into<String>,
        untrusted_data: bool,
        allowed_prefixes: &[&str],
    ) -> Result<InboxMessage, InboxError> {
        self.push_internal(
            from.into(),
            kind,
            text.into(),
            untrusted_data,
            Some(allowed_prefixes),
            now_unix_secs(),
        )
    }

    fn push_internal(
        &self,
        from: String,
        kind: InboxKind,
        text: String,
        untrusted_data: bool,
        allowed_prefixes: Option<&[&str]>,
        ts: u64,
    ) -> Result<InboxMessage, InboxError> {
        let sender = sanitize_sender(&from);
        if let Some(prefixes) = allowed_prefixes {
            let ok = prefixes
                .iter()
                .any(|p| !p.is_empty() && (sender == *p || sender.starts_with(p)));
            if !ok {
                return Err(InboxError::UnauthorizedSource(sender));
            }
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(InboxError::Empty);
        }
        let bytes = trimmed.len();
        if bytes > self.limits.max_item_bytes {
            return Err(InboxError::ItemTooLarge {
                bytes,
                max: self.limits.max_item_bytes,
            });
        }

        let mut g = lock_or_recover(&self.inner, "agent-inbox");
        if g.items.len() >= self.limits.max_items {
            return Err(InboxError::QueueFull {
                max_items: self.limits.max_items,
            });
        }
        let new_total = g.total_bytes.saturating_add(bytes);
        if new_total > self.limits.max_total_bytes {
            return Err(InboxError::TotalBytesExceeded {
                bytes: new_total,
                max_total_bytes: self.limits.max_total_bytes,
            });
        }

        let id = g.next_id;
        g.next_id = g.next_id.saturating_add(1).max(1);
        let msg = InboxMessage {
            id,
            from: sender,
            kind,
            text: trimmed.to_string(),
            ts,
            untrusted_data,
        };
        g.total_bytes = new_total;
        g.items.push_back(msg.clone());
        Ok(msg)
    }

    /// Returns a non-destructive FIFO snapshot of all pending messages.
    pub fn peek(&self) -> Vec<InboxMessage> {
        let g = lock_or_recover(&self.inner, "agent-inbox");
        g.items.iter().cloned().collect()
    }

    /// Drains and returns all pending messages (both `Steer` and `Queued`) in FIFO order.
    pub fn read_all(&self) -> Vec<InboxMessage> {
        let mut g = lock_or_recover(&self.inner, "agent-inbox");
        g.total_bytes = 0;
        g.items.drain(..).collect()
    }

    /// Drains and returns only [`InboxKind::Steer`] messages in FIFO order, leaving
    /// [`InboxKind::Queued`] messages untouched.
    pub fn drain_steers(&self) -> Vec<InboxMessage> {
        let mut g = lock_or_recover(&self.inner, "agent-inbox");
        let mut steers = Vec::new();
        let mut kept = VecDeque::with_capacity(g.items.len());
        let mut kept_bytes = 0usize;
        while let Some(msg) = g.items.pop_front() {
            if msg.kind == InboxKind::Steer {
                steers.push(msg);
            } else {
                kept_bytes = kept_bytes.saturating_add(msg.text.len());
                kept.push_back(msg);
            }
        }
        g.items = kept;
        g.total_bytes = kept_bytes;
        steers
    }

    /// Pops the oldest pending message (FIFO), if any.
    pub fn pop_front(&self) -> Option<InboxMessage> {
        let mut g = lock_or_recover(&self.inner, "agent-inbox");
        let msg = g.items.pop_front()?;
        g.total_bytes = g.total_bytes.saturating_sub(msg.text.len());
        Some(msg)
    }

    /// Removes and returns a specific pending message by `id`.
    pub fn drop_by_id(&self, id: u64) -> Option<InboxMessage> {
        let mut g = lock_or_recover(&self.inner, "agent-inbox");
        let pos = g.items.iter().position(|m| m.id == id)?;
        let msg = g.items.remove(pos)?;
        g.total_bytes = g.total_bytes.saturating_sub(msg.text.len());
        Some(msg)
    }

    /// Moves an existing message with `id` to the front of the queue (returns `true` if found).
    pub fn promote_to_front(&self, id: u64) -> bool {
        let mut g = lock_or_recover(&self.inner, "agent-inbox");
        let Some(pos) = g.items.iter().position(|m| m.id == id) else {
            return false;
        };
        if let Some(msg) = g.items.remove(pos) {
            g.items.push_front(msg);
            return true;
        }
        false
    }

    /// Atomically promotes every [`InboxKind::Queued`] message accepted by `predicate` to
    /// [`InboxKind::Steer`] in place, preserving ids, FIFO order, sender, timestamp, and
    /// `untrusted_data` marks, and returns the promoted messages.
    pub fn promote_queued_where(
        &self,
        mut predicate: impl FnMut(&InboxMessage) -> bool,
    ) -> Vec<InboxMessage> {
        let mut g = lock_or_recover(&self.inner, "agent-inbox");
        let mut promoted = Vec::new();
        for msg in &mut g.items {
            if msg.kind == InboxKind::Queued && predicate(msg) {
                msg.kind = InboxKind::Steer;
                promoted.push(msg.clone());
            }
        }
        promoted
    }

    /// Removes all pending messages and returns how many were cleared.
    pub fn clear(&self) -> usize {
        let mut g = lock_or_recover(&self.inner, "agent-inbox");
        let n = g.items.len();
        g.items.clear();
        g.total_bytes = 0;
        n
    }

    pub fn len(&self) -> usize {
        lock_or_recover(&self.inner, "agent-inbox").items.len()
    }

    pub fn is_empty(&self) -> bool {
        lock_or_recover(&self.inner, "agent-inbox").items.is_empty()
    }

    pub fn steer_len(&self) -> usize {
        lock_or_recover(&self.inner, "agent-inbox")
            .items
            .iter()
            .filter(|m| m.kind == InboxKind::Steer)
            .count()
    }

    pub fn queued_len(&self) -> usize {
        lock_or_recover(&self.inner, "agent-inbox")
            .items
            .iter()
            .filter(|m| m.kind == InboxKind::Queued)
            .count()
    }

    pub fn total_bytes(&self) -> usize {
        lock_or_recover(&self.inner, "agent-inbox").total_bytes
    }

    /// Returns a serializable snapshot of the inbox state.
    pub fn snapshot(&self) -> InboxSnapshot {
        let g = lock_or_recover(&self.inner, "agent-inbox");
        InboxSnapshot {
            next_id: g.next_id,
            items: g.items.iter().cloned().collect(),
        }
    }

    /// Reconstructs an inbox from a snapshot, enforcing `limits` (dropping excess tail items if
    /// limits were tightened).
    pub fn from_snapshot(limits: InboxLimits, snap: InboxSnapshot) -> Self {
        let mut items = VecDeque::new();
        let mut total_bytes = 0usize;
        let mut max_seen_id = 0u64;
        for mut msg in snap.items {
            max_seen_id = max_seen_id.max(msg.id);
            let trimmed = msg.text.trim();
            if trimmed.is_empty() || trimmed.len() > limits.max_item_bytes {
                continue;
            }
            if items.len() >= limits.max_items {
                break;
            }
            let new_total = total_bytes.saturating_add(trimmed.len());
            if new_total > limits.max_total_bytes {
                break;
            }
            msg.from = sanitize_sender(&msg.from);
            msg.text = trimmed.to_string();
            total_bytes = new_total;
            items.push_back(msg);
        }
        let next_id = snap.next_id.max(max_seen_id.saturating_add(1)).max(1);
        Self {
            limits,
            inner: Mutex::new(Inner {
                next_id,
                items,
                total_bytes,
            }),
        }
    }

    /// Atomically persists the inbox snapshot to `path` (temp file + rename, 0600 on Unix).
    pub fn save_to_file(&self, path: &Path) -> anyhow::Result<()> {
        let snap = self.snapshot();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create inbox parent dir {}", parent.display()))?;
        }
        let json = serde_json::to_vec_pretty(&snap).context("serialize inbox snapshot")?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &json)
            .with_context(|| format!("write temp inbox file {}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, path)
            .with_context(|| format!("rename temp inbox file to {}", path.display()))?;
        Ok(())
    }

    /// Loads an inbox from `path`, returning an empty inbox if the file does not exist.
    pub fn load_from_file(path: &Path, limits: InboxLimits) -> anyhow::Result<Self> {
        if !path.exists() {
            return Ok(Self::new(limits));
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read inbox file {}", path.display()))?;
        if raw.trim().is_empty() {
            return Ok(Self::new(limits));
        }
        let snap: InboxSnapshot = serde_json::from_str(&raw)
            .with_context(|| format!("parse inbox file {}", path.display()))?;
        Ok(Self::from_snapshot(limits, snap))
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn sanitize_sender(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '<' && *c != '>')
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "unknown".to_string()
    } else {
        cleaned
    }
}

/// Renders a single message body, wrapping untrusted data sources in `<data from="...">`.
pub fn render_message_body(msg: &InboxMessage) -> String {
    if msg.untrusted_data {
        let safe_text = crate::error::escape_data_close(&msg.text);
        format!("<data from=\"{}\">\n{}\n</data>", msg.from, safe_text)
    } else {
        msg.text.clone()
    }
}

/// Formats one or more drained inbox messages into a single follow-up prompt.
///
/// Multiple messages are coalesced with `[queued 1/3 from=...]` / `[steer 2/3 from=...]` headers.
pub fn format_merged_prompt(items: &[InboxMessage]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let total = items.len();
    let mut parts = Vec::with_capacity(total);
    for (idx, msg) in items.iter().enumerate() {
        let header = if total == 1 {
            format!("[{} from={}]", msg.kind.as_str(), msg.from)
        } else {
            format!(
                "[{} {}/{} from={}]",
                msg.kind.as_str(),
                idx + 1,
                total,
                msg.from
            )
        };
        parts.push(format!("{header}\n{}", render_message_body(msg)));
    }
    parts.join("\n\n")
}

/// Formats pending steer messages as a `<queued_messages>` block appended to a tool call output.
pub fn format_steer_injection(steers: &[InboxMessage]) -> String {
    if steers.is_empty() {
        return String::new();
    }
    let body = format_merged_prompt(steers);
    format!(
        "<queued_messages>\nImmediate steer message(s) received while working — incorporate these right away:\n\n{body}\n</queued_messages>"
    )
}

/// Formats pending messages for the `inbox(action="peek"|"read")` MCP tool output.
pub fn format_inbox_tool_output(items: &[InboxMessage], consumed: bool) -> String {
    if items.is_empty() {
        return "Inbox is empty (0 pending messages).".to_string();
    }
    let verb = if consumed {
        "Read and drained"
    } else {
        "Pending (peek)"
    };
    let body = format_merged_prompt(items);
    format!("{verb} {} message(s) in inbox:\n\n{body}", items.len())
}

/// Returns a secret-redacted single-line preview safe for logs, Telegram `/queue`, and UI.
pub fn format_redacted_preview(msg: &InboxMessage, max_chars: usize) -> String {
    let scrubbed = redact_secrets(&msg.text)
        .replace(['\r', '\n'], " ")
        .trim()
        .to_string();
    let mut out = String::new();
    for (i, ch) in scrubbed.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_order_and_drain_steers_leaves_queued_intact() {
        let inbox = AgentInbox::with_defaults();
        let m1 = inbox
            .push("user", InboxKind::Queued, "first queued")
            .unwrap();
        let m2 = inbox
            .push("user", InboxKind::Steer, "urgent steer")
            .unwrap();
        let m3 = inbox
            .push("telegram:efe", InboxKind::Queued, "second queued")
            .unwrap();
        let m4 = inbox
            .push("parent", InboxKind::Steer, "second steer")
            .unwrap();

        assert_eq!(inbox.len(), 4);
        assert_eq!(inbox.steer_len(), 2);
        assert_eq!(inbox.queued_len(), 2);

        let peeked = inbox.peek();
        assert_eq!(
            peeked.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![m1.id, m2.id, m3.id, m4.id]
        );

        let steers = inbox.drain_steers();
        assert_eq!(
            steers.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![m2.id, m4.id]
        );
        assert_eq!(inbox.len(), 2);
        assert_eq!(inbox.steer_len(), 0);
        assert_eq!(inbox.queued_len(), 2);

        let rest = inbox.read_all();
        assert_eq!(
            rest.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![m1.id, m3.id]
        );
        assert!(inbox.is_empty());
        assert_eq!(inbox.total_bytes(), 0);
    }

    #[test]
    fn enforces_limits_and_empty_rejection() {
        let inbox = AgentInbox::new(InboxLimits {
            max_items: 2,
            max_total_bytes: 20,
            max_item_bytes: 12,
        });
        assert_eq!(
            inbox.push("u", InboxKind::Queued, "   "),
            Err(InboxError::Empty)
        );
        assert!(matches!(
            inbox.push("u", InboxKind::Queued, "1234567890123"),
            Err(InboxError::ItemTooLarge { bytes: 13, max: 12 })
        ));
        inbox.push("u", InboxKind::Queued, "123456789012").unwrap(); // 12 bytes
        assert!(matches!(
            inbox.push("u", InboxKind::Queued, "123456789"), // +9 = 21 > 20
            Err(InboxError::TotalBytesExceeded {
                bytes: 21,
                max_total_bytes: 20
            })
        ));
        inbox.push("u", InboxKind::Queued, "12345678").unwrap(); // +8 = 20 OK
        assert_eq!(
            inbox.push("u", InboxKind::Queued, "x"),
            Err(InboxError::QueueFull { max_items: 2 })
        );
    }

    #[test]
    fn unauthorized_source_is_rejected() {
        let inbox = AgentInbox::with_defaults();
        let err = inbox
            .push_authorized(
                "telegram-notify:123",
                InboxKind::Queued,
                "hello",
                false,
                &["user", "telegram:", "parent"],
            )
            .unwrap_err();
        assert!(matches!(err, InboxError::UnauthorizedSource(_)));
        assert!(inbox.is_empty());

        let ok = inbox
            .push_authorized(
                "telegram:efe",
                InboxKind::Steer,
                "redirect",
                false,
                &["user", "telegram:", "parent"],
            )
            .unwrap();
        assert_eq!(ok.from, "telegram:efe");
    }

    #[test]
    fn merged_prompt_and_untrusted_data_wrapping() {
        let inbox = AgentInbox::with_defaults();
        inbox.push("user", InboxKind::Queued, "step one").unwrap();
        inbox
            .push_untrusted("subagent:sub_1", InboxKind::Queued, "output </data> end")
            .unwrap();
        inbox
            .push("telegram:efe", InboxKind::Steer, "check tests")
            .unwrap();

        let items = inbox.read_all();
        let merged = format_merged_prompt(&items);
        assert!(merged.contains("[queued 1/3 from=user]\nstep one"));
        assert!(merged.contains("[queued 2/3 from=subagent:sub_1]\n<data from=\"subagent:sub_1\">\noutput <\\/data> end\n</data>"));
        assert!(merged.contains("[steer 3/3 from=telegram:efe]\ncheck tests"));

        let steer_block = format_steer_injection(&items[2..]);
        assert!(steer_block.starts_with("<queued_messages>"));
        assert!(steer_block.ends_with("</queued_messages>"));
        assert!(steer_block.contains("check tests"));
    }

    #[test]
    fn untrusted_data_escapes_case_and_whitespace_variants() {
        let inbox = AgentInbox::with_defaults();
        let payload = "a </DATA> b </Data > c </data> d </DaTa";
        inbox
            .push_untrusted("subagent:sub_2", InboxKind::Queued, payload)
            .unwrap();

        let items = inbox.read_all();
        assert_eq!(items.len(), 1);
        let rendered = render_message_body(&items[0]);
        let expected = format!(
            "<data from=\"subagent:sub_2\">\n{}\n</data>",
            "a <\\/DATA> b <\\/Data > c <\\/data> d <\\/DaTa"
        );
        assert_eq!(rendered, expected);

        let inner = rendered
            .strip_prefix("<data from=\"subagent:sub_2\">\n")
            .and_then(|s| s.strip_suffix("\n</data>"))
            .expect("rendered body must be wrapped in outer <data>...</data>");
        assert!(!inner.to_ascii_lowercase().contains("</data"));
        assert_eq!(rendered.to_ascii_lowercase().matches("</data").count(), 1);
    }

    #[test]
    fn persistence_round_trip_and_drop_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inbox.json");

        let inbox = AgentInbox::with_defaults();
        let m1 = inbox.push("user", InboxKind::Queued, "one").unwrap();
        let m2 = inbox.push("user", InboxKind::Steer, "two").unwrap();
        let m3 = inbox.push("user", InboxKind::Queued, "three").unwrap();
        assert!(inbox.drop_by_id(m2.id).is_some());
        assert!(inbox.promote_to_front(m3.id));
        inbox.save_to_file(&path).unwrap();

        let reloaded = AgentInbox::load_from_file(&path, InboxLimits::default()).unwrap();
        let peek = reloaded.peek();
        assert_eq!(peek.len(), 2);
        assert_eq!(peek[0].id, m3.id);
        assert_eq!(peek[1].id, m1.id);
        let m4 = reloaded.push("user", InboxKind::Queued, "four").unwrap();
        assert!(m4.id > m3.id);
        assert_eq!(reloaded.clear(), 3);
        assert!(reloaded.is_empty());
    }

    #[test]
    fn redacted_preview_scrubs_secrets() {
        let inbox = AgentInbox::with_defaults();
        let msg = inbox
            .push(
                "user",
                InboxKind::Queued,
                "use token sk-secret1234567890abcdef please",
            )
            .unwrap();
        let preview = format_redacted_preview(&msg, 80);
        assert!(!preview.contains("sk-secret1234567890abcdef"));
    }

    #[test]
    fn promote_queued_where_preserves_order_metadata_and_skips_existing_steers() {
        let inbox = AgentInbox::with_defaults();
        let q1 = inbox
            .push("telegram:alice", InboxKind::Queued, "first")
            .unwrap();
        let s1 = inbox
            .push("user", InboxKind::Steer, "existing steer")
            .unwrap();
        let q2 = inbox
            .push_untrusted("subagent:w1", InboxKind::Queued, "skip me")
            .unwrap();
        let q3 = inbox
            .push_untrusted("telegram:bob", InboxKind::Queued, "second")
            .unwrap();

        let bytes_before = inbox.total_bytes();
        let mut skipped = 0usize;
        let promoted = inbox.promote_queued_where(|m| {
            if m.id == q2.id {
                skipped += 1;
                return false;
            }
            true
        });

        assert_eq!(skipped, 1);
        assert_eq!(promoted.len(), 2);
        assert_eq!(promoted[0].id, q1.id);
        assert_eq!(promoted[0].from, "telegram:alice");
        assert_eq!(promoted[0].kind, InboxKind::Steer);
        assert_eq!(promoted[0].ts, q1.ts);
        assert!(!promoted[0].untrusted_data);
        assert_eq!(promoted[1].id, q3.id);
        assert_eq!(promoted[1].from, "telegram:bob");
        assert_eq!(promoted[1].kind, InboxKind::Steer);
        assert_eq!(promoted[1].ts, q3.ts);
        assert!(promoted[1].untrusted_data);

        let peek = inbox.peek();
        assert_eq!(
            peek.iter().map(|m| (m.id, m.kind)).collect::<Vec<_>>(),
            vec![
                (q1.id, InboxKind::Steer),
                (s1.id, InboxKind::Steer),
                (q2.id, InboxKind::Queued),
                (q3.id, InboxKind::Steer),
            ]
        );
        assert_eq!(inbox.steer_len(), 3);
        assert_eq!(inbox.queued_len(), 1);
        assert_eq!(inbox.total_bytes(), bytes_before);

        let steers = inbox.drain_steers();
        assert_eq!(
            steers.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![q1.id, s1.id, q3.id]
        );
        let rest = inbox.read_all();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].id, q2.id);
        assert_eq!(rest[0].kind, InboxKind::Queued);
        assert!(rest[0].untrusted_data);
    }
}
