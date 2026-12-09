//! `FleetEvent` alert fan-out with 60-second storm coalescing and per-chat event filtering.
//!
//! Security invariants:
//! - `Notify` chats NEVER receive inline approval buttons.
//! - Only `Admin` chats with `approvals = true` receive inline approval buttons.
//! - Repeated `(event, worker)` alerts and repeated `EnrollmentPending` events for the same
//!   `worker_id` are coalesced within the configured window (default 60s).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::fleet::events::FleetEvent;
use crate::telegram::config::{ChatRole, TelegramChatRule, TelegramConfig};
use crate::telegram::render::{escape_html, safe_html};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CoalesceKey {
    RmmAlert { event: String, worker: String },
    EnrollmentPending { worker_id: String },
    PairingPending { fingerprint: String },
}

struct WindowEntry {
    first_seen: Instant,
    suppressed: u64,
}

/// Coalesces repeated `(event, worker)` and `EnrollmentPending(worker_id)` alerts within `window`.
pub struct AlertCoalescer {
    window: Duration,
    entries: Mutex<HashMap<CoalesceKey, WindowEntry>>,
}

impl AlertCoalescer {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Returns `Some(previous_suppressed_count)` if this event should be emitted now, or `None`
    /// if it was coalesced into an active window.
    pub fn should_emit(&self, key: CoalesceKey) -> Option<u64> {
        self.should_emit_at(key, Instant::now())
    }

    pub fn should_emit_at(&self, key: CoalesceKey, now: Instant) -> Option<u64> {
        let mut map = self.entries.lock().expect("coalescer lock poisoned");
        if self.window.is_zero() {
            return Some(0);
        }
        match map.get_mut(&key) {
            Some(entry) if now.saturating_duration_since(entry.first_seen) < self.window => {
                entry.suppressed = entry.suppressed.saturating_add(1);
                None
            }
            Some(entry) => {
                let suppressed = entry.suppressed;
                entry.first_seen = now;
                entry.suppressed = 0;
                Some(suppressed)
            }
            None => {
                if map.len() >= 1024 {
                    map.retain(|_, v| now.saturating_duration_since(v.first_seen) < self.window);
                }
                map.insert(
                    key,
                    WindowEntry {
                        first_seen: now,
                        suppressed: 0,
                    },
                );
                Some(0)
            }
        }
    }
}

/// Returns the canonical event name for chat `events` filtering.
pub fn fleet_event_name(ev: &FleetEvent) -> &str {
    match ev {
        FleetEvent::RmmAlert { event, .. } => event.as_str(),
        FleetEvent::WorkerApprovalRequested { .. } => "approval.requested",
        FleetEvent::WorkerApprovalResolved { .. } => "approval.resolved",
        FleetEvent::EnrollmentPending { .. } => "enrollment.pending",
        FleetEvent::EnrollmentResolved { .. } => "enrollment.resolved",
        FleetEvent::PairingPending { .. } => "pairing.pending",
        FleetEvent::PairingResolved { .. } => "pairing.resolved",
        FleetEvent::ProvisionRequested { .. } => "provision.requested",
        FleetEvent::ProvisionResolved { .. } => "provision.resolved",
    }
}

/// Whether `chat` is subscribed to `event_name` (empty `chat.events` means all events).
pub fn chat_subscribes_to(chat: &TelegramChatRule, event_name: &str) -> bool {
    chat.events.is_empty() || chat.events.iter().any(|e| e == event_name)
}

/// Returns whether inline approval buttons may be attached for `chat`.
///
/// Strict invariant: `Notify` chats ALWAYS return `false`.
pub fn chat_allows_approval_buttons(chat: &TelegramChatRule) -> bool {
    chat.role == ChatRole::Admin && chat.approvals
}

/// Computes the allowed user IDs who may tap an approval button posted to `chat`.
pub fn approval_allowed_users(chat: &TelegramChatRule, cfg: &TelegramConfig) -> Vec<i64> {
    if chat.role != ChatRole::Admin {
        return Vec::new();
    }
    if chat.id > 0 {
        // Private DM: only the DM user if allowlisted.
        if cfg.find_user(chat.id).is_some() {
            vec![chat.id]
        } else {
            Vec::new()
        }
    } else {
        // Group/supergroup: intersection of chat.users and cfg.users.
        chat.users
            .iter()
            .copied()
            .filter(|uid| cfg.find_user(*uid).is_some())
            .collect()
    }
}

/// Extracts the coalescing key for an alert/enrollment event, if applicable.
pub fn coalesce_key_for(ev: &FleetEvent) -> Option<CoalesceKey> {
    match ev {
        FleetEvent::RmmAlert { event, data, .. } => {
            let worker = data
                .get("worker")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    data.get("workers")
                        .and_then(|v| v.as_array())
                        .and_then(|arr| arr.first())
                        .and_then(|v| v.as_str())
                })
                .or_else(|| data.get("token_id").and_then(|v| v.as_str()))
                .unwrap_or("_")
                .to_string();
            Some(CoalesceKey::RmmAlert {
                event: event.clone(),
                worker,
            })
        }
        FleetEvent::EnrollmentPending { worker_id, .. } => Some(CoalesceKey::EnrollmentPending {
            worker_id: worker_id.clone(),
        }),
        FleetEvent::PairingPending { fingerprint, .. } => Some(CoalesceKey::PairingPending {
            fingerprint: fingerprint.clone(),
        }),
        _ => None,
    }
}

/// Formats a [`FleetEvent`] into a redacted, HTML-escaped Telegram message.
pub fn format_fleet_event_html(
    ev: &FleetEvent,
    bot_token: Option<&str>,
    prior_suppressed: u64,
) -> String {
    let suffix = if prior_suppressed > 0 {
        format!("\n<i>(+{prior_suppressed} similar alerts coalesced in previous window)</i>")
    } else {
        String::new()
    };

    match ev {
        FleetEvent::RmmAlert { event, data, .. } => {
            let icon = match event.as_str() {
                "worker.offline" => "🔴",
                "task.failed" | "task.interrupted" => "⚠️",
                "disk.high" => "💾",
                "token.expiring" => "🔑",
                _ => "🔔",
            };
            let compact_data = serde_json::to_string(data).unwrap_or_default();
            format!(
                "{icon} <b>Alert:</b> <code>{}</code>\n<pre>{}</pre>{suffix}",
                safe_html(event, bot_token),
                safe_html(&compact_data, bot_token),
            )
        }
        FleetEvent::WorkerApprovalRequested {
            approval_id,
            worker_id,
            task_id,
            owner,
            title,
            ..
        } => {
            let task_line = task_id
                .as_deref()
                .map(|t| format!("\n<b>Task:</b> <code>{}</code>", safe_html(t, bot_token)))
                .unwrap_or_default();
            format!(
                "🛡️ <b>Worker Approval Needed</b>\n<b>ID:</b> <code>{}</code>\n<b>Worker:</b> <code>{}</code>{}\n<b>Owner:</b> {}\n<b>Action:</b> {}",
                safe_html(approval_id, bot_token),
                safe_html(worker_id, bot_token),
                task_line,
                safe_html(owner, bot_token),
                safe_html(title, bot_token),
            )
        }
        FleetEvent::WorkerApprovalResolved {
            approval_id,
            worker_id,
            allowed,
            by,
            source,
        } => {
            let verb = if *allowed {
                "✅ Approved"
            } else {
                "❌ Denied"
            };
            format!(
                "{verb} worker approval <code>{}</code> on <code>{}</code> by {} ({})",
                safe_html(approval_id, bot_token),
                safe_html(worker_id, bot_token),
                safe_html(by, bot_token),
                escape_html(source),
            )
        }
        FleetEvent::EnrollmentPending {
            worker_id,
            hostname,
            os,
            arch,
            peer,
            tags,
            ..
        } => {
            let tags_str = if tags.is_empty() {
                "(none)".to_string()
            } else {
                tags.join(", ")
            };
            format!(
                "🆕 <b>Worker Enrollment Pending</b>\n<b>Worker:</b> <code>{}</code>\n<b>Host:</b> <code>{}</code> ({}/{})\n<b>Peer:</b> <code>{}</code>\n<b>Tags:</b> {}{suffix}",
                safe_html(worker_id, bot_token),
                safe_html(hostname, bot_token),
                safe_html(os, bot_token),
                safe_html(arch, bot_token),
                safe_html(peer, bot_token),
                safe_html(&tags_str, bot_token),
            )
        }
        FleetEvent::EnrollmentResolved {
            worker_id,
            approved,
            by,
        } => {
            let verb = if *approved {
                "✅ Approved"
            } else {
                "❌ Rejected"
            };
            format!(
                "{verb} enrollment for <code>{}</code> by {}",
                safe_html(worker_id, bot_token),
                safe_html(by, bot_token),
            )
        }
        FleetEvent::PairingPending {
            pair_id,
            pair_code,
            fingerprint,
            worker_name,
            hostname,
            os,
            arch,
            peer,
            tags,
            ..
        } => {
            let name_line = worker_name
                .as_deref()
                .map(|n| format!("\n<b>Name:</b> <code>{}</code>", safe_html(n, bot_token)))
                .unwrap_or_default();
            let tags_str = if tags.is_empty() {
                "(none)".to_string()
            } else {
                tags.join(", ")
            };
            format!(
                "🔗 <b>Worker Pairing Request</b>\n<b>Code:</b> <code>{}</code>\n<b>Fingerprint:</b> <code>{}</code>\n<b>ID:</b> <code>{}</code>{}\n<b>Host:</b> <code>{}</code> ({}/{})\n<b>Peer:</b> <code>{}</code>\n<b>Tags:</b> {}{suffix}",
                safe_html(pair_code, bot_token),
                safe_html(fingerprint, bot_token),
                safe_html(pair_id, bot_token),
                name_line,
                safe_html(hostname, bot_token),
                safe_html(os, bot_token),
                safe_html(arch, bot_token),
                safe_html(peer, bot_token),
                safe_html(&tags_str, bot_token),
            )
        }
        FleetEvent::PairingResolved {
            pair_id,
            worker_id,
            approved,
            by,
            source,
        } => {
            let verb = if *approved {
                "✅ Approved"
            } else {
                "❌ Denied"
            };
            let wid_part = worker_id
                .as_deref()
                .map(|w| format!(" as <code>{}</code>", safe_html(w, bot_token)))
                .unwrap_or_default();
            format!(
                "{verb} pairing <code>{}</code>{} by {} ({})",
                safe_html(pair_id, bot_token),
                wid_part,
                safe_html(by, bot_token),
                escape_html(source),
            )
        }
        FleetEvent::ProvisionRequested {
            id,
            name,
            kind,
            origin,
            note,
            params_hash,
            ..
        } => {
            let params = serde_json::to_string(kind).unwrap_or_default();
            format!(
                "🧩 <b>Provision Request</b>\n<b>ID:</b> <code>{}</code>\n<b>Name:</b> <code>{}</code>\n<b>Params:</b> <code>{}</code>\n<b>From:</b> {}\n<b>Note (untrusted):</b> <i>{}</i>\n<b>Hash:</b> <code>{}</code>",
                safe_html(id, bot_token),
                safe_html(name, bot_token),
                safe_html(&params, bot_token),
                safe_html(origin, bot_token),
                safe_html(note, bot_token),
                safe_html(params_hash.get(..12).unwrap_or(params_hash), bot_token),
            )
        }
        FleetEvent::ProvisionResolved {
            id,
            approved,
            by,
            source,
        } => {
            let verb = if *approved {
                "✅ Approved"
            } else {
                "❌ Denied"
            };
            format!(
                "{verb} provision request <code>{}</code> by {} ({})",
                safe_html(id, bot_token),
                safe_html(by, bot_token),
                escape_html(source),
            )
        }
    }
}
