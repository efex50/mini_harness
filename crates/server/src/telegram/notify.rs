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

use harness_core::tools::ScopeAccess;

use crate::fleet::events::FleetEvent;
use crate::fleet::server::ScopeApproval;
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

#[derive(Debug, Clone, Default)]
pub struct WorkerApprovalCardContext {
    pub project_id: Option<String>,
    pub kind: Option<String>,
    pub summary: Option<String>,
    pub scope: Option<ScopeApproval>,
    pub recommendation: Option<String>,
}

fn truncate_card_text(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn infer_approval_reason(
    kind: Option<&str>,
    title: &str,
    scope: Option<&ScopeApproval>,
) -> &'static str {
    if let Some(s) = scope {
        return match s.level {
            "L2" => "Requested path is outside the project workspace (L2: inside worker root)",
            "L3" => "Requested path is outside the worker root (L3: host escape)",
            _ => "Requested path requires a scope escape grant",
        };
    }

    let raw = kind
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .unwrap_or_else(|| title.split([':', ' ', '(']).next().unwrap_or("").trim());
    let norm = raw.to_ascii_lowercase();

    match norm.as_str() {
        "shell" | "exec" | "execute" | "bash" => {
            "Shell command requires operator approval under current permission policy"
        }
        "edit" | "write" | "file_write" | "delete" => {
            "File modification requires approval under current permission policy"
        }
        "browser" | "web" => {
            "Browser/network action requires approval under project network policy"
        }
        "container" | "podman" => "Container action requires approval under project Podman policy",
        "git" => "Host git action requires approval under project git policy",
        s if s.starts_with("mcp") || s.starts_with("tool") => {
            "Tool/MCP call requires approval under current permission policy"
        }
        _ => "Action requires approval under active permission policy",
    }
}

/// Formats a worker approval card with optional enriched context (project, scope, summary, advisory).
pub fn format_worker_approval_card_html(
    approval_id: &str,
    worker_id: &str,
    task_id: Option<&str>,
    owner: &str,
    title: &str,
    ctx: Option<&WorkerApprovalCardContext>,
    bot_token: Option<&str>,
) -> String {
    let task_part = task_id
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| format!(" · Task: <code>{}</code>", safe_html(t, bot_token)))
        .unwrap_or_default();

    let mut lines = Vec::new();
    if let Some(scope) = ctx.and_then(|c| c.scope.as_ref()) {
        lines.push(format!(
            "🛡️ <b>Approval Required — Scope Escape ({})</b>",
            safe_html(scope.level, bot_token)
        ));
        let project = ctx
            .and_then(|c| c.project_id.as_deref())
            .or(scope.project_id.as_deref())
            .map(str::trim)
            .filter(|p| !p.is_empty());
        if let Some(project) = project {
            lines.push(format!(
                "<b>Project:</b> <code>{}</code> · <b>Worker:</b> <code>{}</code>",
                safe_html(project, bot_token),
                safe_html(worker_id, bot_token),
            ));
        } else {
            lines.push(format!(
                "<b>Worker:</b> <code>{}</code>",
                safe_html(worker_id, bot_token)
            ));
        }
        let access = match scope.access {
            ScopeAccess::Read => "read",
            ScopeAccess::Write => "write",
        };
        lines.push(format!(
            "<b>Access:</b> <code>{access}</code> on <code>{}</code> (TTL {}s)",
            safe_html(&scope.path_canon, bot_token),
            scope.ttl_secs,
        ));
        let why = infer_approval_reason(ctx.and_then(|c| c.kind.as_deref()), title, Some(scope));
        lines.push(format!("<b>Why:</b> {}", safe_html(why, bot_token)));
        if !scope.reason.trim().is_empty() {
            lines.push(format!(
                "<b>Reason (untrusted):</b> <i>{}</i>",
                safe_html(&truncate_card_text(scope.reason.trim(), 300), bot_token),
            ));
        }
        if let Some(rec) = ctx
            .and_then(|c| c.recommendation.as_deref())
            .map(str::trim)
            .filter(|r| !r.is_empty())
        {
            lines.push(format!(
                "<b>Advisory (untrusted):</b> <i>{}</i>",
                safe_html(&truncate_card_text(rec, 300), bot_token),
            ));
        }
        let short_binding: String = scope.binding_hash.chars().take(12).collect();
        lines.push(format!(
            "<i>ID: <code>{}</code>{task_part} · Binding: <code>{}</code></i>",
            safe_html(approval_id, bot_token),
            safe_html(&short_binding, bot_token),
        ));
    } else {
        lines.push("🛡️ <b>Approval Required</b>".to_string());
        if let Some(project) = ctx
            .and_then(|c| c.project_id.as_deref())
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            lines.push(format!(
                "<b>Project:</b> <code>{}</code> · <b>Worker:</b> <code>{}</code>",
                safe_html(project, bot_token),
                safe_html(worker_id, bot_token),
            ));
        } else {
            lines.push(format!(
                "<b>Worker:</b> <code>{}</code>",
                safe_html(worker_id, bot_token)
            ));
        }
        let kind_opt = ctx
            .and_then(|c| c.kind.as_deref())
            .map(str::trim)
            .filter(|k| !k.is_empty());
        if let Some(kind) = kind_opt {
            lines.push(format!(
                "<b>Tool:</b> <code>{}</code> — <code>{}</code>",
                safe_html(kind, bot_token),
                safe_html(title, bot_token),
            ));
        } else {
            lines.push(format!(
                "<b>Action:</b> <code>{}</code>",
                safe_html(title, bot_token)
            ));
        }
        let why = infer_approval_reason(kind_opt, title, None);
        lines.push(format!("<b>Why:</b> {}", safe_html(why, bot_token)));
        if let Some(summary) = ctx
            .and_then(|c| c.summary.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != title.trim())
        {
            lines.push(format!(
                "<b>Details:</b>\n<pre>{}</pre>",
                safe_html(&truncate_card_text(summary, 800), bot_token),
            ));
        }
        if let Some(rec) = ctx
            .and_then(|c| c.recommendation.as_deref())
            .map(str::trim)
            .filter(|r| !r.is_empty())
        {
            lines.push(format!(
                "<b>Advisory (untrusted):</b> <i>{}</i>",
                safe_html(&truncate_card_text(rec, 300), bot_token),
            ));
        }
        lines.push(format!(
            "<i>ID: <code>{}</code>{task_part} · Owner: {}</i>",
            safe_html(approval_id, bot_token),
            safe_html(owner, bot_token),
        ));
    }

    lines.join("\n")
}

/// Formats an agent-initiated approval request card for Telegram.
pub fn format_agent_approval_card_html(
    req_id: &str,
    agent_label: &str,
    tool: &str,
    summary: &str,
    reason: Option<&str>,
    bot_token: Option<&str>,
) -> String {
    let mut lines = vec![
        "🤖 <b>Approval Required — Agent</b>".to_string(),
        format!(
            "<b>Agent:</b> <code>{}</code>",
            safe_html(agent_label, bot_token)
        ),
        format!("<b>Tool:</b> <code>{}</code>", safe_html(tool, bot_token)),
    ];
    let why = reason
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| infer_approval_reason(Some(tool), tool, None));
    lines.push(format!("<b>Why:</b> {}", safe_html(why, bot_token)));
    if !summary.trim().is_empty() {
        lines.push(format!(
            "<b>Details:</b>\n<pre>{}</pre>",
            safe_html(&truncate_card_text(summary.trim(), 800), bot_token),
        ));
    }
    lines.push(format!(
        "<i>ID: <code>{}</code></i>",
        safe_html(req_id, bot_token)
    ));
    lines.join("\n")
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
        } => format_worker_approval_card_html(
            approval_id,
            worker_id,
            task_id.as_deref(),
            owner,
            title,
            None,
            bot_token,
        ),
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
                "🆕 <b>Approval Required — Worker Enrollment</b>\n<b>Worker:</b> <code>{}</code>\n<b>Host:</b> <code>{}</code> ({}/{})\n<b>Peer:</b> <code>{}</code>\n<b>Tags:</b> {}\n<b>Why:</b> New worker requires admin enrollment approval{suffix}",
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
                "🔗 <b>Approval Required — Worker Pairing</b>\n<b>Code:</b> <code>{}</code>\n<b>Fingerprint:</b> <code>{}</code>{}\n<b>Host:</b> <code>{}</code> ({}/{})\n<b>Peer:</b> <code>{}</code>\n<b>Tags:</b> {}\n<b>Why:</b> Verify code and fingerprint before approving device pairing\n<i>ID: <code>{}</code></i>{suffix}",
                safe_html(pair_code, bot_token),
                safe_html(fingerprint, bot_token),
                name_line,
                safe_html(hostname, bot_token),
                safe_html(os, bot_token),
                safe_html(arch, bot_token),
                safe_html(peer, bot_token),
                safe_html(&tags_str, bot_token),
                safe_html(pair_id, bot_token),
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
            let note_line = if note.trim().is_empty() {
                String::new()
            } else {
                format!(
                    "\n<b>Note (untrusted):</b> <i>{}</i>",
                    safe_html(&truncate_card_text(note.trim(), 300), bot_token)
                )
            };
            let short_hash: String = params_hash.chars().take(12).collect();
            format!(
                "🧩 <b>Approval Required — Provision</b>\n<b>From:</b> {} · <b>Name:</b> <code>{}</code>\n<b>Params:</b> <code>{}</code>\n<b>Why:</b> Provisioning always requires explicit human approval{}\n<i>ID: <code>{}</code> · Hash: <code>{}</code></i>",
                safe_html(origin, bot_token),
                safe_html(name, bot_token),
                safe_html(&params, bot_token),
                note_line,
                safe_html(id, bot_token),
                safe_html(&short_hash, bot_token),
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
