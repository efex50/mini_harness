//! Inbound batch coalescer: the parts of one Telegram album (and documents or text sent right
//! after them by the same user) become a single agent turn.
//!
//! Runs after authorization and rate limiting. Nothing here awaits inside the dispatcher loop:
//! the flush runs on a spawned timer. The group gate at the bottom only holds updates that were
//! NOT yet authorized, so every released part still goes through `resolve_principal_with_acl`.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use harness_core::fleet::redact::redact_secrets;
use harness_core::inbox::DEFAULT_MAX_ITEM_BYTES;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::telegram::TelegramHub;
use crate::telegram::auth::TgPrincipal;
use crate::telegram::dispatch::{assemble_prompt, collect_media, run_turn};
use crate::telegram::media::{self, StoredFile};
use crate::telegram::types::{Message, Update};

/// Quiet time after the latest part before the batch is dispatched.
const DEBOUNCE: Duration = Duration::from_millis(1500);
/// Longest wait counted from the first part.
const MAX_WAIT: Duration = Duration::from_secs(6);
/// A batch this large is dispatched at once.
const MAX_PARTS: usize = 20;
/// Bound on unaddressed group album parts waiting for an addressed sibling.
const MAX_HELD: usize = 64;
/// How long an addressed album keeps admitting late siblings.
const ADMITTED_TTL: Duration = Duration::from_secs(60);
/// Prompt size that still fits one inbox item, leaving some headroom.
const TEXT_BUDGET: usize = DEFAULT_MAX_ITEM_BYTES - 1024;
const PREVIEW_BYTES: usize = 2048;

/// `(chat_id, thread_id, user_id)`.
pub(crate) type BatchKey = (i64, Option<i64>, i64);
/// `(chat_id, user_id, media_group_id)`.
pub(crate) type AlbumKey = (i64, i64, String);

/// A downloaded attachment to be copied into a project workspace.
pub(crate) struct Attachment {
    pub(crate) original: media::Original,
    /// Server-side copy; must never reach a project agent.
    pub(crate) server_path: Option<PathBuf>,
}

/// One authorized message waiting to be dispatched.
pub(crate) struct Part {
    pub(crate) principal: TgPrincipal,
    pub(crate) msg: Message,
    pub(crate) prompt: String,
}

struct Batch {
    generation: u64,
    first: Instant,
    last: Instant,
    parts: Vec<Part>,
}

enum Push {
    /// A new batch was opened; the caller starts its timer.
    Started(u64),
    Joined,
    /// The part cap was reached; the caller dispatches now.
    Full(Vec<Part>),
    /// No batch is pending and this part may not open one.
    NotPending(Box<Part>),
}

enum Due {
    /// Already dispatched by someone else.
    Gone,
    Wait(Instant),
    Ready(Vec<Part>),
}

struct Inner {
    debounce: Duration,
    max_wait: Duration,
    next_generation: u64,
    batches: HashMap<BatchKey, Batch>,
    held: VecDeque<(AlbumKey, Instant, Update)>,
    admitted: VecDeque<(AlbumKey, Instant)>,
}

/// Pending batches and the group album gate.
pub(crate) struct Albums {
    inner: Mutex<Inner>,
}

impl Default for Albums {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                debounce: DEBOUNCE,
                max_wait: MAX_WAIT,
                next_generation: 0,
                batches: HashMap::new(),
                held: VecDeque::new(),
                admitted: VecDeque::new(),
            }),
        }
    }
}

impl Albums {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn set_timing_for_test(&self, debounce: Duration, max_wait: Duration) {
        let mut inner = self.lock();
        inner.debounce = debounce;
        inner.max_wait = max_wait;
    }

    fn push(&self, key: BatchKey, part: Part, may_start: bool, now: Instant) -> Push {
        let mut inner = self.lock();
        if let Some(batch) = inner.batches.get_mut(&key) {
            batch.parts.push(part);
            batch.last = now;
            if batch.parts.len() < MAX_PARTS {
                return Push::Joined;
            }
            return match inner.batches.remove(&key) {
                Some(full) => Push::Full(full.parts),
                None => Push::Joined,
            };
        }
        if !may_start {
            return Push::NotPending(Box::new(part));
        }
        inner.next_generation += 1;
        let generation = inner.next_generation;
        inner.batches.insert(
            key,
            Batch {
                generation,
                first: now,
                last: now,
                parts: vec![part],
            },
        );
        Push::Started(generation)
    }

    /// Takes the batch `generation` when its deadline has passed. Taking and pushing share one
    /// lock, so a late part either joins this batch or opens the next one.
    fn take_due(&self, key: BatchKey, generation: u64, now: Instant) -> Due {
        let mut inner = self.lock();
        let Some(batch) = inner.batches.get(&key) else {
            return Due::Gone;
        };
        if batch.generation != generation {
            return Due::Gone;
        }
        let deadline = (batch.last + inner.debounce).min(batch.first + inner.max_wait);
        if now < deadline {
            return Due::Wait(deadline);
        }
        match inner.batches.remove(&key) {
            Some(batch) => Due::Ready(batch.parts),
            None => Due::Gone,
        }
    }

    /// Discards the pending batch of `key` (`/cancel`); its timer then finds nothing.
    pub(crate) fn drop_batch(&self, key: BatchKey) -> bool {
        self.lock().batches.remove(&key).is_some()
    }

    /// Holds an unaddressed group album part, or hands it back when a sibling was addressed.
    pub(crate) fn admit_or_hold(
        &self,
        key: AlbumKey,
        update: Update,
        now: Instant,
    ) -> Option<Update> {
        let mut inner = self.lock();
        inner.expire(now);
        if inner.admitted.iter().any(|(k, _)| *k == key) {
            return Some(update);
        }
        if inner.held.len() >= MAX_HELD {
            inner.held.pop_front();
        }
        inner.held.push_back((key, now, update));
        None
    }

    /// Marks an album as addressed and returns the siblings held for it, in arrival order.
    pub(crate) fn mark_addressed(&self, key: AlbumKey, now: Instant) -> Vec<Update> {
        let mut inner = self.lock();
        inner.expire(now);
        let mut released = Vec::new();
        let held = std::mem::take(&mut inner.held);
        for (k, at, update) in held {
            if k == key {
                released.push(update);
            } else {
                inner.held.push_back((k, at, update));
            }
        }
        if !inner.admitted.iter().any(|(k, _)| *k == key) {
            if inner.admitted.len() >= MAX_HELD {
                inner.admitted.pop_front();
            }
            inner.admitted.push_back((key, now));
        }
        released
    }
}

impl Inner {
    /// Silently drops stale held parts and admissions.
    fn expire(&mut self, now: Instant) {
        let max_wait = self.max_wait;
        self.held
            .retain(|(_, at, _)| now.saturating_duration_since(*at) < max_wait);
        self.admitted
            .retain(|(_, at)| now.saturating_duration_since(*at) < ADMITTED_TTL);
    }
}

/// The album a message belongs to, when it carries its own media.
pub(crate) fn album_key(msg: &Message) -> Option<AlbumKey> {
    let group = msg.media_group_id.as_ref()?;
    let user = msg.from.as_ref()?;
    media::has_own_media(msg).then(|| (msg.chat.id, user.id, group.clone()))
}

/// Queues an authorized prompt. Own-media messages open or join a batch, plain text only joins
/// a pending one, and everything else is dispatched at once.
pub(crate) fn submit(hub: &Arc<TelegramHub>, principal: TgPrincipal, msg: Message, prompt: String) {
    let own_media = media::has_own_media(&msg);
    let text_command = msg
        .text
        .as_deref()
        .is_some_and(|t| t.trim_start().starts_with('/'));
    let part = Part {
        principal,
        msg,
        prompt,
    };
    if !own_media && text_command {
        dispatch(hub, vec![part]);
        return;
    }
    let key = (
        part.principal.chat_id,
        part.principal.thread_id,
        part.principal.user_id,
    );
    match hub.albums.push(key, part, own_media, Instant::now()) {
        Push::Started(generation) => spawn_timer(Arc::clone(hub), key, generation),
        Push::Joined => {}
        Push::Full(parts) => dispatch(hub, parts),
        Push::NotPending(part) => dispatch(hub, vec![*part]),
    }
}

fn spawn_timer(hub: Arc<TelegramHub>, key: BatchKey, generation: u64) {
    let mut shutdown = hub.subscribe_shutdown();
    tokio::spawn(async move {
        loop {
            match hub.albums.take_due(key, generation, Instant::now()) {
                Due::Gone => return,
                Due::Ready(parts) => {
                    dispatch(&hub, parts);
                    return;
                }
                Due::Wait(at) => {
                    tokio::select! {
                        _ = tokio::time::sleep_until(at) => {}
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() {
                                return;
                            }
                        }
                    }
                }
            }
        }
    });
}

/// Starts one turn for `parts` in its own task.
fn dispatch(hub: &Arc<TelegramHub>, mut parts: Vec<Part>) {
    parts.sort_by_key(|p| p.msg.message_id);
    let Some(principal) = parts
        .iter()
        .map(|p| &p.principal)
        .min_by_key(|p| p.level)
        .cloned()
    else {
        return;
    };
    let prompt = parts
        .iter()
        .map(|p| p.prompt.as_str())
        .filter(|p| !p.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let msgs: Vec<Message> = parts.into_iter().map(|p| p.msg).collect();
    tokio::spawn(run_turn(Arc::clone(hub), principal, msgs, prompt));
}

/// Dispatches every pending batch without waiting; returns how many there were.
#[cfg(test)]
pub(crate) fn flush_all_for_test(hub: &Arc<TelegramHub>) -> usize {
    let batches: Vec<Batch> = hub.albums.lock().batches.drain().map(|(_, b)| b).collect();
    let count = batches.len();
    for batch in batches {
        dispatch(hub, batch.parts);
    }
    count
}

/// The message a turn replies to: the captioned one, else one with text, else the first.
pub(crate) fn reply_id(msgs: &[Message]) -> i64 {
    let filled = |t: &Option<String>| t.as_deref().is_some_and(|t| !t.trim().is_empty());
    msgs.iter()
        .find(|m| media::has_own_media(m) && filled(&m.caption))
        .or_else(|| msgs.iter().find(|m| filled(&m.text)))
        .or_else(|| msgs.first())
        .map_or(0, |m| m.message_id)
}

/// Media text of one message and the file it refers to.
struct Section {
    text: String,
    file: Option<StoredFile>,
}

/// Downloads every attachment of `msgs` and returns the full prompt text and content blocks.
///
/// A single message that cannot be read aborts the turn (`None`). In a batch the failed file
/// is reported, noted in the prompt and skipped. `compact` keeps the text within one inbox item
/// by referring to files by path instead of inlining them. `attachments`, when given, receives
/// the downloaded originals.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn collect_all(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    msgs: &[Message],
    prompt: &str,
    capabilities: &Value,
    agent: Option<(&str, Option<&str>)>,
    compact: bool,
    mut attachments: Option<&mut Vec<Attachment>>,
) -> Option<(String, Vec<Value>)> {
    let mut quoted = String::new();
    let mut sections = Vec::new();
    let mut blocks = Vec::new();
    let mut manifest = Vec::new();
    let mut failed = 0usize;
    for msg in msgs {
        let quote = assemble_prompt("", msg, "");
        if !quoted.contains(&quote) {
            quoted.push_str(&quote);
        }
        let Some(name) = media::attachment_name(msg) else {
            continue;
        };
        let number = manifest.len() + 1;
        let mut original = None;
        match collect_media(hub, principal, msg, capabilities, agent, &mut original).await {
            Some(input) => {
                if let (Some(out), Some(original)) = (attachments.as_deref_mut(), original) {
                    out.push(Attachment {
                        original,
                        server_path: input.file.as_ref().map(|f| f.path.clone()),
                    });
                }
                let line = match &input.file {
                    Some(file) => format!("{number}. {name}: {}", file.path.display()),
                    None => format!("{number}. {name}"),
                };
                manifest.push(line);
                blocks.extend(input.blocks);
                sections.push(Section {
                    text: input.text,
                    file: input.file,
                });
            }
            None if msgs.len() == 1 => return None,
            None => {
                failed += 1;
                manifest.push(format!("{number}. {name}: could not be downloaded"));
            }
        }
    }
    if failed > 0 && sections.is_empty() && prompt.trim().is_empty() && quoted.is_empty() {
        return None;
    }
    let mut head = format!("{prompt}{quoted}");
    if manifest.len() > 1 || failed > 0 {
        let body = format!(
            "{} files were sent together.\n{}",
            manifest.len(),
            manifest.join("\n")
        );
        head.push_str(&media::data_block("manifest", "attachments", &body));
    }
    if compact {
        compact_sections(head.len(), &mut sections);
    }
    let mut text = head;
    for section in &sections {
        text.push_str(&section.text);
    }
    if compact && text.len() > TEXT_BUDGET {
        text = spill(hub, prompt, text);
    }
    Some((text, blocks))
}

/// Replaces the largest inlined sections with path references until the total fits.
fn compact_sections(head_len: usize, sections: &mut [Section]) {
    loop {
        let total = head_len + sections.iter().map(|s| s.text.len()).sum::<usize>();
        if total <= TEXT_BUDGET {
            return;
        }
        let best = sections
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                let file = s.file.as_ref()?;
                let body = json!({
                    "path": file.path,
                    "note": "content not inlined; read the file at this path",
                })
                .to_string();
                let short = media::data_block("attachment", &file.name, &body);
                let saved = s.text.len().checked_sub(short.len())?;
                (saved > 0).then_some((saved, i, short))
            })
            .max_by_key(|(saved, _, _)| *saved);
        let Some((_, index, short)) = best else {
            return;
        };
        sections[index].text = short;
    }
}

/// Last resort for a prompt that still does not fit: store it and point at the file.
fn spill(hub: &TelegramHub, prompt: &str, full: String) -> String {
    let config = hub.config();
    let dir = media::media_dir(config.data_dir.as_deref());
    let stored: Option<PathBuf> =
        media::store(&dir, "prompt", redact_secrets(&full).as_bytes()).ok();
    let Some(path) = stored else {
        // The inbox reports the size error to the user.
        return full;
    };
    let mut end = prompt.len().min(PREVIEW_BYTES);
    while !prompt.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n\n(The full message, {} bytes, was too large to include. Read it from {} before answering.)",
        &prompt[..end],
        full.len(),
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::tokens::AdminLevel;
    use harness_core::tools::Toolset;

    fn part(id: i64) -> Part {
        Part {
            principal: TgPrincipal {
                user_id: 1,
                user_name: "a".into(),
                chat_id: 1,
                thread_id: None,
                level: AdminLevel::Admin,
                toolset: Toolset::Admin,
                static_admin: true,
            },
            msg: serde_json::from_value(
                json!({ "message_id": id, "chat": { "id": 1, "type": "private" } }),
            )
            .unwrap(),
            prompt: String::new(),
        }
    }

    const KEY: BatchKey = (1, None, 1);

    #[test]
    fn debounce_extends_until_the_hard_cap() {
        let albums = Albums::default();
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let Push::Started(batch) = albums.push(KEY, part(1), true, at(0)) else {
            panic!("expected a new batch");
        };
        for (i, ms) in [1000, 2000, 3000, 4000, 5000].into_iter().enumerate() {
            assert!(matches!(
                albums.push(KEY, part(2 + i as i64), true, at(ms)),
                Push::Joined
            ));
        }
        assert!(matches!(
            albums.take_due(KEY, batch, at(5500)),
            Due::Wait(t) if t == at(6000)
        ));
        let Due::Ready(parts) = albums.take_due(KEY, batch, at(6000)) else {
            panic!("expected the batch at the hard cap");
        };
        assert_eq!(parts.len(), 6);
        assert!(matches!(albums.take_due(KEY, batch, at(6000)), Due::Gone));
        // A late part opens a new batch that the old timer cannot take.
        assert!(matches!(
            albums.push(KEY, part(9), true, at(6001)),
            Push::Started(next) if next != batch
        ));
        assert!(matches!(albums.take_due(KEY, batch, at(20_000)), Due::Gone));
    }

    #[test]
    fn part_cap_dispatches_at_once_and_text_cannot_open_a_batch() {
        let albums = Albums::default();
        let now = Instant::now();
        assert!(matches!(
            albums.push(KEY, part(0), false, now),
            Push::NotPending(_)
        ));
        assert!(matches!(
            albums.push(KEY, part(1), true, now),
            Push::Started(_)
        ));
        for i in 2..MAX_PARTS as i64 {
            assert!(matches!(albums.push(KEY, part(i), true, now), Push::Joined));
        }
        let Push::Full(parts) = albums.push(KEY, part(99), true, now) else {
            panic!("expected a full batch");
        };
        assert_eq!(parts.len(), MAX_PARTS);
    }

    #[test]
    fn oversized_documents_become_path_references() {
        let section = |name: &str, len: usize| Section {
            text: "x".repeat(len),
            file: Some(StoredFile {
                name: name.to_string(),
                path: PathBuf::from(format!("/m/{name}")),
            }),
        };
        let mut sections = vec![section("small.txt", 100), section("big.txt", 40_000)];
        compact_sections(10, &mut sections);
        assert_eq!(sections[0].text, "x".repeat(100));
        assert!(
            sections[1].text.contains("/m/big.txt"),
            "{}",
            sections[1].text
        );
        assert!(sections[1].text.len() < 1000);
    }
}
