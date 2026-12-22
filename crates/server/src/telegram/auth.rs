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
use crate::telegram::acl::TelegramAcl;
use crate::telegram::config::{ChatRole, TelegramConfig};
use crate::telegram::types::Update;

pub const INBOUND_RATE_LIMIT_MAX: usize = 10;
pub const INBOUND_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const MAX_TRACKED_USERS: usize = 1024;
/// Album parts covered by one rate-limit slot.
const ALBUM_PARTS_PER_SLOT: usize = 10;

/// Verified Telegram principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TgPrincipal {
    pub user_id: i64,
    pub user_name: String,
    pub chat_id: i64,
    pub thread_id: Option<i64>,
    pub level: AdminLevel,
    pub toolset: Toolset,
    pub(crate) static_admin: bool,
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
    /// `(user_id, media_group_id)` to `(parts still covered, slot time)`.
    albums: Mutex<HashMap<(i64, String), (usize, Instant)>>,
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
            albums: Mutex::new(HashMap::new()),
        }
    }

    pub fn check_and_record(&self, user_id: i64) -> bool {
        self.check_and_record_at(user_id, Instant::now())
    }

    /// Like [`Self::check_and_record_at`], but the parts of one album share a slot.
    pub fn check_and_record_album_at(
        &self,
        user_id: i64,
        media_group_id: &str,
        now: Instant,
    ) -> bool {
        let mut albums = self
            .albums
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        albums.retain(|_, (_, at)| now.saturating_duration_since(*at) < self.window);
        let key = (user_id, media_group_id.to_string());
        if let Some((left, _)) = albums.get_mut(&key)
            && *left > 0
        {
            *left -= 1;
            return true;
        }
        if !self.check_and_record_at(user_id, now) {
            return false;
        }
        if albums.len() >= MAX_TRACKED_USERS
            && let Some(k) = albums.keys().next().cloned()
        {
            albums.remove(&k);
        }
        albums.insert(key, (ALBUM_PARTS_PER_SLOT - 1, now));
        true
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
    audit_denied_action(audit, "tg.denied", chat_id, user_id, update_id, reason);
}

/// Coalesced denial record under `action`, keyed per `(chat_id, user_id)`.
pub(crate) fn audit_denied_action(
    audit: &AuditLog,
    action: &str,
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
        action,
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
    resolve_principal_with_acl(update, bot_id, config, None, audit, limiter)
}

/// [`resolve_principal`] extended with the dynamic ACL. Static rules always take precedence and
/// the resulting level is `min(chat cap, user role)`.
pub fn resolve_principal_with_acl(
    update: &Update,
    bot_id: Option<i64>,
    config: &TelegramConfig,
    acl: Option<&TelegramAcl>,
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

    let deny = |reason: &str| {
        audit_denied(
            audit,
            Some(chat.id),
            Some(from.id),
            update.update_id,
            reason,
        );
    };
    let is_private = chat.kind == "private" || chat.id > 0;
    // A chat named in serve.toml is governed by serve.toml, whatever the dynamic file says.
    let static_chat = TelegramAcl::is_static_chat(config, chat.id);
    let chat_rule = config.find_chat(chat.id, thread_id);
    let chat_level = match chat_rule {
        Some(rule) if rule.role != ChatRole::Admin => {
            deny("notify_chat_inbound_rejected");
            return None;
        }
        Some(_) => AdminLevel::Admin,
        None if static_chat => {
            deny("chat_not_allowlisted");
            return None;
        }
        None if is_private => match acl.and_then(|a| a.dynamic_user(config, from.id)) {
            Some(_) => AdminLevel::Admin,
            None => {
                deny("chat_not_allowlisted");
                return None;
            }
        },
        None => match acl.and_then(|a| a.dynamic_chat_cap(config, chat.id)) {
            Some(cap) => match cap.level() {
                Some(level) => level,
                None => {
                    deny("notify_chat_inbound_rejected");
                    return None;
                }
            },
            None => {
                deny("chat_not_allowlisted");
                return None;
            }
        },
    };

    let (user_name, user_level, is_static_admin) = if let Some(rule) = config.find_user(from.id) {
        (rule.name.clone(), AdminLevel::Admin, true)
    } else if let Some((role, name)) = acl.and_then(|a| a.dynamic_user(config, from.id)) {
        (name, role.level(), false)
    } else {
        deny("user_not_allowlisted");
        return None;
    };

    if is_private {
        if chat.id != from.id {
            deny("private_chat_user_mismatch");
            return None;
        }
    } else if chat_rule.is_some_and(|rule| !rule.users.contains(&from.id)) {
        deny("user_not_in_group_allowlist");
        return None;
    }

    let media_group_id = update
        .message
        .as_ref()
        .and_then(|m| m.media_group_id.as_deref());
    let within_limit = match media_group_id {
        Some(group) => limiter.check_and_record_album_at(from.id, group, Instant::now()),
        None => limiter.check_and_record(from.id),
    };
    if !within_limit {
        audit_denied(
            audit,
            Some(chat.id),
            Some(from.id),
            update.update_id,
            "inbound_rate_limited",
        );
        return None;
    }

    let non_notify_chat = match chat_rule {
        Some(rule) => rule.role == ChatRole::Admin,
        None if is_private => true,
        None => acl
            .and_then(|a| a.dynamic_chat_cap(config, chat.id))
            .is_some_and(|cap| cap != crate::telegram::acl::ChatCap::Notify),
    };
    let level = chat_level.min(user_level);
    Some(TgPrincipal {
        user_id: from.id,
        user_name,
        chat_id: chat.id,
        thread_id: chat_rule.and_then(|r| r.thread_id).or(thread_id),
        level,
        toolset: if level == AdminLevel::Viewer {
            Toolset::ReadOnly
        } else {
            Toolset::Admin
        },
        static_admin: is_static_admin && user_level == AdminLevel::Admin && non_notify_chat,
    })
}
