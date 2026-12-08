//! Strict fail-closed Telegram update authentication, authorization, and inbound rate limiting.
//!
//! Security contract:
//! - Unauthorized users/chats receive ZERO access to tools, commands, or agents.
//! - Updates from non-allowlisted users/chats, `Notify` chats, bots, forwarded/via_bot/sender_chat
//!   messages, or edited/channel posts are dropped silently and audited via
//!   `AuditLog::denied_coalesced` with action `"tg.denied"`.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use harness_core::tools::Toolset;
use serde_json::json;

use crate::admin::auth::AdminPrincipal;
use crate::fleet::audit::{AuditActor, AuditLog};
use crate::fleet::tokens::AdminLevel;
use crate::telegram::config::{ChatRole, TelegramConfig};
use crate::telegram::types::Update;

pub const INBOUND_RATE_LIMIT_MAX: usize = 10;
pub const INBOUND_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const MAX_TRACKED_USERS: usize = 1024;

/// Verified Telegram admin principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TgPrincipal {
    pub user_id: i64,
    pub user_name: String,
    pub chat_id: i64,
    pub thread_id: Option<i64>,
    pub level: AdminLevel,
    pub toolset: Toolset,
}

impl TgPrincipal {
    /// Audit actor attributed to this Telegram admin (`role = "telegram"`).
    pub fn audit_actor(&self) -> AuditActor {
        AuditActor::new("telegram")
            .token(format!("tg:{}", self.user_id), self.user_name.clone())
            .peer_str(format!("tg:chat:{}", self.chat_id))
            .admin_level(self.level.as_str())
    }

    /// Corresponding [`AdminPrincipal`] for `AdminAgent` prompts and approvals.
    pub fn admin_principal(&self) -> AdminPrincipal {
        AdminPrincipal {
            level: self.level,
            token_id: format!("tg:{}", self.user_id),
            token_name: self.user_name.clone(),
        }
    }
}

/// Per-user sliding-window inbound command rate limiter (default 10 commands / minute).
pub struct InboundRateLimiter {
    max_per_window: usize,
    window: Duration,
    entries: Mutex<HashMap<i64, VecDeque<Instant>>>,
}

impl Default for InboundRateLimiter {
    fn default() -> Self {
        Self::new(INBOUND_RATE_LIMIT_MAX, INBOUND_RATE_LIMIT_WINDOW)
    }
}

impl InboundRateLimiter {
    pub fn new(max_per_window: usize, window: Duration) -> Self {
        Self {
            max_per_window: max_per_window.max(1),
            window,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn check_and_record(&self, user_id: i64) -> bool {
        self.check_and_record_at(user_id, Instant::now())
    }

    pub fn check_and_record_at(&self, user_id: i64, now: Instant) -> bool {
        let mut map = self.entries.lock().expect("inbound rate lock poisoned");
        if !map.contains_key(&user_id) && map.len() >= MAX_TRACKED_USERS {
            map.retain(|_, q| {
                q.back()
                    .is_some_and(|t| now.saturating_duration_since(*t) < self.window)
            });
            if map.len() >= MAX_TRACKED_USERS
                && let Some(k) = map.keys().next().copied()
            {
                map.remove(&k);
            }
        }
        let q = map.entry(user_id).or_default();
        while q
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= self.window)
        {
            q.pop_front();
        }
        if q.len() >= self.max_per_window {
            return false;
        }
        q.push_back(now);
        true
    }
}

/// Synthetic IPv6 ULA key for `AuditLog::denied_coalesced` so denials coalesce per `(chat_id, user_id)`.
fn tg_denial_ip(chat_id: Option<i64>, user_id: Option<i64>) -> IpAddr {
    let c = chat_id.unwrap_or(0) as u64;
    let u = user_id.unwrap_or(0) as u64;
    // `denial_key` masks IPv6 to the upper 64 bits (/64), so mix chat_id & user_id into upper 48 bits.
    let mixed = c.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u.rotate_left(17);
    let seg1 = ((mixed >> 32) & 0xffff) as u16;
    let seg2 = ((mixed >> 16) & 0xffff) as u16;
    let seg3 = (mixed & 0xffff) as u16;
    IpAddr::V6(Ipv6Addr::new(0xfd74, seg1, seg2, seg3, 0, 0, 0, 1))
}

fn audit_denied(
    audit: &AuditLog,
    chat_id: Option<i64>,
    user_id: Option<i64>,
    update_id: i64,
    reason: &str,
) {
    let mut actor = AuditActor::new("telegram");
    if let Some(uid) = user_id {
        actor = actor.token(format!("tg:{uid}"), format!("tg:{uid}"));
    }
    if let Some(cid) = chat_id {
        actor = actor.peer_str(format!("tg:chat:{cid}"));
    }
    audit.denied_coalesced(
        "tg.denied",
        actor,
        tg_denial_ip(chat_id, user_id),
        json!({
            "update_id": update_id,
            "chat_id": chat_id,
            "user_id": user_id,
        }),
        reason,
    );
}

/// Strictly resolves an inbound Telegram [`Update`] into an authorized [`TgPrincipal`].
///
/// Returns `None` (silently dropping the update and writing a coalesced `tg.denied` audit record)
/// on ANY failed check.
pub fn resolve_principal(
    update: &Update,
    bot_id: Option<i64>,
    config: &TelegramConfig,
    audit: &AuditLog,
    limiter: &InboundRateLimiter,
) -> Option<TgPrincipal> {
    if update.edited_message.is_some() {
        audit_denied(
            audit,
            None,
            None,
            update.update_id,
            "edited_message_rejected",
        );
        return None;
    }
    if update.channel_post.is_some() || update.edited_channel_post.is_some() {
        audit_denied(audit, None, None, update.update_id, "channel_post_rejected");
        return None;
    }

    let (from, chat, thread_id) = if let Some(msg) = &update.message {
        if msg.sender_chat.is_some() {
            audit_denied(
                audit,
                Some(msg.chat.id),
                msg.from.as_ref().map(|u| u.id),
                update.update_id,
                "sender_chat_rejected",
            );
            return None;
        }
        if msg.forward_origin.is_some()
            || msg.forward_from.is_some()
            || msg.forward_from_chat.is_some()
        {
            audit_denied(
                audit,
                Some(msg.chat.id),
                msg.from.as_ref().map(|u| u.id),
                update.update_id,
                "forwarded_message_rejected",
            );
            return None;
        }
        if msg.via_bot.is_some() {
            audit_denied(
                audit,
                Some(msg.chat.id),
                msg.from.as_ref().map(|u| u.id),
                update.update_id,
                "via_bot_rejected",
            );
            return None;
        }
        let Some(from) = msg.from.as_ref() else {
            audit_denied(
                audit,
                Some(msg.chat.id),
                None,
                update.update_id,
                "missing_from",
            );
            return None;
        };
        (from, &msg.chat, msg.message_thread_id)
    } else if let Some(cb) = &update.callback_query {
        let Some(msg) = cb.message.as_ref() else {
            audit_denied(
                audit,
                None,
                Some(cb.from.id),
                update.update_id,
                "callback_missing_message",
            );
            return None;
        };
        if msg.sender_chat.is_some() {
            audit_denied(
                audit,
                Some(msg.chat.id),
                Some(cb.from.id),
                update.update_id,
                "sender_chat_rejected",
            );
            return None;
        }
        (&cb.from, &msg.chat, msg.message_thread_id)
    } else {
        audit_denied(
            audit,
            None,
            None,
            update.update_id,
            "unsupported_update_kind",
        );
        return None;
    };

    if from.is_bot {
        audit_denied(
            audit,
            Some(chat.id),
            Some(from.id),
            update.update_id,
            "bot_sender_rejected",
        );
        return None;
    }
    if bot_id.is_some_and(|bid| from.id == bid) {
        audit_denied(
            audit,
            Some(chat.id),
            Some(from.id),
            update.update_id,
            "self_bot_rejected",
        );
        return None;
    }

    let Some(chat_rule) = config.find_chat(chat.id, thread_id) else {
        audit_denied(
            audit,
            Some(chat.id),
            Some(from.id),
            update.update_id,
            "chat_not_allowlisted",
        );
        return None;
    };
    if chat_rule.role != ChatRole::Admin {
        audit_denied(
            audit,
            Some(chat.id),
            Some(from.id),
            update.update_id,
            "notify_chat_inbound_rejected",
        );
        return None;
    }

    let Some(user_rule) = config.find_user(from.id) else {
        audit_denied(
            audit,
            Some(chat.id),
            Some(from.id),
            update.update_id,
            "user_not_allowlisted",
        );
        return None;
    };

    let is_private = chat.kind == "private" || chat.id > 0;
    if is_private {
        if chat.id != from.id {
            audit_denied(
                audit,
                Some(chat.id),
                Some(from.id),
                update.update_id,
                "private_chat_user_mismatch",
            );
            return None;
        }
    } else if !chat_rule.users.contains(&from.id) {
        audit_denied(
            audit,
            Some(chat.id),
            Some(from.id),
            update.update_id,
            "user_not_in_group_allowlist",
        );
        return None;
    }

    if !limiter.check_and_record(from.id) {
        audit_denied(
            audit,
            Some(chat.id),
            Some(from.id),
            update.update_id,
            "inbound_rate_limited",
        );
        return None;
    }

    Some(TgPrincipal {
        user_id: user_rule.id,
        user_name: user_rule.name.clone(),
        chat_id: chat.id,
        thread_id: chat_rule.thread_id.or(thread_id),
        level: AdminLevel::Admin,
        toolset: Toolset::Admin,
    })
}
