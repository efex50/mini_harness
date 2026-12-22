//! `/bugs`: inspect tracked bugs and (in private Admin DMs) trigger fixes, close bugs, or toggle
//! automatic fixing.
//!
//! Security contract (`AGENTS.md` §3):
//! - Read subcommands (`list`, `show`) are forbidden in `Notify` chats and silently denied.
//! - Mutating subcommands (`fix`, `close`, `auto on|off`) require `AdminLevel::Admin` in a private
//!   DM (`chat_id > 0 && chat_id == user_id`); unauthorized callers receive no reply and are
//!   audited as `tg.denied`.
//! - Every rendered field goes through `hub.safe_html(...)` (secret redaction BEFORE HTML
//!   escaping).

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::str::FromStr;
use std::sync::{Arc, RwLock};

use serde_json::json;

use crate::bugs::{
    AutoFixCoordinator, Bug, BugEvent, BugListFilter, BugStatus, BugStore, BugsConfig, Triage,
};
use crate::fleet::store_util::now_unix;
use crate::fleet::tokens::AdminLevel;
use crate::telegram::TelegramHub;
use crate::telegram::auth::TgPrincipal;
use crate::telegram::project_route::is_notify_chat;
use crate::telegram::render::{MAX_CHUNK_CHARS, split_html_preserving_pre};

const USAGE: &str = "<code>/bugs [list [open|fixing|fixed|wontfix|needs_human|all]]</code>\n\
    <code>/bugs show &lt;id&gt;</code>\n\
    <code>/bugs fix &lt;id&gt;</code> (Admin DM)\n\
    <code>/bugs close &lt;id&gt; [reason]</code> (Admin DM)\n\
    <code>/bugs auto &lt;on|off&gt;</code> (Admin DM)";

const LIST_LIMIT: usize = 20;
const DETAIL_FIELD_PREVIEW_BYTES: usize = 900;
const MAX_BUG_ID_LEN: usize = 64;

/// Parsed `/bugs` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BugsCommand {
    List { status: Option<BugStatus> },
    Show { id: String },
    Fix { id: String },
    Close { id: String, reason: Option<String> },
    Auto { enabled: bool },
}

impl BugsCommand {
    fn subcommand_name(&self) -> &'static str {
        match self {
            Self::List { .. } => "list",
            Self::Show { .. } => "show",
            Self::Fix { .. } => "fix",
            Self::Close { .. } => "close",
            Self::Auto { .. } => "auto",
        }
    }
}

/// Outcome returned to the command dispatcher after handling `/bugs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BugsCmdOutcome {
    Replied,
    Denied,
    /// Admin triggered `/bugs fix <id>`; caller should hand `prompt` to the fix handoff runner.
    FixStarted {
        bug: Bug,
        prompt: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Read,
    AdminDm,
}

fn valid_bug_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_BUG_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn split_first_word(s: &str) -> (&str, &str) {
    let s = s.trim();
    match s.find(char::is_whitespace) {
        Some(idx) => (&s[..idx], s[idx..].trim()),
        None => (s, ""),
    }
}

/// Pure parser for the argument text following `/bugs`.
pub fn parse_bugs_args(args: &str) -> Result<BugsCommand, String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Ok(BugsCommand::List { status: None });
    }

    let (head_raw, after_head) = split_first_word(trimmed);
    let head = head_raw.to_ascii_lowercase();

    match head.as_str() {
        "list" => {
            let parts: Vec<&str> = after_head.split_whitespace().collect();
            match parts.as_slice() {
                [] => Ok(BugsCommand::List { status: None }),
                [st] if st.eq_ignore_ascii_case("all") => Ok(BugsCommand::List { status: None }),
                [st] => BugStatus::from_str(st)
                    .map(|status| BugsCommand::List {
                        status: Some(status),
                    })
                    .map_err(|_| {
                        format!(
                            "Unknown status `{st}` (expected open|fixing|fixed|wontfix|needs_human|all)."
                        )
                    }),
                _ => Err("Too many arguments for `list`.".to_string()),
            }
        }
        "show" => {
            let parts: Vec<&str> = after_head.split_whitespace().collect();
            match parts.as_slice() {
                [id] if valid_bug_id(id) => Ok(BugsCommand::Show {
                    id: (*id).to_string(),
                }),
                [id] => Err(format!("Invalid bug id: {id}")),
                _ => Err("Usage: /bugs show <id>".to_string()),
            }
        }
        "fix" => {
            let parts: Vec<&str> = after_head.split_whitespace().collect();
            match parts.as_slice() {
                [id] if valid_bug_id(id) => Ok(BugsCommand::Fix {
                    id: (*id).to_string(),
                }),
                [id] => Err(format!("Invalid bug id: {id}")),
                _ => Err("Usage: /bugs fix <id>".to_string()),
            }
        }
        "close" => {
            if after_head.is_empty() {
                return Err("Usage: /bugs close <id> [reason]".to_string());
            }
            let (id, reason_raw) = split_first_word(after_head);
            if !valid_bug_id(id) {
                return Err(format!("Invalid bug id: {id}"));
            }
            let reason = (!reason_raw.is_empty()).then(|| reason_raw.to_string());
            Ok(BugsCommand::Close {
                id: id.to_string(),
                reason,
            })
        }
        "auto" => {
            let parts: Vec<&str> = after_head.split_whitespace().collect();
            match parts.as_slice() {
                [v] if v.eq_ignore_ascii_case("on") => Ok(BugsCommand::Auto { enabled: true }),
                [v] if v.eq_ignore_ascii_case("off") => Ok(BugsCommand::Auto { enabled: false }),
                _ => Err("Usage: /bugs auto <on|off>".to_string()),
            }
        }
        other => Err(format!("Unknown subcommand: {other}")),
    }
}

fn require_scope(
    hub: &TelegramHub,
    principal: &TgPrincipal,
    subcommand: &str,
    scope: Scope,
) -> bool {
    let ok = match scope {
        Scope::Read => !is_notify_chat(hub, principal.chat_id),
        Scope::AdminDm => {
            principal.level >= AdminLevel::Admin
                && principal.chat_id > 0
                && principal.chat_id == principal.user_id
        }
    };
    if !ok {
        let reason = match scope {
            Scope::Read => "notify chat forbidden",
            Scope::AdminDm => "admin + private chat required",
        };
        hub.core.audit.denied(
            "tg.denied",
            principal.audit_actor(),
            None,
            json!({
                "command": "bugs",
                "subcommand": subcommand,
                "chat_id": principal.chat_id,
            }),
            reason,
        );
    }
    ok
}

async fn reply(hub: &TelegramHub, principal: &TgPrincipal, reply_to: i64, html: String) {
    for chunk in split_html_preserving_pre(&html, MAX_CHUNK_CHARS) {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                Some(reply_to),
                chunk,
                None,
            )
            .await;
    }
}

fn status_badge(status: BugStatus) -> &'static str {
    match status {
        BugStatus::Open => "🔴",
        BugStatus::Fixing => "🛠️",
        BugStatus::Fixed => "✅",
        BugStatus::Wontfix => "⚪",
        BugStatus::NeedsHuman => "⚠️",
    }
}

fn truncate_preview(s: &str, max_bytes: usize) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &trimmed[..end])
}

/// Formats a bug list as safe Telegram HTML using the caller-provided redacting escaper.
pub fn format_bugs_list_html(
    bugs: &[Bug],
    filter: Option<BugStatus>,
    auto_fix: bool,
    escape: impl Fn(&str) -> String,
) -> String {
    let filter_label = filter.map(BugStatus::as_str).unwrap_or("all");
    let auto_label = if auto_fix { "on" } else { "off" };
    let mut html = format!(
        "🐛 <b>Bugs</b> (filter: <code>{filter_label}</code>, auto-fix: <code>{auto_label}</code>)\n"
    );
    if bugs.is_empty() {
        html.push_str("\n<i>No matching bugs.</i>");
        return html;
    }
    for bug in bugs {
        let gh = bug
            .gh_issue_number
            .map(|n| format!(" #{n}"))
            .unwrap_or_default();
        let triage = match bug.triage {
            Triage::Pending => " [untriaged]",
            Triage::Failed => " [triage failed]",
            Triage::Done | Triage::Skipped => "",
        };
        html.push_str(&format!(
            "\n{} <code>{}</code> [<code>{}</code>/<code>{}</code>] {} (x{}, att:{}){gh}{triage}",
            status_badge(bug.status),
            escape(&bug.id),
            bug.status.as_str(),
            bug.severity.as_str(),
            escape(&bug.title),
            bug.occurrences,
            bug.attempts,
        ));
    }
    html
}

/// Formats a single bug detail card as safe Telegram HTML using the caller-provided redacting
/// escaper.
pub fn format_bug_detail_html(
    bug: &Bug,
    events: &[BugEvent],
    escape: impl Fn(&str) -> String,
) -> String {
    let mut html = format!(
        "{} <b>{}</b>\n\
         <b>ID:</b> <code>{}</code>\n\
         <b>Status:</b> <code>{}</code> | <b>Kind:</b> <code>{}</code> | <b>Severity:</b> <code>{}</code>\n\
         <b>Component:</b> <code>{}</code> | <b>Reporter:</b> <code>{}</code>\n\
         <b>Occurrences:</b> {} | <b>Attempts:</b> {} | <b>GH Sync:</b> <code>{}</code>",
        status_badge(bug.status),
        escape(&bug.title),
        escape(&bug.id),
        bug.status.as_str(),
        bug.kind.as_str(),
        bug.severity.as_str(),
        escape(&bug.component),
        escape(&bug.reporter),
        bug.occurrences,
        bug.attempts,
        bug.gh_sync.as_str(),
    );

    html.push_str(&format!(
        "\n<b>Origin:</b> <code>{}</code> | <b>Triage:</b> <code>{}</code>",
        bug.origin.as_str(),
        bug.triage.as_str(),
    ));
    if let Some(target) = bug.duplicate_of.as_deref() {
        html.push_str(&format!(
            " | <b>Duplicate of:</b> <code>{}</code>",
            escape(target)
        ));
    }
    if let Some(num) = bug.gh_issue_number {
        match bug.gh_issue_url.as_deref() {
            Some(url) => html.push_str(&format!("\n<b>GitHub:</b> #{num} ({})", escape(url))),
            None => html.push_str(&format!("\n<b>GitHub:</b> #{num}")),
        }
    }
    if let Some(reason) = bug.closed_reason.as_deref() {
        html.push_str(&format!("\n<b>Reason:</b> {}", escape(reason)));
    }
    if bug.triage != Triage::Skipped {
        let raw = truncate_preview(
            &format!("{}\n{}", bug.raw_title, bug.raw_detail),
            DETAIL_FIELD_PREVIEW_BYTES,
        );
        html.push_str(&format!(
            "\n\n<b>Raw report:</b>\n<pre>{}</pre>",
            escape(&raw)
        ));
    }
    if !bug.repro.trim().is_empty() {
        let preview = truncate_preview(&bug.repro, DETAIL_FIELD_PREVIEW_BYTES);
        html.push_str(&format!(
            "\n\n<b>Repro:</b>\n<pre>{}</pre>",
            escape(&preview)
        ));
    }
    if !bug.error_excerpt.trim().is_empty() {
        let preview = truncate_preview(&bug.error_excerpt, DETAIL_FIELD_PREVIEW_BYTES);
        html.push_str(&format!(
            "\n\n<b>Error Excerpt:</b>\n<pre>{}</pre>",
            escape(&preview)
        ));
    }
    if !events.is_empty() {
        html.push_str("\n\n<b>Recent events:</b>");
        let start = events.len().saturating_sub(5);
        for ev in &events[start..] {
            html.push_str(&format!(
                "\n• <code>{}</code> by <code>{}</code>: {}",
                escape(&ev.event_type),
                escape(&ev.actor),
                escape(&ev.detail),
            ));
        }
    }
    html
}

/// Handles `/bugs` Telegram commands (`list`, `show`, `fix`, `close`, `auto on|off`).
pub(crate) async fn handle_bugs(
    hub: &Arc<TelegramHub>,
    store: &BugStore,
    config: &RwLock<BugsConfig>,
    coordinator: &AutoFixCoordinator,
    principal: &TgPrincipal,
    reply_to: i64,
    args: &str,
) -> BugsCmdOutcome {
    if !require_scope(hub, principal, "bugs", Scope::Read) {
        return BugsCmdOutcome::Denied;
    }

    let cmd = match parse_bugs_args(args) {
        Ok(cmd) => cmd,
        Err(msg) => {
            reply(
                hub,
                principal,
                reply_to,
                format!("❌ {}\n\n{USAGE}", hub.safe_html(&msg)),
            )
            .await;
            return BugsCmdOutcome::Replied;
        }
    };

    let sub = cmd.subcommand_name();
    let actor_label = format!("tg:{}", principal.user_id);

    match cmd {
        BugsCommand::List { status } => {
            let auto_fix = config.read().map(|c| c.auto_fix).unwrap_or(false);
            let filter = BugListFilter {
                status,
                limit: Some(LIST_LIMIT),
                ..BugListFilter::default()
            };
            match store.list(filter) {
                Ok(bugs) => {
                    hub.core.audit.ok(
                        "tg.bugs.list",
                        principal.audit_actor(),
                        None,
                        json!({
                            "filter": status.map(BugStatus::as_str),
                            "count": bugs.len(),
                        }),
                    );
                    let html = format_bugs_list_html(&bugs, status, auto_fix, |s| hub.safe_html(s));
                    reply(hub, principal, reply_to, html).await;
                }
                Err(err) => {
                    reply(
                        hub,
                        principal,
                        reply_to,
                        format!(
                            "❌ Failed to list bugs: {}",
                            hub.safe_html(&format!("{err:#}"))
                        ),
                    )
                    .await;
                }
            }
            BugsCmdOutcome::Replied
        }

        BugsCommand::Show { id } => {
            match store.get(&id) {
                Ok(Some(bug)) => {
                    let events = store.events_for(&bug.id).unwrap_or_default();
                    hub.core.audit.ok(
                        "tg.bugs.show",
                        principal.audit_actor(),
                        Some(bug.id.clone()),
                        json!({ "status": bug.status.as_str() }),
                    );
                    let html = format_bug_detail_html(&bug, &events, |s| hub.safe_html(s));
                    reply(hub, principal, reply_to, html).await;
                }
                Ok(None) => {
                    reply(
                        hub,
                        principal,
                        reply_to,
                        format!("❌ Unknown bug: <code>{}</code>", hub.safe_html(&id)),
                    )
                    .await;
                }
                Err(err) => {
                    reply(
                        hub,
                        principal,
                        reply_to,
                        format!(
                            "❌ Failed to read bug: {}",
                            hub.safe_html(&format!("{err:#}"))
                        ),
                    )
                    .await;
                }
            }
            BugsCmdOutcome::Replied
        }

        BugsCommand::Fix { id } => {
            if !require_scope(hub, principal, sub, Scope::AdminDm) {
                return BugsCmdOutcome::Denied;
            }
            let cfg_snapshot = config.read().map(|c| c.clone()).unwrap_or_default();
            let now = now_unix();
            match coordinator.start_fix_attempt(
                store,
                &id,
                &cfg_snapshot,
                None,
                &actor_label,
                true,
                now,
            ) {
                Ok((bug, prompt)) => {
                    hub.core.audit.ok(
                        "tg.bugs.fix",
                        principal.audit_actor(),
                        Some(bug.id.clone()),
                        json!({ "attempts": bug.attempts }),
                    );
                    let html = format!(
                        "🛠️ Started fix attempt #{} for <code>{}</code>: {}",
                        bug.attempts,
                        hub.safe_html(&bug.id),
                        hub.safe_html(&bug.title),
                    );
                    reply(hub, principal, reply_to, html).await;
                    BugsCmdOutcome::FixStarted {
                        bug,
                        prompt: prompt.text,
                    }
                }
                Err(err) => {
                    reply(
                        hub,
                        principal,
                        reply_to,
                        format!(
                            "❌ Could not start fix for <code>{}</code>: {}",
                            hub.safe_html(&id),
                            hub.safe_html(&format!("{err:#}")),
                        ),
                    )
                    .await;
                    BugsCmdOutcome::Replied
                }
            }
        }

        BugsCommand::Close { id, reason } => {
            if !require_scope(hub, principal, sub, Scope::AdminDm) {
                return BugsCmdOutcome::Denied;
            }
            let close_reason = reason.as_deref().unwrap_or("closed by admin");
            match store.set_status(
                &id,
                BugStatus::Wontfix,
                &actor_label,
                Some(close_reason),
                now_unix(),
            ) {
                Ok(Some(bug)) => {
                    hub.core.audit.ok(
                        "tg.bugs.close",
                        principal.audit_actor(),
                        Some(bug.id.clone()),
                        json!({ "status": bug.status.as_str() }),
                    );
                    let html = format!(
                        "⚪ Closed bug <code>{}</code> as <code>{}</code>.",
                        hub.safe_html(&bug.id),
                        bug.status.as_str(),
                    );
                    reply(hub, principal, reply_to, html).await;
                }
                Ok(None) => {
                    reply(
                        hub,
                        principal,
                        reply_to,
                        format!("❌ Unknown bug: <code>{}</code>", hub.safe_html(&id)),
                    )
                    .await;
                }
                Err(err) => {
                    reply(
                        hub,
                        principal,
                        reply_to,
                        format!(
                            "❌ Failed to close bug <code>{}</code>: {}",
                            hub.safe_html(&id),
                            hub.safe_html(&format!("{err:#}")),
                        ),
                    )
                    .await;
                }
            }
            BugsCmdOutcome::Replied
        }

        BugsCommand::Auto { enabled } => {
            if !require_scope(hub, principal, sub, Scope::AdminDm) {
                return BugsCmdOutcome::Denied;
            }
            let updated = {
                match config.write() {
                    Ok(mut guard) => {
                        let prev = guard.auto_fix;
                        guard.auto_fix = enabled;
                        Some(prev)
                    }
                    Err(_) => None,
                }
            };
            let Some(previous) = updated else {
                reply(
                    hub,
                    principal,
                    reply_to,
                    "❌ Failed to update auto-fix setting (lock poisoned).".to_string(),
                )
                .await;
                return BugsCmdOutcome::Replied;
            };
            hub.core.audit.ok(
                "tg.bugs.auto",
                principal.audit_actor(),
                None,
                json!({ "previous": previous, "auto_fix": enabled }),
            );
            let state = if enabled { "on" } else { "off" };
            let html = format!("✅ Automatic bug-fix loop: <code>{state}</code>.");
            reply(hub, principal, reply_to, html).await;
            BugsCmdOutcome::Replied
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bugs::{BugKind, BugOrigin, GhSync, Severity};
    use crate::telegram::render::safe_html;

    #[test]
    fn parses_all_valid_subcommands() {
        assert_eq!(parse_bugs_args(""), Ok(BugsCommand::List { status: None }));
        assert_eq!(
            parse_bugs_args("list"),
            Ok(BugsCommand::List { status: None })
        );
        assert_eq!(
            parse_bugs_args("list all"),
            Ok(BugsCommand::List { status: None })
        );
        assert_eq!(
            parse_bugs_args("list open"),
            Ok(BugsCommand::List {
                status: Some(BugStatus::Open)
            })
        );
        assert_eq!(
            parse_bugs_args("list needs_human"),
            Ok(BugsCommand::List {
                status: Some(BugStatus::NeedsHuman)
            })
        );
        assert_eq!(
            parse_bugs_args("show   bug_abc123"),
            Ok(BugsCommand::Show {
                id: "bug_abc123".into()
            })
        );
        assert_eq!(
            parse_bugs_args("fix bug_abc123"),
            Ok(BugsCommand::Fix {
                id: "bug_abc123".into()
            })
        );
        assert_eq!(
            parse_bugs_args("close bug_abc123"),
            Ok(BugsCommand::Close {
                id: "bug_abc123".into(),
                reason: None,
            })
        );
        assert_eq!(
            parse_bugs_args("close   bug_abc123   duplicate of #42"),
            Ok(BugsCommand::Close {
                id: "bug_abc123".into(),
                reason: Some("duplicate of #42".into()),
            })
        );
        assert_eq!(
            parse_bugs_args("auto on"),
            Ok(BugsCommand::Auto { enabled: true })
        );
        assert_eq!(
            parse_bugs_args("auto OFF"),
            Ok(BugsCommand::Auto { enabled: false })
        );
    }

    #[test]
    fn rejects_invalid_arguments_and_unsafe_ids() {
        for bad in [
            "unknown",
            "list bogus",
            "list open extra",
            "show",
            "show ../etc",
            "show bug_1 extra",
            "fix",
            "fix bug/1",
            "close",
            "close ../bad reason",
            "auto",
            "auto yes",
            "auto on extra",
        ] {
            assert!(parse_bugs_args(bad).is_err(), "expected error for `{bad}`");
        }
    }

    #[test]
    fn formatters_redact_secrets_and_escape_html() {
        let bug = Bug {
            id: "bug_a1b2c3".into(),
            fingerprint: "0123456789abcdef".into(),
            kind: BugKind::Bug,
            severity: Severity::High,
            status: BugStatus::Open,
            title: "<script>alert(1)</script> token=mht_secret999999999".into(),
            component: "telegram/render".into(),
            repro: "Use ghp_githubsecret1234567890 & <b>bold</b>".into(),
            error_excerpt: "Bearer topsecret_val <tag>".into(),
            reporter: "main-agent".into(),
            occurrences: 3,
            attempts: 1,
            last_attempt_at: Some(1000),
            last_seen_at: 2000,
            gh_sync: GhSync::Done,
            gh_issue_number: Some(17),
            gh_issue_url: Some("https://github.com/efe/mini_harness/issues/17".into()),
            fix_handoff_id: None,
            closed_reason: None,
            created_at: 900,
            updated_at: 2000,
            origin: BugOrigin::Agent,
            triage: Triage::Failed,
            triage_attempts: 3,
            duplicate_of: None,
            raw_title: "raw <title>".into(),
            raw_detail: "token=mht_secret999999999".into(),
        };
        let events = vec![BugEvent {
            id: 1,
            bug_id: bug.id.clone(),
            event_type: "reported".into(),
            actor: "main-agent".into(),
            detail: "kind=bug <ok>".into(),
            created_at: 900,
        }];

        let list_html = format_bugs_list_html(&[bug.clone()], None, false, |s| safe_html(s, None));
        assert!(!list_html.contains("<script>"));
        assert!(!list_html.contains("mht_secret"));
        assert!(list_html.contains("&lt;script&gt;"));
        assert!(list_html.contains("#17"));

        let detail_html = format_bug_detail_html(&bug, &events, |s| safe_html(s, None));
        assert!(!detail_html.contains("<script>"));
        assert!(!detail_html.contains("mht_secret"));
        assert!(!detail_html.contains("ghp_githubsecret"));
        assert!(!detail_html.contains("topsecret_val"));
        assert!(detail_html.contains("&lt;script&gt;"));
        assert!(detail_html.contains("&amp; &lt;b&gt;bold&lt;/b&gt;"));
    }
}
