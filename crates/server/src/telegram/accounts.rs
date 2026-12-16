//! `/accounts` Telegram command: read-only `list` / `check` / `usage`, plus `add`, `enable`,
//! `disable`, `tag` and `remove` behind a step-up confirmation. `add` starts the account's
//! login process, hands the login link to the admin, and collects the pasted code from a later
//! chat message (never forwarded to the agent).
//!
//! Every `harness_agent::accounts` call lives in the ASSUMED API section near the bottom of this
//! file, so it is easy to fix once that module lands.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use harness_agent::accounts::{
    AccountBackend, AccountStore, check, format_account_usage_text, login_plan, usage_report,
};
use harness_agent::backends::selection::{remote_account_families, telegram_account_family};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;

use crate::fleet::store_util::now_unix;
use crate::telegram::TelegramHub;
use crate::telegram::auth::TgPrincipal;
use crate::telegram::dispatch::post_step_up_confirm;
use crate::telegram::interact::PendingAction;
use crate::telegram::types::Message;

/// How long a `/accounts add` login may wait for its code.
const LOGIN_TTL: Duration = Duration::from_secs(600);
/// How long to wait for the login process to print its link.
const LOGIN_URL_WAIT: Duration = Duration::from_secs(8);
/// How long to wait for the login process to exit after the code was written.
const LOGIN_EXIT_WAIT: Duration = Duration::from_secs(20);
const MAX_NAME_LEN: usize = 64;
const MAX_TAGS: usize = 16;
/// Login output scanned for a link is capped to this window.
const OUTPUT_WINDOW_MAX: usize = 16 * 1024;
const OUTPUT_WINDOW_KEEP: usize = 4 * 1024;

fn local_device_login_error(backend: AccountBackend) -> String {
    let label = backend.label();
    format!(
        "{label} accounts require local device login. Run `mini_harness account add <name> --backend {label}` with the local CLI"
    )
}

fn remote_account_families_error() -> String {
    let families = remote_account_families();
    let labels: Vec<&'static str> = families.iter().map(|b| b.label()).collect();
    match labels.as_slice() {
        [] => "no backends support remote account login".to_string(),
        [only] => format!("backend must be {only}"),
        [first, second] => format!("backend must be {first} or {second}"),
        [init @ .., last] => format!("backend must be {}, or {last}", init.join(", ")),
    }
}

fn usage_text_html() -> &'static str {
    static USAGE: LazyLock<String> = LazyLock::new(|| {
        let families = remote_account_families()
            .into_iter()
            .map(AccountBackend::label)
            .collect::<Vec<_>>()
            .join("|");
        format!(
            "Usage: <code>/accounts [list]</code>\n\
            <code>/accounts check [name]</code>\n\
            <code>/accounts usage [name]</code>\n\
            <code>/accounts add &lt;name&gt; &lt;{families}&gt; [tags...]</code> (private chat only)\n\
            <code>/accounts enable|disable|remove &lt;name&gt;</code>\n\
            <code>/accounts tag &lt;name&gt; &lt;tags...&gt;</code>\n\
            <code>/accounts priority &lt;name&gt; &lt;0-9999&gt;</code> (lower runs first)"
        )
    });
    USAGE.as_str()
}

/// A mutation of the account store. Held behind a step-up confirmation as
/// `PendingAction::Account`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountAction {
    Add {
        name: String,
        backend: AccountBackend,
        tags: Vec<String>,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    Tag {
        name: String,
        tags: Vec<String>,
    },
    Remove {
        name: String,
    },
    Priority {
        name: String,
        priority: i32,
    },
}

/// Parsed `/accounts` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccountsCommand {
    List,
    Check(Option<String>),
    Usage(Option<String>),
    /// Needs step-up confirmation before it runs.
    Mutate(AccountAction),
}

/// Key of a pending login: `(chat_id, user_id)`.
type LoginKey = (i64, i64);

/// One `/accounts add` login process waiting for its code.
pub(crate) struct PendingLogin {
    child: Child,
    stdin: ChildStdin,
    account_name: String,
    expires_at: Instant,
    id: u64,
}

#[derive(Default)]
struct LoginTable {
    next_id: u64,
    logins: HashMap<LoginKey, PendingLogin>,
}

/// At most one active login per `(chat_id, user_id)`. Replaced and expired logins are killed.
#[derive(Default)]
pub(crate) struct PendingLogins {
    table: Mutex<LoginTable>,
}

impl PendingLogins {
    /// Stores a login for `key`, killing any login it replaces, and schedules its expiry.
    pub(crate) fn insert(
        self: &Arc<Self>,
        key: LoginKey,
        child: Child,
        stdin: ChildStdin,
        account_name: String,
    ) {
        let id = {
            let mut table = self.table.lock().expect("pending logins lock poisoned");
            table.next_id += 1;
            let id = table.next_id;
            let login = PendingLogin {
                child,
                stdin,
                account_name,
                expires_at: Instant::now() + LOGIN_TTL,
                id,
            };
            if let Some(mut replaced) = table.logins.insert(key, login) {
                kill(&mut replaced.child);
            }
            id
        };
        let this = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(LOGIN_TTL).await;
            this.expire(key, id);
        });
    }

    /// Removes and kills the login for `key` only if it is still generation `id`.
    fn expire(&self, key: LoginKey, id: u64) {
        let mut table = self.table.lock().expect("pending logins lock poisoned");
        if table.logins.get(&key).is_some_and(|login| login.id == id)
            && let Some(mut login) = table.logins.remove(&key)
        {
            kill(&mut login.child);
        }
    }

    /// Takes the login for `key` out of the table. An expired login is killed and dropped instead.
    pub(crate) fn take_active(&self, key: LoginKey, now: Instant) -> Option<PendingLogin> {
        let mut table = self.table.lock().expect("pending logins lock poisoned");
        let mut login = table.logins.remove(&key)?;
        if login.expires_at <= now {
            kill(&mut login.child);
            return None;
        }
        Some(login)
    }
}

fn kill(child: &mut Child) {
    let _ = child.start_kill();
}

// ---------------------------------------------------------------- parsing (pure)

/// Returns `true` when `/accounts <args>` names a group-safe read-only subcommand (`list` or `usage`).
pub(crate) fn is_group_readonly_subcommand(args: &str) -> bool {
    let sub = args.split_whitespace().next().unwrap_or("");
    sub.is_empty() || sub.eq_ignore_ascii_case("list") || sub.eq_ignore_ascii_case("usage")
}

/// Parses `/accounts` arguments. `is_private` is `chat_id > 0`; only `list` and `usage` are
/// allowed outside private DMs (`check`, `add`, `enable`, `disable`, `tag`, `priority`, `remove`
/// are DM-only). Errors are plain text (the caller adds the usage text).
pub(crate) fn parse_accounts_args(args: &str, is_private: bool) -> Result<AccountsCommand, String> {
    let words: Vec<&str> = args.split_whitespace().collect();
    let (sub, rest): (String, &[&str]) = match words.split_first() {
        Some((first, rest)) => (first.to_ascii_lowercase(), rest),
        None => ("list".to_string(), &[]),
    };
    let name_of = |raw: &&str| valid_word(raw, MAX_NAME_LEN, "account name");
    match (sub.as_str(), rest) {
        ("list", []) => Ok(AccountsCommand::List),
        ("usage", []) => Ok(AccountsCommand::Usage(None)),
        ("usage", [name]) => Ok(AccountsCommand::Usage(Some(name_of(name)?))),
        ("check" | "add" | "enable" | "disable" | "remove" | "tag" | "priority", _)
            if !is_private =>
        {
            Err(format!(
                "{sub} is only available in a private chat with the bot."
            ))
        }
        ("check", []) => Ok(AccountsCommand::Check(None)),
        ("check", [name]) => Ok(AccountsCommand::Check(Some(name_of(name)?))),
        ("add", [name, backend, tags @ ..]) => {
            let name = name_of(name)?;
            let backend = backend_from_word(backend).ok_or_else(remote_account_families_error)?;
            if backend.requires_local_device_login() {
                return Err(local_device_login_error(backend));
            }
            let tags = valid_tags(tags)?;
            Ok(AccountsCommand::Mutate(AccountAction::Add {
                name,
                backend,
                tags,
            }))
        }
        ("enable", [name]) => Ok(AccountsCommand::Mutate(AccountAction::Enable {
            name: name_of(name)?,
        })),
        ("disable", [name]) => Ok(AccountsCommand::Mutate(AccountAction::Disable {
            name: name_of(name)?,
        })),
        ("remove", [name]) => Ok(AccountsCommand::Mutate(AccountAction::Remove {
            name: name_of(name)?,
        })),
        ("tag", [name, tags @ ..]) if !tags.is_empty() => {
            Ok(AccountsCommand::Mutate(AccountAction::Tag {
                name: name_of(name)?,
                tags: valid_tags(tags)?,
            }))
        }
        ("priority", [name, n]) => {
            let name = name_of(name)?;
            let priority = n
                .parse::<i32>()
                .map_err(|_| "priority must be an integer".to_string())?;
            harness_agent::accounts::validate_priority(priority).map_err(|e| scrub_err(&e))?;
            Ok(AccountsCommand::Mutate(AccountAction::Priority {
                name,
                priority,
            }))
        }
        _ => Err("unrecognised /accounts command".to_string()),
    }
}

fn valid_word(raw: &str, max: usize, what: &str) -> Result<String, String> {
    let ok = !raw.is_empty()
        && raw.len() <= max
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if ok {
        Ok(raw.to_string())
    } else {
        Err(format!(
            "invalid {what} (letters, digits, '-', '_', '.'; up to {max} characters)"
        ))
    }
}

fn valid_tags(raw: &[&str]) -> Result<Vec<String>, String> {
    if raw.len() > MAX_TAGS {
        return Err(format!("at most {MAX_TAGS} tags"));
    }
    raw.iter()
        .map(|tag| valid_word(tag, MAX_NAME_LEN, "tag"))
        .collect()
}

fn tags_label(tags: &[String]) -> String {
    if tags.is_empty() {
        "none".to_string()
    } else {
        tags.join(", ")
    }
}

/// Human-readable summary of a pending mutation (shown in the confirmation prompt).
fn describe_action(action: &AccountAction) -> String {
    match action {
        AccountAction::Add {
            name,
            backend,
            tags,
        } => format!(
            "Add account `{name}` ({}), tags: {}. It starts disabled and needs a login.",
            backend_label(backend),
            tags_label(tags)
        ),
        AccountAction::Enable { name } => format!("Enable account `{name}`."),
        AccountAction::Disable { name } => format!("Disable account `{name}`."),
        AccountAction::Tag { name, tags } => {
            format!("Set tags of `{name}` to: {}.", tags_label(tags))
        }
        AccountAction::Remove { name } => format!("Remove account `{name}`."),
        AccountAction::Priority { name, priority } => {
            format!("Set priority of `{name}` to {priority} (lower runs first).")
        }
    }
}

/// Audit event name for a priority change.
const PRIORITY_AUDIT_EVENT: &str = "tg.account.priority";

// ---------------------------------------------------------------- login links (pure)

/// The first allowlisted login link for `backend` in `text`, if any.
pub(crate) fn find_login_url(backend: AccountBackend, text: &str) -> Option<String> {
    const SCHEME: &str = "https://";
    let lower = text.to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find(SCHEME) {
        let start = from + pos;
        // Must not be the tail of a longer word such as "xhttps://".
        if text[..start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        {
            from = start + SCHEME.len();
            continue;
        }
        let rest = &text[start..];
        let end = rest
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | '`' | '|'
                    )
            })
            .unwrap_or(rest.len());
        // Skip the whole candidate, so a URL nested inside a rejected one is never picked up.
        from = start + end.max(SCHEME.len());
        let candidate = rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if allowed_login_url(backend, candidate) {
            return Some(candidate.to_string());
        }
    }
    None
}

/// `https` only, exact host from `backend`'s `remote_login_hosts`, no userinfo, no port, no
/// lookalike suffixes.
pub(crate) fn allowed_login_url(backend: AccountBackend, candidate: &str) -> bool {
    let Some(rest) = candidate.strip_prefix("https://") else {
        return false;
    };
    if candidate
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.contains(['@', ':', '\\', '%']) {
        return false;
    }
    harness_agent::accounts::family_for(backend)
        .spec()
        .remote_login_hosts
        .iter()
        .any(|host| authority.eq_ignore_ascii_case(host))
}

/// Scans accumulated login output for a link. Only text followed by whitespace is considered,
/// so a link split across two reads is never cut short.
fn scan_output_window(backend: AccountBackend, window: &str) -> Option<String> {
    let end = window.rfind(char::is_whitespace)?;
    find_login_url(backend, &window[..end])
}

/// Reads output chunks until an allowlisted login link appears or the channel closes.
async fn wait_for_login_url(
    backend: AccountBackend,
    rx: &mut mpsc::UnboundedReceiver<String>,
) -> Option<String> {
    let mut window = String::new();
    while let Some(chunk) = rx.recv().await {
        window.push_str(&chunk);
        if let Some(url) = scan_output_window(backend, &window) {
            return Some(url);
        }
        if window.len() > OUTPUT_WINDOW_MAX {
            let mut start = window.len() - OUTPUT_WINDOW_KEEP;
            while !window.is_char_boundary(start) {
                start += 1;
            }
            window.drain(..start);
        }
    }
    None
}

/// Forwards everything a pipe produces until EOF. Keeps reading after the receiver is gone, so
/// the child never blocks on a full pipe or hits SIGPIPE.
async fn drain_output<R>(mut reader: R, tx: mpsc::UnboundedSender<String>)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = [0u8; 2048];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
            }
        }
    }
}

// ---------------------------------------------------------------- formatting (pure)

/// One account as shown by `/accounts list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountRow {
    pub(crate) name: String,
    pub(crate) backend: String,
    pub(crate) enabled: bool,
    pub(crate) tags: Vec<String>,
    pub(crate) cooldown_until: Option<u64>,
    pub(crate) priority: i32,
}

/// One account's result from `/accounts check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckRow {
    pub(crate) name: String,
    pub(crate) ok: bool,
    pub(crate) message: String,
}

pub(crate) fn format_account_list(rows: &[AccountRow], now: u64) -> String {
    if rows.is_empty() {
        return "No accounts configured.".to_string();
    }
    let mut out = format!("Accounts ({}):\n", rows.len());
    let mut sorted: Vec<&AccountRow> = rows.iter().collect();
    sorted.sort_by(|a, b| (a.priority, &a.name).cmp(&(b.priority, &b.name)));
    for row in sorted {
        let state = if row.enabled { "enabled" } else { "disabled" };
        let cooldown = match row.cooldown_until {
            Some(until) if until > now => format!("cooldown {}s", until - now),
            _ => "ready".to_string(),
        };
        out.push_str(&format!(
            "- {} [{}] priority {}, {state}, tags: {}, {cooldown}\n",
            row.name,
            row.backend,
            row.priority,
            tags_label(&row.tags)
        ));
    }
    out
}

pub(crate) fn format_check(rows: &[CheckRow]) -> String {
    if rows.is_empty() {
        return "No accounts configured.".to_string();
    }
    let mut out = String::new();
    for row in rows {
        if row.ok {
            out.push_str(&format!("{}: OK\n", row.name));
        } else {
            let first: String = row
                .message
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect();
            if first.is_empty() {
                out.push_str(&format!("{}: FAILED\n", row.name));
            } else {
                out.push_str(&format!("{}: FAILED - {first}\n", row.name));
            }
        }
    }
    out
}

/// Removes ANSI escape sequences and control characters (keeps newlines and tabs).
fn strip_ansi(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                // CSI sequence: parameters, then a final byte in '@'..='~'.
                for n in chars.by_ref() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            } else {
                chars.next();
            }
        } else if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

// ---------------------------------------------------------------- Telegram handlers

/// `/accounts ...`: list, check and usage run directly; mutations go through step-up confirmation.
pub(crate) async fn handle_accounts(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: i64,
    args: &str,
) {
    let is_dm = principal.chat_id > 0 && principal.chat_id == principal.user_id;
    if !is_dm && !(principal.static_admin && is_group_readonly_subcommand(args)) {
        hub.core.audit.denied(
            "tg.denied",
            principal.audit_actor(),
            None,
            json!({ "command": "accounts", "chat_id": principal.chat_id }),
            "admin + private chat required",
        );
        return;
    }
    if is_dm && principal.level < crate::fleet::tokens::AdminLevel::Admin {
        hub.core.audit.denied(
            "tg.denied",
            principal.audit_actor(),
            None,
            json!({ "command": "accounts", "chat_id": principal.chat_id }),
            "admin role required",
        );
        return;
    }
    let cmd = match parse_accounts_args(args, is_dm) {
        Ok(cmd) => cmd,
        Err(msg) => {
            let html = format!("❌ {}\n{}", hub.safe_html(&msg), usage_text_html());
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to),
                    html,
                    None,
                )
                .await;
            return;
        }
    };
    match cmd {
        AccountsCommand::List => {
            reply_text(hub, principal, reply_to, list_text()).await;
        }
        AccountsCommand::Check(name) => {
            let result = check_text(name.as_deref()).await;
            reply_text(hub, principal, reply_to, result).await;
        }
        AccountsCommand::Usage(name) => match usage_text(name.as_deref()).await {
            Ok(text) => {
                // Same table as the CLI, shown in a <pre> block so the columns line up.
                let html = format!("<pre>{}</pre>", hub.safe_html(&text));
                let _ = hub
                    .send_rendered(
                        principal.chat_id,
                        principal.thread_id,
                        Some(reply_to),
                        &html,
                        true,
                        true,
                        "accounts.txt",
                    )
                    .await;
            }
            Err(err) => reply_text(hub, principal, reply_to, Err(err)).await,
        },
        AccountsCommand::Mutate(action) => {
            let summary = describe_action(&action);
            let html = format!(
                "⚠️ <b>Confirm Account Change (60s)</b>\n{}",
                hub.safe_html(&summary)
            );
            post_step_up_confirm(
                hub,
                principal,
                Some(reply_to),
                PendingAction::Account(action),
                summary,
                html,
            )
            .await;
        }
    }
}

async fn reply_text(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: i64,
    result: Result<String, String>,
) {
    match result {
        Ok(text) => {
            let _ = hub
                .send_rendered(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to),
                    &harness_core::fleet::redact::redact_secrets(&text),
                    false,
                    true,
                    "accounts.txt",
                )
                .await;
        }
        Err(err) => {
            let html = format!(
                "❌ {}",
                hub.safe_html(&harness_core::fleet::redact::redact_secrets(&err))
            );
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to),
                    html,
                    None,
                )
                .await;
        }
    }
}

/// Runs a confirmed account mutation and returns a plain-text status (the caller HTML-escapes it).
/// Every mutation is audited under `tg.account.*`.
pub(crate) async fn execute_account_action(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    action: AccountAction,
) -> String {
    if principal.chat_id <= 0
        || principal.chat_id != principal.user_id
        || principal.level < crate::fleet::tokens::AdminLevel::Admin
    {
        hub.core.audit.denied(
            "tg.denied",
            principal.audit_actor(),
            None,
            json!({ "command": "accounts", "stage": "execute", "chat_id": principal.chat_id }),
            "admin + private chat required",
        );
        return "Account mutations are only available in a private Admin chat.".to_string();
    }
    match action {
        AccountAction::Add {
            name,
            backend,
            tags,
        } => add_account(hub, principal, name, backend, tags).await,
        AccountAction::Enable { name } => set_enabled_action(hub, principal, &name, true),
        AccountAction::Disable { name } => set_enabled_action(hub, principal, &name, false),
        AccountAction::Tag { name, tags } => {
            let result = open_store()
                .and_then(|store| store_set_tags(&store, &name, &tags).map_err(|e| scrub_err(&e)));
            match result {
                Ok(()) => {
                    hub.core.audit.ok(
                        "tg.account.tag",
                        principal.audit_actor(),
                        Some(name.clone()),
                        json!({ "tags": tags }),
                    );
                    format!("Tags of `{name}` set to: {}.", tags_label(&tags))
                }
                Err(err) => {
                    hub.core.audit.denied(
                        "tg.account.tag",
                        principal.audit_actor(),
                        Some(name.clone()),
                        json!({ "tags": tags }),
                        "tag update failed",
                    );
                    format!("Could not tag `{name}`: {err}")
                }
            }
        }
        AccountAction::Priority { name, priority } => {
            let result = open_store().and_then(|store| {
                store_set_priority(&store, &name, priority).map_err(|e| scrub_err(&e))
            });
            match result {
                Ok(()) => {
                    hub.core.audit.ok(
                        PRIORITY_AUDIT_EVENT,
                        principal.audit_actor(),
                        Some(name.clone()),
                        json!({ "priority": priority }),
                    );
                    format!("Priority of `{name}` set to {priority}.")
                }
                Err(err) => {
                    hub.core.audit.denied(
                        PRIORITY_AUDIT_EVENT,
                        principal.audit_actor(),
                        Some(name.clone()),
                        json!({ "priority": priority }),
                        "priority update failed",
                    );
                    format!("Could not set priority of `{name}`: {err}")
                }
            }
        }
        AccountAction::Remove { name } => {
            let result = open_store()
                .and_then(|store| store_remove(&store, &name).map_err(|e| scrub_err(&e)));
            match result {
                Ok(()) => {
                    hub.core.audit.ok(
                        "tg.account.remove",
                        principal.audit_actor(),
                        Some(name.clone()),
                        json!({}),
                    );
                    format!("Removed account `{name}`.")
                }
                Err(err) => {
                    hub.core.audit.denied(
                        "tg.account.remove",
                        principal.audit_actor(),
                        Some(name.clone()),
                        json!({}),
                        "remove failed",
                    );
                    format!("Could not remove `{name}`: {err}")
                }
            }
        }
    }
}

fn set_enabled_action(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    name: &str,
    enabled: bool,
) -> String {
    let event = if enabled {
        "tg.account.enable"
    } else {
        "tg.account.disable"
    };
    let result = open_store()
        .and_then(|store| store_set_enabled(&store, name, enabled).map_err(|e| scrub_err(&e)));
    match result {
        Ok(()) => {
            hub.core.audit.ok(
                event,
                principal.audit_actor(),
                Some(name.to_string()),
                json!({}),
            );
            let word = if enabled { "enabled" } else { "disabled" };
            format!("Account `{name}` {word}.")
        }
        Err(err) => {
            hub.core.audit.denied(
                event,
                principal.audit_actor(),
                Some(name.to_string()),
                json!({}),
                "store update failed",
            );
            format!("Could not update `{name}`: {err}")
        }
    }
}

/// `add`: creates the account (disabled), starts its login process and returns the login link.
/// The process stays in `hub.pending_logins` until its code arrives or the login expires.
async fn add_account(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    name: String,
    backend: AccountBackend,
    tags: Vec<String>,
) -> String {
    if principal.chat_id <= 0 {
        return "Adding accounts is only available in a private chat with the bot.".to_string();
    }
    let plan = match prepare_add(hub, principal, &name, &backend, &tags).await {
        Ok(plan) => plan,
        Err(msg) => return msg,
    };

    let mut cmd = Command::new(&plan.program);
    cmd.args(&plan.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for key in &plan.env_remove {
        cmd.env_remove(key);
    }
    for (key, value) in &plan.env_set {
        cmd.env(key, value);
    }
    let Ok(mut child) = cmd.spawn() else {
        return account_left_behind(&name, "its login could not be started");
    };
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        kill(&mut child);
        return account_left_behind(&name, "its login could not be started");
    };

    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(drain_output::<ChildStdout>(stdout, tx.clone()));
    tokio::spawn(drain_output::<ChildStderr>(stderr, tx));
    let url = tokio::time::timeout(LOGIN_URL_WAIT, wait_for_login_url(backend, &mut rx))
        .await
        .ok()
        .flatten();
    let Some(url) = url else {
        kill(&mut child);
        drop(stdin);
        return account_left_behind(&name, "no login link came from the login process");
    };

    hub.pending_logins.insert(
        (principal.chat_id, principal.user_id),
        child,
        stdin,
        name.clone(),
    );
    hub.core.audit.ok(
        "tg.account.login_started",
        principal.audit_actor(),
        Some(name.clone()),
        json!({}),
    );
    format!(
        "Open this link to log in `{name}`:\n{url}\nThen reply here with the code only. Your code message is deleted automatically. The login expires in 10 minutes."
    )
}

/// Status for an add whose account was already created but whose login did not start. The
/// account exists now, so a plain re-add would fail: the user must remove it first.
fn account_left_behind(name: &str, reason: &str) -> String {
    format!(
        "Account `{name}` was added disabled, but {reason}, so the login was cancelled. Run `/accounts remove {name}` first, then `/accounts add` again."
    )
}

/// Creates the disabled account and builds its login command. The store is held across the
/// awaited `login_command`; `AccountStore` is assumed `Send + Sync` (see the ASSUMED section).
async fn prepare_add(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    name: &str,
    backend: &AccountBackend,
    tags: &[String],
) -> Result<harness_agent::accounts::LaunchPlan, String> {
    if backend.requires_local_device_login() {
        return Err(local_device_login_error(*backend));
    }
    let store = match open_store() {
        Ok(store) => store,
        Err(err) => {
            hub.core.audit.denied(
                "tg.account.add",
                principal.audit_actor(),
                Some(name.to_string()),
                json!({}),
                "account store unavailable",
            );
            return Err(format!("Account store unavailable: {err}"));
        }
    };
    if let Err(err) = store_add(&store, name, backend.clone(), tags) {
        hub.core.audit.denied(
            "tg.account.add",
            principal.audit_actor(),
            Some(name.to_string()),
            json!({ "backend": backend_label(backend) }),
            "add failed",
        );
        return Err(format!("Could not add `{name}`: {}", scrub_err(&err)));
    }
    hub.core.audit.ok(
        "tg.account.add",
        principal.audit_actor(),
        Some(name.to_string()),
        json!({ "backend": backend_label(backend), "tags": tags }),
    );
    login_command(&store, name).await.map_err(|err| {
        account_left_behind(
            name,
            &format!("its login could not be prepared ({})", scrub_err(&err)),
        )
    })
}

/// Pasted-code interception. Returns `true` when `msg` was consumed as a login code (so it must
/// never reach the agent). Plain text only; `/commands` and empty messages are never codes.
pub(crate) async fn try_feed_login_code(
    hub: &Arc<TelegramHub>,
    msg: &Message,
    principal: &TgPrincipal,
) -> bool {
    let Some(text) = msg.text.as_deref() else {
        return false;
    };
    let code = text.trim();
    if code.is_empty() || code.starts_with('/') {
        return false;
    }
    let key = (msg.chat.id, principal.user_id);
    let Some(mut login) = hub.pending_logins.take_active(key, Instant::now()) else {
        return false;
    };

    let mut line = String::with_capacity(code.len() + 1);
    line.push_str(code);
    line.push('\n');
    let wrote =
        login.stdin.write_all(line.as_bytes()).await.is_ok() && login.stdin.flush().await.is_ok();
    drop(line);

    // The waiting, cleanup and notification run in their own task: the update loop is sequential.
    let hub = Arc::clone(hub);
    let principal = principal.clone();
    let (chat_id, message_id) = (msg.chat.id, msg.message_id);
    tokio::spawn(async move {
        finish_login(&hub, &principal, chat_id, message_id, login, wrote).await;
    });
    true
}

async fn finish_login(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    chat_id: i64,
    message_id: i64,
    login: PendingLogin,
    wrote: bool,
) {
    if let Some(client) = hub.client() {
        // Best effort: the chat may not allow deletion. The code is never echoed either way.
        let _ = client.delete_message(chat_id, message_id).await;
    }
    let PendingLogin {
        mut child,
        stdin,
        account_name: name,
        ..
    } = login;
    drop(stdin);

    let text = if !wrote {
        kill(&mut child);
        login_failed(&name, "stopped before it read the code")
    } else {
        let waited = tokio::time::timeout(LOGIN_EXIT_WAIT, child.wait()).await;
        match waited {
            Ok(Ok(status)) if status.success() => activate_after_login(hub, principal, &name).await,
            Ok(_) => login_failed(&name, "did not complete"),
            Err(_) => {
                kill(&mut child);
                login_failed(&name, "timed out")
            }
        }
    };
    let _ = hub
        .send_html(
            chat_id,
            principal.thread_id,
            None,
            hub.safe_html(&text),
            None,
        )
        .await;
}

/// Status for a login that did not finish. The account was created by `add`, so re-running `add`
/// would fail: the user must remove it first.
fn login_failed(name: &str, reason: &str) -> String {
    format!(
        "The login for `{name}` {reason}. The account stays disabled; run `/accounts remove {name}` first, then `/accounts add` again."
    )
}

/// After a successful login: checks the account and enables it. The store is held across the
/// awaited `check_rows`; `AccountStore` is assumed `Send + Sync` (see the ASSUMED section).
async fn activate_after_login(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    name: &str,
) -> String {
    let store = match open_store() {
        Ok(store) => store,
        Err(err) => return format!("Login finished, but the account store is unavailable: {err}"),
    };
    let passed = check_rows(&store, Some(name))
        .await
        .is_ok_and(|rows| rows.iter().any(|row| row.name == name && row.ok));
    if !passed {
        hub.core.audit.denied(
            "tg.account.enable",
            principal.audit_actor(),
            Some(name.to_string()),
            json!({ "source": "login" }),
            "account check failed after login",
        );
        return format!(
            "Login finished for `{name}`, but the account check failed. It stays disabled; run `/accounts remove {name}` first, then `/accounts add` again."
        );
    }
    match store_set_enabled(&store, name, true) {
        Ok(()) => {
            hub.core.audit.ok(
                "tg.account.enable",
                principal.audit_actor(),
                Some(name.to_string()),
                json!({ "source": "login" }),
            );
            format!("Account `{name}` is logged in and enabled.")
        }
        Err(err) => {
            hub.core.audit.denied(
                "tg.account.enable",
                principal.audit_actor(),
                Some(name.to_string()),
                json!({ "source": "login" }),
                "enable after login failed",
            );
            format!(
                "Login finished for `{name}`, but enabling it failed ({}). The account stays disabled; run `/accounts remove {name}` first, then `/accounts add` again.",
                scrub_err(&err)
            )
        }
    }
}

// ---------------------------------------------------------------- read-only views

fn list_text() -> Result<String, String> {
    let store = open_store()?;
    let rows = store_list(&store).map_err(|e| scrub_err(&e))?;
    Ok(format_account_list(&rows, now_unix()))
}

async fn check_text(name: Option<&str>) -> Result<String, String> {
    let store = open_store()?;
    let rows = check_rows(&store, name).await.map_err(|e| scrub_err(&e))?;
    Ok(format_check(&rows))
}

/// Plain-text quota table shared with `harness-agent`'s CLI formatter. Secrets are redacted.
async fn usage_text(name: Option<&str>) -> Result<String, String> {
    let store = open_store()?;
    let mut rows = usage_report(&store, name)
        .await
        .map_err(|e| scrub_err(&e))?;
    if rows.is_empty() {
        return Ok("No usage data.".to_string());
    }
    for row in &mut rows {
        row.native = row.native.as_deref().map(strip_ansi);
    }
    let text = format_account_usage_text(&rows, now_unix(), false);
    Ok(harness_core::fleet::redact::redact_secrets(&text))
}

fn scrub_err(err: &anyhow::Error) -> String {
    harness_core::fleet::redact::redact_secrets(&format!("{err:#}"))
}

/// Opens the default account store. The error text is redacted.
fn open_store() -> Result<AccountStore, String> {
    AccountStore::open_default().map_err(|e| scrub_err(&e))
}

// ================================================================================================
// ASSUMED harness_agent::accounts API
//
// `harness_agent::accounts` did not exist when this module was written. Every call into it is in
// this section. Known from existing callers (crates/harness-agent/src/acp/mod.rs, oneshot.rs):
//   AccountStore::open_default() -> anyhow::Result<AccountStore>
//   harness_agent::backends::selection::{remote_account_families, telegram_account_family}
//   AccountBackend::requires_local_device_login(self) -> bool
//   LaunchPlan { program, args, label_program, label_args, env_set, env_remove }
// Assumed (fix here if the real API differs):
//   AccountBackend: Clone + Debug + PartialEq + Eq
//   store.add(&str, AccountBackend, &[String]) -> anyhow::Result<()>   (account starts disabled)
//   store.set_enabled(&str, bool) -> anyhow::Result<()>
//   store.set_tags(&str, &[String]) -> anyhow::Result<()>              (replaces the tag set)
//   store.remove(&str) -> anyhow::Result<()>
//   store.list() -> anyhow::Result<Vec<A>>, A has pub name: String, backend: AccountBackend,
//       enabled: bool, tags: Vec<String>, cooldown_until: Option<u64> (unix seconds)
//   login_plan(&AccountStore, &str) -> anyhow::Result<LaunchPlan>      (async, like launch_plan)
//   check(&AccountStore, Option<&str>).await -> anyhow::Result<Vec<C>>, C has pub name: String,
//       ok: bool, message: String
//   AccountStore: Send + Sync (held across awaits in the check, login and usage paths)
// ================================================================================================

fn backend_from_word(word: &str) -> Option<AccountBackend> {
    telegram_account_family(word)
}

fn backend_label(backend: &AccountBackend) -> &'static str {
    backend.label()
}

fn store_add(
    store: &AccountStore,
    name: &str,
    backend: AccountBackend,
    tags: &[String],
) -> anyhow::Result<()> {
    let tag_set: std::collections::BTreeSet<String> = tags.iter().cloned().collect();
    store.add(name, backend, tag_set).map(|_| ())
}

fn store_set_enabled(store: &AccountStore, name: &str, enabled: bool) -> anyhow::Result<()> {
    store.set_enabled(name, enabled)
}

fn store_set_tags(store: &AccountStore, name: &str, tags: &[String]) -> anyhow::Result<()> {
    let tag_set: std::collections::BTreeSet<String> = tags.iter().cloned().collect();
    store.set_tags(name, tag_set)
}

fn store_set_priority(store: &AccountStore, name: &str, priority: i32) -> anyhow::Result<()> {
    store.set_priority(name, priority)
}

fn store_remove(store: &AccountStore, name: &str) -> anyhow::Result<()> {
    store.remove(name)
}

fn store_list(store: &AccountStore) -> anyhow::Result<Vec<AccountRow>> {
    Ok(store
        .summaries()?
        .into_iter()
        .map(|a| AccountRow {
            name: a.name,
            backend: backend_label(&a.backend).to_string(),
            enabled: a.enabled,
            tags: a.tags.into_iter().collect(),
            cooldown_until: a.cooldown_until,
            priority: a.priority,
        })
        .collect())
}

async fn login_command(
    store: &AccountStore,
    name: &str,
) -> anyhow::Result<harness_agent::accounts::LaunchPlan> {
    let account = store
        .get(name)?
        .ok_or_else(|| anyhow::anyhow!("unknown account `{name}`"))?;
    login_plan(store, &account).await
}

async fn check_rows(store: &AccountStore, name: Option<&str>) -> anyhow::Result<Vec<CheckRow>> {
    let targets = match name {
        Some(n) => vec![
            store
                .get(n)?
                .ok_or_else(|| anyhow::anyhow!("unknown account `{n}`"))?,
        ],
        None => store.list()?,
    };
    let mut rows = Vec::with_capacity(targets.len());
    for account in targets {
        let rep = check(store, &account).await?;
        rows.push(CheckRow {
            name: account.name,
            ok: rep.logged_in,
            message: rep.detail,
        });
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(args: &str) -> Result<AccountsCommand, String> {
        parse_accounts_args(args, true)
    }

    #[test]
    fn parses_mutations_into_account_actions() {
        assert_eq!(
            cmd("enable work"),
            Ok(AccountsCommand::Mutate(AccountAction::Enable {
                name: "work".to_string()
            }))
        );
        assert_eq!(
            cmd("disable work"),
            Ok(AccountsCommand::Mutate(AccountAction::Disable {
                name: "work".to_string()
            }))
        );
        assert_eq!(
            cmd("remove work"),
            Ok(AccountsCommand::Mutate(AccountAction::Remove {
                name: "work".to_string()
            }))
        );
        assert_eq!(
            cmd("tag work alpha beta"),
            Ok(AccountsCommand::Mutate(AccountAction::Tag {
                name: "work".to_string(),
                tags: vec!["alpha".to_string(), "beta".to_string()],
            }))
        );
        match cmd("add work claude alpha") {
            Ok(AccountsCommand::Mutate(AccountAction::Add { name, tags, .. })) => {
                assert_eq!(name, "work");
                assert_eq!(tags, vec!["alpha".to_string()]);
            }
            other => panic!("unexpected parse: {other:?}"),
        }
    }

    #[test]
    fn parses_read_only_forms_and_rejects_bad_input() {
        assert_eq!(cmd(""), Ok(AccountsCommand::List));
        assert_eq!(cmd("list"), Ok(AccountsCommand::List));
        assert_eq!(cmd("check"), Ok(AccountsCommand::Check(None)));
        assert_eq!(
            cmd("usage work"),
            Ok(AccountsCommand::Usage(Some("work".to_string())))
        );
        assert!(cmd("add work gemini").is_err(), "unknown backend");
        assert!(cmd("add work").is_err(), "missing backend");
        assert!(cmd("tag work").is_err(), "tag needs at least one tag");
        assert!(cmd("enable").is_err(), "enable needs a name");
        assert!(cmd("enable ../etc").is_err(), "name must be a plain word");
        assert!(cmd("bogus").is_err());
    }

    #[test]
    fn chatgpt_add_requires_local_device_login() {
        for backend in ["chatgpt", "codex", "codex-acp", "CoDeX"] {
            assert_eq!(backend_from_word(backend), Some(AccountBackend::Chatgpt));
            let err = cmd(&format!("add work {backend}")).unwrap_err();
            assert!(err.contains("require local device login"), "{err}");
            assert!(err.contains("--backend chatgpt"), "{err}");
        }
    }

    #[test]
    fn backend_catalog_drives_telegram_account_families_and_messages() {
        for word in [
            "claude",
            "CLAUDE",
            "agy",
            "AgY",
            "chatgpt",
            "codex",
            "codex-acp",
            "CoDeX-ACP",
            "gemini",
            "opencode",
            "custom",
            "",
        ] {
            assert_eq!(
                backend_from_word(word),
                telegram_account_family(word),
                "{word:?}"
            );
        }

        let remote = remote_account_families();
        let expected_pipe = remote
            .iter()
            .map(|b| b.label())
            .collect::<Vec<_>>()
            .join("|");
        assert_eq!(expected_pipe, "claude|agy");
        assert!(
            usage_text_html().contains(&format!("&lt;{expected_pipe}&gt;")),
            "{}",
            usage_text_html()
        );
        assert_eq!(
            usage_text_html(),
            "Usage: <code>/accounts [list]</code>\n\
            <code>/accounts check [name]</code>\n\
            <code>/accounts usage [name]</code>\n\
            <code>/accounts add &lt;name&gt; &lt;claude|agy&gt; [tags...]</code> (private chat only)\n\
            <code>/accounts enable|disable|remove &lt;name&gt;</code>\n\
            <code>/accounts tag &lt;name&gt; &lt;tags...&gt;</code>\n\
            <code>/accounts priority &lt;name&gt; &lt;0-9999&gt;</code> (lower runs first)"
        );

        assert_eq!(
            cmd("add work gemini").unwrap_err(),
            "backend must be claude or agy"
        );
        assert_eq!(
            remote_account_families_error(),
            "backend must be claude or agy"
        );
        assert_eq!(
            local_device_login_error(AccountBackend::Chatgpt),
            "chatgpt accounts require local device login. Run `mini_harness account add <name> --backend chatgpt` with the local CLI"
        );

        for backend in [
            AccountBackend::Claude,
            AccountBackend::Agy,
            AccountBackend::Chatgpt,
        ] {
            if backend.requires_local_device_login() {
                let err = cmd(&format!("add work {}", backend.label())).unwrap_err();
                assert!(err.contains("require local device login"), "{err}");
                assert!(
                    err.contains(&format!("--backend {}", backend.label())),
                    "{err}"
                );
            } else {
                assert!(remote.contains(&backend), "{}", backend.label());
            }
        }
    }

    #[test]
    fn existing_chatgpt_account_can_be_listed_and_updated() {
        let dir = tempfile::tempdir().unwrap();
        let store = AccountStore::open(dir.path().join("accounts"));
        store
            .add("work", AccountBackend::Chatgpt, Default::default())
            .unwrap();

        store_set_priority(&store, "work", 25).unwrap();
        store_set_enabled(&store, "work", true).unwrap();
        let rows = store_list(&store).unwrap();
        assert!(format_account_list(&rows, 0).contains("work [chatgpt] priority 25, enabled"));

        store_set_enabled(&store, "work", false).unwrap();
        let rows = store_list(&store).unwrap();
        assert!(format_account_list(&rows, 0).contains("work [chatgpt] priority 25, disabled"));
    }

    #[test]
    fn only_list_and_usage_are_allowed_outside_private_chat() {
        assert_eq!(parse_accounts_args("", false), Ok(AccountsCommand::List));
        assert_eq!(
            parse_accounts_args("list", false),
            Ok(AccountsCommand::List)
        );
        assert_eq!(
            parse_accounts_args("usage", false),
            Ok(AccountsCommand::Usage(None))
        );
        assert_eq!(
            parse_accounts_args("usage work", false),
            Ok(AccountsCommand::Usage(Some("work".to_string())))
        );
        for dm_only in [
            "add work claude",
            "remove work",
            "enable work",
            "disable work",
            "tag work alpha",
            "priority work 10",
            "check",
            "check work",
        ] {
            assert!(parse_accounts_args(dm_only, false).is_err(), "{dm_only}");
            assert!(parse_accounts_args(dm_only, true).is_ok(), "{dm_only}");
        }
    }

    #[test]
    fn login_url_allowlist_accepts_exact_hosts_only() {
        for (backend, good) in [
            (
                AccountBackend::Claude,
                "https://claude.ai/oauth/authorize?code=true",
            ),
            (
                AccountBackend::Claude,
                "https://console.anthropic.com/login",
            ),
            (
                AccountBackend::Agy,
                "https://accounts.google.com/o/oauth2/auth?x=1",
            ),
        ] {
            assert!(allowed_login_url(backend, good), "{backend:?}: {good}");
        }
        for backend in [
            AccountBackend::Claude,
            AccountBackend::Agy,
            AccountBackend::Chatgpt,
        ] {
            for bad in [
                "http://claude.ai/login",
                "https://claude.ai.evil.com/login",
                "https://evil-claude.ai/",
                "https://claude.ai@evil.com/",
                "https://user@console.anthropic.com/",
                "https://evil.com/?https://claude.ai",
                "https://claude.ai:8443/",
                "https://accounts.google.com.attacker.net/",
                "https://claude.ai\\@evil.com",
                "HTTPS://claude.ai/",
                "https://claude.ai%2e.evil.com/",
            ] {
                assert!(!allowed_login_url(backend, bad), "{backend:?}: {bad}");
            }
        }
    }

    #[test]
    fn allowed_login_url_is_scoped_per_family() {
        assert!(allowed_login_url(
            AccountBackend::Claude,
            "https://claude.ai/login"
        ));
        assert!(allowed_login_url(
            AccountBackend::Claude,
            "https://console.anthropic.com/oauth"
        ));
        assert!(!allowed_login_url(
            AccountBackend::Claude,
            "https://accounts.google.com/o/oauth2/auth"
        ));

        assert!(allowed_login_url(
            AccountBackend::Agy,
            "https://accounts.google.com/o/oauth2/auth"
        ));
        assert!(!allowed_login_url(
            AccountBackend::Agy,
            "https://claude.ai/login"
        ));
        assert!(!allowed_login_url(
            AccountBackend::Agy,
            "https://console.anthropic.com/oauth"
        ));

        for url in [
            "https://claude.ai/login",
            "https://console.anthropic.com/oauth",
            "https://accounts.google.com/o/oauth2/auth",
        ] {
            assert!(!allowed_login_url(AccountBackend::Chatgpt, url), "{url}");
        }
    }

    #[test]
    fn find_login_url_extracts_only_allowlisted_links() {
        let text = "Visit: https://claude.ai/oauth/authorize?state=abc. Then paste the code.";
        assert_eq!(
            find_login_url(AccountBackend::Claude, text).as_deref(),
            Some("https://claude.ai/oauth/authorize?state=abc")
        );
        assert_eq!(
            find_login_url(AccountBackend::Claude, "see http://claude.ai/x"),
            None
        );
        assert_eq!(
            find_login_url(AccountBackend::Claude, "https://claude.ai.evil.com/x"),
            None
        );
        assert_eq!(
            find_login_url(
                AccountBackend::Claude,
                "https://evil.com/?https://claude.ai"
            ),
            None
        );
        assert_eq!(find_login_url(AccountBackend::Claude, "no link here"), None);
    }

    #[test]
    fn output_window_waits_for_a_complete_token() {
        // A link still being written (no trailing whitespace yet) is not accepted.
        assert_eq!(
            scan_output_window(AccountBackend::Claude, "https://claude.ai/oauth/aut"),
            None
        );
        assert_eq!(
            scan_output_window(AccountBackend::Claude, "https://claude.ai/oauth/auth?x=1 "),
            Some("https://claude.ai/oauth/auth?x=1".to_string())
        );
    }

    #[test]
    fn usage_output_is_cleaned_of_ansi_and_controls() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m\r ok\n"), "red ok\n");
    }

    #[test]
    fn account_list_formats_state_and_cooldown() {
        let rows = vec![AccountRow {
            name: "work".to_string(),
            backend: "claude".to_string(),
            enabled: false,
            tags: vec![],
            cooldown_until: Some(1_100),
            priority: 100,
        }];
        let text = format_account_list(&rows, 1_000);
        assert!(
            text.contains("work [claude] priority 100, disabled, tags: none, cooldown 100s"),
            "{text}"
        );
    }

    #[test]
    fn account_list_is_sorted_by_priority_then_name() {
        let row = |name: &str, priority: i32| AccountRow {
            name: name.to_string(),
            backend: "claude".to_string(),
            enabled: true,
            tags: vec![],
            cooldown_until: None,
            priority,
        };
        let text = format_account_list(&[row("b", 5), row("z", 1), row("a", 5)], 0);
        let pos = |n: &str| text.find(&format!("- {n} ")).expect(n);
        assert!(pos("z") < pos("a") && pos("a") < pos("b"), "{text}");
    }

    #[test]
    fn parses_priority_and_rejects_bad_values() {
        assert_eq!(
            cmd("priority a 5"),
            Ok(AccountsCommand::Mutate(AccountAction::Priority {
                name: "a".to_string(),
                priority: 5,
            }))
        );
        assert!(cmd("priority a 0").is_ok());
        assert!(cmd("priority a 9999").is_ok());
        for bad in [
            "priority a -1",
            "priority a 10000",
            "priority a x",
            "priority a 1.5",
            "priority a",
            "priority a 1 2",
            "priority ../x 1",
        ] {
            assert!(cmd(bad).is_err(), "{bad}");
        }
        // Mutating `priority` is restricted to private DM chats.
        assert!(parse_accounts_args("priority a 5", false).is_err());
        assert!(parse_accounts_args("priority a 5", true).is_ok());
    }

    #[test]
    fn priority_audit_event_name_is_stable() {
        assert_eq!(PRIORITY_AUDIT_EVENT, "tg.account.priority");
        let text = describe_action(&AccountAction::Priority {
            name: "a".to_string(),
            priority: 7,
        });
        assert!(text.contains("`a`") && text.contains('7'), "{text}");
    }

    #[tokio::test]
    async fn telegram_accounts_enforces_local_device_login_and_private_dm_for_mutations() {
        use crate::admin::agent::AdminAgentConfig;
        use crate::fleet::proto::FleetServerConfig;
        use crate::fleet::server::FleetState;
        use crate::fleet::tokens::AdminLevel;
        use crate::telegram::config::{
            ChatRole, TelegramChatRule, TelegramConfig, TelegramUserRule,
        };

        for raw in ["add oai chatgpt", "add oai codex"] {
            let err = parse_accounts_args(raw, true).unwrap_err();
            assert!(err.contains("require local device login"), "{raw}: {err}");
        }

        let dir = tempfile::tempdir().unwrap();
        let cfg = TelegramConfig {
            enabled: false,
            bot_token: None,
            data_dir: Some(dir.path().to_path_buf()),
            users: vec![TelegramUserRule {
                id: 42,
                name: "alice".to_string(),
            }],
            chats: vec![TelegramChatRule {
                id: 42,
                thread_id: None,
                role: ChatRole::Admin,
                users: Vec::new(),
                events: Vec::new(),
                approvals: true,
            }],
            ..TelegramConfig::default()
        };
        let core = Arc::new(FleetState::new(FleetServerConfig::default(), None)).admin_core();
        let hub = TelegramHub::spawn(cfg, core, AdminAgentConfig::default(), None).unwrap();
        let admin_dm = TgPrincipal {
            user_id: 42,
            user_name: "alice".to_string(),
            chat_id: 42,
            thread_id: None,
            level: AdminLevel::Admin,
            toolset: harness_core::tools::Toolset::Admin,
            static_admin: true,
        };

        let prep_err = prepare_add(&hub, &admin_dm, "oai", &AccountBackend::Chatgpt, &[])
            .await
            .unwrap_err();
        assert!(
            prep_err.contains("require local device login"),
            "{prep_err}"
        );
        assert!(prep_err.contains("--backend chatgpt"), "{prep_err}");

        let add_msg = add_account(
            &hub,
            &admin_dm,
            "oai".to_string(),
            AccountBackend::Chatgpt,
            Vec::new(),
        )
        .await;
        assert!(add_msg.contains("require local device login"), "{add_msg}");
        assert!(add_msg.contains("--backend chatgpt"), "{add_msg}");

        for mutation in [
            "add work claude",
            "add oai chatgpt",
            "enable work",
            "disable work",
            "remove work",
            "tag work alpha",
            "priority work 10",
        ] {
            let err = parse_accounts_args(mutation, false).unwrap_err();
            assert!(
                err.contains("only available in a private chat"),
                "{mutation}: {err}"
            );
        }

        // URL rejection checks that hold both before and after per-family LOGIN_HOSTS (D1).
        for backend in [
            AccountBackend::Claude,
            AccountBackend::Agy,
            AccountBackend::Chatgpt,
        ] {
            for bad_url in [
                "http://claude.ai/login",
                "https://user@claude.ai/login",
                "https://claude.ai@evil.com/login",
                "https://claude.ai:443/login",
                "https://claude.ai.evil.com/login",
                "https://accounts.google.com.evil.com/login",
                "https://evil-claude.ai/login",
            ] {
                assert!(
                    !allowed_login_url(backend, bad_url),
                    "{backend:?}: {bad_url}"
                );
            }
        }
    }
}
