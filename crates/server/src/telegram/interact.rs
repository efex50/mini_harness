//! Pending interactive inline-button store (`PendingInteraction`) with anti-replay nonces,
//! authorization-before-removal protection against button hijacking, external resolution sync,
//! and 10-second expiry sweeping.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use tokio::sync::oneshot;

use crate::admin::agent::AdminAgent;
use crate::fleet::tokens::AdminLevel;
use crate::telegram::types::{InlineKeyboardButton, InlineKeyboardMarkup};

pub const CALLBACK_DATA_MAX_BYTES: usize = 64;
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(10);
pub const STEP_UP_CONFIRM_TTL: Duration = Duration::from_secs(60);

/// Mutating command held behind a 60s `[Confirm] [Abort]` step-up gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingAction {
    RunTask {
        worker_id: String,
        task: String,
    },
    ExecCmd {
        worker_id: String,
        command: String,
    },
    /// `/accounts` mutation (add/enable/disable/tag/remove), run by `accounts::execute_account_action`.
    Account(super::accounts::AccountAction),
    /// `/role` candidate-list mutation (Admin DM + step-up), run by `role_cmd::execute_role_action`.
    RoleCandidates {
        args: String,
    },
    /// `/settings` harness setting mutation (Admin DM + step-up), run by `settings_cmd::execute_settings_action`.
    HarnessSetting {
        key: String,
        /// Canonical JSON-encoded value to set, or `None` to reset to default.
        value_json: Option<String>,
    },
    /// `/update`: replace the running binaries (Admin + private chat; re-checked on confirm).
    Update(crate::update::UpdateMode),
    /// `/dangerously-skip-permissions` / `/yolo` (Admin + private chat; re-checked on confirm).
    YoloEnable {
        target: super::yolo_cmd::YoloTarget,
        ttl_mins: u64,
    },
    /// `/mode main full-auto` (Admin + private chat; re-checked on confirm).
    MainModeFullAuto,
    /// `/channel-token` (private Admin DM; re-checked on confirm, as are the variants below).
    ChannelToken {
        cap: super::acl::ChatCap,
    },
    /// `/allow-user`.
    AllowUser {
        target: super::acl::UserTarget,
        role: super::acl::UserRole,
    },
    /// `/revoke-user`.
    RevokeUser {
        target: super::acl::UserTarget,
    },
    /// `/revoke-chat`.
    RevokeChat {
        chat_id: i64,
    },
    /// Confirmation card of a claimed `@username`.
    BindUser {
        user_id: i64,
        username_lc: String,
    },
}

/// Result returned by [`crate::telegram::TelegramHub::ask`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct HumanAnswer {
    pub choice: Option<String>,
    pub choice_index: Option<usize>,
    pub text: Option<String>,
    pub user_id: i64,
    pub user_name: String,
    pub at_ms: u64,
}

/// Error returned by [`crate::telegram::TelegramHub::ask`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskError {
    Timeout,
    Denied(String),
    Unavailable(String),
}

impl std::fmt::Display for AskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AskError::Timeout => write!(f, "timed out waiting for human response"),
            AskError::Denied(msg) => write!(f, "human response denied: {msg}"),
            AskError::Unavailable(msg) => write!(f, "telegram unavailable: {msg}"),
        }
    }
}

impl std::error::Error for AskError {}

pub enum InteractionKind {
    AgentApproval {
        agent: Arc<AdminAgent>,
        req_id: String,
        summary: String,
    },
    WorkerApproval {
        approval_id: String,
        worker_id: String,
        title: String,
    },
    Enrollment {
        worker_id: String,
    },
    Pairing {
        pair_id: String,
        pair_code: String,
        fingerprint: String,
    },
    /// Approve/deny only: Telegram never claims or shows an activation secret.
    Provision {
        id: String,
        params_hash: String,
    },
    /// `[Cancel]` of a Main Agent turn.
    MainCancel,
    Confirm {
        action: PendingAction,
        summary: String,
    },
    Cancel {
        chat_id: i64,
        thread_id: Option<i64>,
    },
    Ask {
        question: String,
        options: Vec<String>,
        allow_text: bool,
        reply: oneshot::Sender<HumanAnswer>,
    },
}

pub struct PendingInteraction {
    pub nonce: String,
    pub kind: InteractionKind,
    pub chat_id: i64,
    pub message_id: i64,
    pub allowed_users: Vec<i64>,
    pub min_level: AdminLevel,
    pub expires_at: Instant,
    /// Original escaped HTML header/body used when editing the message on resolution/expiry.
    pub base_html: String,
}

/// Result of attempting to claim a pending interaction from a `callback_query`.
pub enum TakeOutcome {
    Taken {
        entry: PendingInteraction,
        choice_index: usize,
    },
    AlreadyHandled,
    Expired {
        chat_id: i64,
        message_id: i64,
        base_html: String,
    },
    /// Caller was not in `allowed_users` or lacked `min_level`. Entry was NOT removed!
    Unauthorized,
    /// `chat_id` or `message_id` did not match. Entry was NOT removed!
    MessageMismatch,
    InvalidData,
}

pub(super) enum TakeTextOutcome {
    Taken(PendingInteraction),
    ButtonsOnly,
    Ignored,
}

/// External resolution target for synchronizing Admin API / backend resolutions back to Telegram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalTarget<'a> {
    WorkerApproval(&'a str),
    Enrollment(&'a str),
    Pairing(&'a str),
    AgentApproval(&'a str),
    Provision(&'a str),
}

impl ExternalTarget<'_> {
    fn key(self) -> String {
        match self {
            ExternalTarget::WorkerApproval(id) => format!("worker:{id}"),
            ExternalTarget::Enrollment(id) => format!("enroll:{id}"),
            ExternalTarget::Pairing(id) => format!("pair:{id}"),
            ExternalTarget::AgentApproval(id) => format!("agent:{id}"),
            ExternalTarget::Provision(id) => format!("provision:{id}"),
        }
    }
}

/// Returns the external sync key for an approval/enrollment/pairing/provision interaction.
pub fn external_target_of(kind: &InteractionKind) -> Option<ExternalTarget<'_>> {
    match kind {
        InteractionKind::WorkerApproval { approval_id, .. } => {
            Some(ExternalTarget::WorkerApproval(approval_id))
        }
        InteractionKind::Enrollment { worker_id } => Some(ExternalTarget::Enrollment(worker_id)),
        InteractionKind::Pairing { pair_id, .. } => Some(ExternalTarget::Pairing(pair_id)),
        InteractionKind::AgentApproval { req_id, .. } => {
            Some(ExternalTarget::AgentApproval(req_id))
        }
        InteractionKind::Provision { id, .. } => Some(ExternalTarget::Provision(id)),
        _ => None,
    }
}

/// Formats a resolved/expired approval card cleanly in place (softening any stale
/// `"Approval Required"` or `"Approval Needed"` urgency header while preserving the ID/tool/summary audit trail).
pub fn format_resolved_card_html(base_html: &str, status_line: &str) -> String {
    let header_cleaned = if base_html.contains("Approval Required") {
        base_html.replacen("Approval Required", "Approval", 1)
    } else {
        base_html.replacen("Approval Needed", "Approval", 1)
    };
    format!("{header_cleaned}\n\n{status_line}")
}

const RECENTLY_RESOLVED_CAP: usize = 256;

/// Thread-safe store of active inline-button nonces.
#[derive(Default)]
pub struct InteractionStore {
    entries: Mutex<HashMap<String, PendingInteraction>>,
    /// Bounded ring of recently resolved external targets to suppress late/raced cards.
    recently_resolved: Mutex<VecDeque<String>>,
}

impl InteractionStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Generates a `"tg_" + 12B base64url` nonce (19 ASCII characters).
    pub fn generate_nonce() -> String {
        let mut bytes = [0u8; 12];
        SystemRandom::new()
            .fill(&mut bytes)
            .expect("system CSPRNG failed");
        format!("tg_{}", base64url_no_pad(&bytes))
    }

    /// Formats `callback_data` as `"<nonce>:<choice_idx>"` (strictly `<= 64` bytes).
    pub fn callback_data(nonce: &str, choice_index: usize) -> String {
        let data = format!("{nonce}:{choice_index}");
        debug_assert!(data.len() <= CALLBACK_DATA_MAX_BYTES);
        data
    }

    /// Builds a single-row `[Approve] [Deny]` inline keyboard for `nonce`.
    pub fn approve_deny_keyboard(nonce: &str) -> InlineKeyboardMarkup {
        InlineKeyboardMarkup {
            inline_keyboard: vec![vec![
                InlineKeyboardButton::callback("✅ Approve", Self::callback_data(nonce, 1)),
                InlineKeyboardButton::callback("❌ Deny", Self::callback_data(nonce, 0)),
            ]],
        }
    }

    /// Builds a single-row `[Confirm] [Abort]` inline keyboard for `nonce`.
    pub fn confirm_abort_keyboard(nonce: &str) -> InlineKeyboardMarkup {
        InlineKeyboardMarkup {
            inline_keyboard: vec![vec![
                InlineKeyboardButton::callback("✅ Confirm", Self::callback_data(nonce, 1)),
                InlineKeyboardButton::callback("🛑 Abort", Self::callback_data(nonce, 0)),
            ]],
        }
    }

    /// Builds a single `[Cancel]` button for `nonce`.
    pub fn cancel_keyboard(nonce: &str) -> InlineKeyboardMarkup {
        InlineKeyboardMarkup {
            inline_keyboard: vec![vec![InlineKeyboardButton::callback(
                "🛑 Cancel",
                Self::callback_data(nonce, 0),
            )]],
        }
    }

    /// Builds a multi-option inline keyboard (2 buttons per row) for `ask_human`.
    pub fn options_keyboard(nonce: &str, options: &[String]) -> InlineKeyboardMarkup {
        let mut rows = Vec::new();
        let mut row = Vec::new();
        for (idx, label) in options.iter().enumerate() {
            let short_label: String = label.chars().take(60).collect();
            row.push(InlineKeyboardButton::callback(
                short_label,
                Self::callback_data(nonce, idx),
            ));
            if row.len() == 2 {
                rows.push(std::mem::take(&mut row));
            }
        }
        if !row.is_empty() {
            rows.push(row);
        }
        InlineKeyboardMarkup {
            inline_keyboard: rows,
        }
    }

    pub fn insert(&self, entry: PendingInteraction) {
        let mut map = self.entries.lock().expect("interact lock poisoned");
        map.insert(entry.nonce.clone(), entry);
    }

    pub fn remove_nonce(&self, nonce: &str) -> Option<PendingInteraction> {
        let mut map = self.entries.lock().expect("interact lock poisoned");
        map.remove(nonce)
    }

    pub fn len(&self) -> usize {
        self.entries.lock().expect("interact lock poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Atomically verifies `chat_id`, `message_id`, `allowed_users`, `min_level`, and expiry
    /// **BEFORE** removing `nonce` from the store.
    ///
    /// Security guarantee: an unauthorized user or mismatched message NEVER burns an admin's
    /// pending button.
    pub fn try_take(
        &self,
        callback_data: &str,
        chat_id: i64,
        message_id: i64,
        from_id: i64,
        level: AdminLevel,
        now: Instant,
    ) -> TakeOutcome {
        let Some((nonce, choice_str)) = callback_data.split_once(':') else {
            return TakeOutcome::InvalidData;
        };
        let Ok(choice_index) = choice_str.parse::<usize>() else {
            return TakeOutcome::InvalidData;
        };

        let mut map = self.entries.lock().expect("interact lock poisoned");
        let Some(existing) = map.get(nonce) else {
            return TakeOutcome::AlreadyHandled;
        };

        if existing.expires_at <= now {
            let removed = map.remove(nonce).expect("present");
            return TakeOutcome::Expired {
                chat_id: removed.chat_id,
                message_id: removed.message_id,
                base_html: removed.base_html,
            };
        }

        // CRITICAL: check chat_id, message_id, and user authorization BEFORE map.remove!
        if existing.chat_id != chat_id || existing.message_id != message_id {
            return TakeOutcome::MessageMismatch;
        }
        if !existing.allowed_users.contains(&from_id) || level < existing.min_level {
            return TakeOutcome::Unauthorized;
        }

        if let InteractionKind::Ask { options, reply, .. } = &existing.kind {
            if reply.is_closed() {
                return TakeOutcome::AlreadyHandled;
            }
            if choice_index >= options.len() {
                return TakeOutcome::InvalidData;
            }
        }

        let entry = map.remove(nonce).expect("present");
        TakeOutcome::Taken {
            entry,
            choice_index,
        }
    }

    pub(super) fn try_take_text(
        &self,
        chat_id: i64,
        message_id: i64,
        from_id: i64,
        level: AdminLevel,
        now: Instant,
    ) -> TakeTextOutcome {
        let mut map = self.entries.lock().expect("interact lock poisoned");
        let Some(entry) = map.values().find(|entry| {
            entry.chat_id == chat_id
                && entry.message_id == message_id
                && matches!(entry.kind, InteractionKind::Ask { .. })
        }) else {
            return TakeTextOutcome::Ignored;
        };
        if entry.expires_at <= now
            || !entry.allowed_users.contains(&from_id)
            || level < entry.min_level
        {
            return TakeTextOutcome::Ignored;
        }
        match &entry.kind {
            InteractionKind::Ask { reply, .. } if reply.is_closed() => TakeTextOutcome::Ignored,
            InteractionKind::Ask {
                allow_text: false, ..
            } => TakeTextOutcome::ButtonsOnly,
            _ => {
                let nonce = entry.nonce.clone();
                TakeTextOutcome::Taken(map.remove(&nonce).expect("present"))
            }
        }
    }

    /// Records `target` as resolved so delayed or racing card sends are suppressed.
    pub fn mark_resolved(&self, target: ExternalTarget<'_>) {
        let key = target.key();
        let mut ring = self
            .recently_resolved
            .lock()
            .expect("interact resolved lock poisoned");
        if ring.iter().any(|k| k == &key) {
            return;
        }
        if ring.len() >= RECENTLY_RESOLVED_CAP {
            ring.pop_front();
        }
        ring.push_back(key);
    }

    /// Returns `true` if `target` was recently resolved (via Telegram button or external sync).
    pub fn was_recently_resolved(&self, target: ExternalTarget<'_>) -> bool {
        let key = target.key();
        let ring = self
            .recently_resolved
            .lock()
            .expect("interact resolved lock poisoned");
        ring.iter().any(|k| k == &key)
    }

    /// Returns `true` when `chat_id` already has a live (unexpired) card for `target`.
    pub fn has_active_external(
        &self,
        chat_id: i64,
        target: ExternalTarget<'_>,
        now: Instant,
    ) -> bool {
        let map = self.entries.lock().expect("interact lock poisoned");
        map.values().any(|entry| {
            entry.chat_id == chat_id
                && entry.expires_at > now
                && external_target_of(&entry.kind) == Some(target)
        })
    }

    /// Removes any remaining interactions whose nonces are in `nonces`, returning
    /// `(chat_id, message_id, base_html)` for cleanup.
    pub fn remove_by_nonces(&self, nonces: &[String]) -> Vec<(i64, i64, String)> {
        if nonces.is_empty() {
            return Vec::new();
        }
        let mut map = self.entries.lock().expect("interact lock poisoned");
        let mut out = Vec::new();
        for nonce in nonces {
            if let Some(entry) = map.remove(nonce) {
                out.push((entry.chat_id, entry.message_id, entry.base_html));
            }
        }
        out
    }

    /// Removes all pending entries matching `target` (e.g. when resolved through the Admin API),
    /// returning `(chat_id, message_id, base_html)` for each message to edit.
    pub fn remove_by_external(&self, target: ExternalTarget<'_>) -> Vec<(i64, i64, String)> {
        self.mark_resolved(target);
        let mut map = self.entries.lock().expect("interact lock poisoned");
        let matched: Vec<String> = map
            .iter()
            .filter_map(|(nonce, entry)| {
                (external_target_of(&entry.kind) == Some(target)).then(|| nonce.clone())
            })
            .collect();

        let mut out = Vec::with_capacity(matched.len());
        for nonce in matched {
            if let Some(entry) = map.remove(&nonce) {
                out.push((entry.chat_id, entry.message_id, entry.base_html));
            }
        }
        out
    }

    /// Removes all expired entries as of `now`, returning `(chat_id, message_id, base_html)`
    /// for each message to edit to `"⌛ Expired"`.
    pub fn sweep_expired(&self, now: Instant) -> Vec<(i64, i64, String)> {
        let mut map = self.entries.lock().expect("interact lock poisoned");
        let expired: Vec<String> = map
            .iter()
            .filter_map(|(nonce, entry)| (entry.expires_at <= now).then(|| nonce.clone()))
            .collect();
        let mut out = Vec::with_capacity(expired.len());
        for nonce in expired {
            if let Some(entry) = map.remove(&nonce) {
                out.push((entry.chat_id, entry.message_id, entry.base_html));
            }
        }
        out
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn base64url_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        }
    }
    out
}
