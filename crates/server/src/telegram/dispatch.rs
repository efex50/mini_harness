//! Command routing, step-up confirmation, callback resolution, and agent streaming for Telegram.

use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_core::fleet::proto::{FleetSteerMode, SteerTaskResult};
use harness_core::fleet::redact::redact_secrets;
use harness_core::permission::PermissionMode;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::admin::agent::{AdminAgent, AdminAgentEvent, ApproveOutcome};
use crate::fleet::server::{
    ApprovalAuthority, CancelAuthority, ExecEvent, ExecRequest, PromptRequest, TaskOwner,
};
use crate::fleet::store_util::now_unix;
use crate::fleet::task_history::TaskQuery;
use crate::fleet::tokens::AdminLevel;
use crate::main_agent::{MainAgentHub, MainApprovalMode, MainEvent};
use crate::project_gate::GateHolder;
use crate::projects::{Project, ProjectPermission};
use crate::provision::Origin;
use crate::telegram::TelegramHub;
use crate::telegram::accounts;
use crate::telegram::acl::CHANNEL_TOKEN_PREFIX;
use crate::telegram::acl_cmd;
use crate::telegram::agent_approvals::{parse_required_level, post_agent_approval_card};
use crate::telegram::agents_cmd;
use crate::telegram::album;
use crate::telegram::auth::TgPrincipal;
use crate::telegram::bugs_cmd::{self, BugsCmdOutcome, BugsCommand};
use crate::telegram::commands::{self, CommandKind, CommandSpec, TelegramCommand};
use crate::telegram::config::TelegramRoute;
use crate::telegram::interact::{
    ExternalTarget, HumanAnswer, InteractionKind, InteractionStore, PendingAction,
    PendingInteraction, STEP_UP_CONFIRM_TTL, TakeOutcome, TakeTextOutcome,
    format_resolved_card_html, now_ms,
};
use crate::telegram::media;
use crate::telegram::project_cmd;
use crate::telegram::project_route;
use crate::telegram::projects_cmd;
use crate::telegram::render::{
    AgentTextJoiner, MAX_CHUNK_CHARS, RenderedOutput, escape_html, redact_for_telegram,
    render_progress_html, render_text, safe_html, split_html_preserving_pre,
};
use crate::telegram::role_cmd;
use crate::telegram::settings_cmd;
use crate::telegram::targets::ChatTarget;
use crate::telegram::types::{BotCommand, CallbackQuery, InlineKeyboardMarkup, Message, Update};
use crate::telegram::update_cmd;
use crate::telegram::user_agent_cmd;
use crate::telegram::user_workspace;
use crate::telegram::yolo_cmd;

const MAX_ASK_REPLY_CHARS: usize = 4000;
const STREAM_EDIT_INTERVAL: Duration = Duration::from_millis(1500);
const TYPING_INTERVAL: Duration = Duration::from_secs(4);
const EXEC_TIMEOUT_MS: u64 = 60_000;
const EXEC_MAX_BYTES: u64 = 64 * 1024;
const RUN_TIMEOUT_SECS: u64 = 600;
/// Longest `/mode` TTL (30 days).
const MODE_MAX_TTL_MINS: u64 = 43_200;
const MODE_USAGE: &str = "<code>/mode main &lt;ask|auto-safe|auto-all|full-auto&gt;</code>\n\
    <code>/mode &lt;project_id&gt; &lt;ask|auto-read|plan|auto-all&gt; [ttl_dakika]</code>";

/// Parsed command or agent prompt extracted from an authorized Telegram [`Message`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedCommand {
    Status,
    Workers {
        group: Option<String>,
    },
    Tasks,
    Agents,
    Task {
        id: String,
    },
    Approvals,
    Token,
    Cancel,
    Mode {
        args: String,
    },
    Accounts {
        args: String,
    },
    Role {
        args: String,
    },
    Settings {
        args: String,
    },
    Update {
        args: String,
    },
    Bugs {
        args: String,
    },
    Project {
        args: String,
    },
    Projects {
        args: String,
    },
    Yolo {
        args: String,
    },
    ChannelToken {
        args: String,
    },
    Chats,
    RevokeChat {
        args: String,
    },
    AllowUser {
        args: String,
    },
    RevokeUser {
        args: String,
    },
    Users,
    UserToken {
        args: String,
    },
    UserAgent {
        args: String,
    },
    Run {
        worker_id: String,
        task: String,
    },
    Exec {
        worker_id: String,
        command: String,
    },
    Ask {
        prompt: String,
    },
    Steer {
        text: String,
    },
    /// Urgent steer (`/steer! <text>` or `/interrupt <text>`): cancels a busy Main Agent turn.
    Interrupt {
        text: String,
    },
    Queue {
        args: String,
    },
    Ignore,
}

impl TelegramCommand for ParsedCommand {
    fn spec(&self) -> Option<&'static CommandSpec> {
        let kind = match self {
            ParsedCommand::Status => CommandKind::Status,
            ParsedCommand::Workers { .. } => CommandKind::Workers,
            ParsedCommand::Tasks => CommandKind::Tasks,
            ParsedCommand::Agents => CommandKind::Agents,
            ParsedCommand::Task { .. } => CommandKind::Task,
            ParsedCommand::Approvals => CommandKind::Approvals,
            ParsedCommand::Token => CommandKind::Token,
            ParsedCommand::Cancel => CommandKind::Cancel,
            ParsedCommand::Steer { .. } => CommandKind::Steer,
            ParsedCommand::Interrupt { .. } => CommandKind::Interrupt,
            ParsedCommand::Queue { .. } => CommandKind::Queue,
            ParsedCommand::Mode { .. } => CommandKind::Mode,
            ParsedCommand::Accounts { .. } => CommandKind::Accounts,
            ParsedCommand::Role { .. } => CommandKind::Role,
            ParsedCommand::Settings { .. } => CommandKind::Settings,
            ParsedCommand::Update { .. } => CommandKind::Update,
            ParsedCommand::Bugs { .. } => CommandKind::Bugs,
            ParsedCommand::Project { .. } => CommandKind::Project,
            ParsedCommand::Projects { .. } => CommandKind::Projects,
            ParsedCommand::Yolo { .. } => CommandKind::Yolo,
            ParsedCommand::ChannelToken { .. } => CommandKind::ChannelToken,
            ParsedCommand::Chats => CommandKind::Chats,
            ParsedCommand::RevokeChat { .. } => CommandKind::RevokeChat,
            ParsedCommand::AllowUser { .. } => CommandKind::AllowUser,
            ParsedCommand::RevokeUser { .. } => CommandKind::RevokeUser,
            ParsedCommand::Users => CommandKind::Users,
            ParsedCommand::UserToken { .. } => CommandKind::UserToken,
            ParsedCommand::UserAgent { .. } => CommandKind::UserAgent,
            ParsedCommand::Run { .. } => CommandKind::Run,
            ParsedCommand::Exec { .. } => CommandKind::Exec,
            ParsedCommand::Ask { .. } => CommandKind::Ask,
            ParsedCommand::Ignore => return None,
        };
        Some(kind.spec())
    }

    fn menu_commands() -> Vec<BotCommand> {
        commands::menu_commands()
    }

    fn all_specs() -> &'static [CommandSpec] {
        commands::all_specs()
    }
}

/// Byte ranges of `@<bot_username>` mentions (ASCII case-insensitive, whole word only).
fn mention_ranges(text: &str, bot_username: &str) -> Vec<std::ops::Range<usize>> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = Vec::new();
    if bot_username.is_empty() {
        return out;
    }
    for (start, _) in text.match_indices('@') {
        let end = start + 1 + bot_username.len();
        // `get` is `None` out of bounds or inside a multi-byte character.
        if !text
            .get(start + 1..end)
            .is_some_and(|name| name.eq_ignore_ascii_case(bot_username))
        {
            continue;
        }
        let before = text[..start].chars().next_back();
        if before.is_some_and(|c| is_word(c) || matches!(c, '@' | '.' | '-')) {
            continue;
        }
        let mut after = text[end..].chars();
        match after.next() {
            Some(c) if is_word(c) || c == '@' => continue,
            // `@bot.com` is a domain, `@bot.` ends a sentence.
            Some('.') if after.next().is_some_and(is_word) => continue,
            _ => {}
        }
        out.push(start..end);
    }
    out
}

/// `text` without mentions of this bot, trimmed.
pub fn strip_bot_mention(text: &str, bot_username: Option<&str>) -> String {
    let mut out = text.to_string();
    if let Some(bn) = bot_username {
        // Back to front so earlier ranges stay valid.
        for range in mention_ranges(text, bn).into_iter().rev() {
            let mut end = range.end;
            // Do not leave a double space behind.
            let space_before = out[..range.start]
                .chars()
                .next_back()
                .is_none_or(|c| c == ' ');
            if space_before && out[end..].starts_with(' ') {
                end += 1;
            }
            out.replace_range(range.start..end, "");
        }
    }
    out.trim().to_string()
}

/// Whether a message is meant for the bot. Always true in private chats. In groups it takes a
/// mention, a reply to one of the bot's messages or a command not aimed at another bot.
/// This only ever filters: it grants nothing.
pub fn is_addressed_to_bot(msg: &Message, bot_id: Option<i64>, bot_username: Option<&str>) -> bool {
    if msg.chat.id > 0 {
        return true;
    }
    let raw = msg
        .text
        .as_deref()
        .or(msg.caption.as_deref())
        .unwrap_or("")
        .trim();
    if let Some(after_slash) = raw.strip_prefix('/') {
        let head = after_slash.split_whitespace().next().unwrap_or("");
        return match head.split_once('@') {
            Some((_, target)) => bot_username.is_some_and(|bn| bn.eq_ignore_ascii_case(target)),
            None => !head.is_empty(),
        };
    }
    let reply_to_bot = msg
        .reply_to_message
        .as_deref()
        .and_then(|replied| replied.from.as_ref())
        .is_some_and(|u| bot_id == Some(u.id));
    reply_to_bot || bot_username.is_some_and(|bn| !mention_ranges(raw, bn).is_empty())
}

/// Lowest level that may run `cmd`; mirrors the Admin API's role table.
fn required_level(cmd: &ParsedCommand) -> AdminLevel {
    match cmd {
        ParsedCommand::Ignore
        | ParsedCommand::Status
        | ParsedCommand::Workers { .. }
        | ParsedCommand::Tasks
        | ParsedCommand::Agents
        | ParsedCommand::Task { .. }
        | ParsedCommand::Token
        | ParsedCommand::Projects { .. } => AdminLevel::Viewer,
        ParsedCommand::Mode { args } if args.is_empty() => AdminLevel::Viewer,
        ParsedCommand::Ask { .. }
        | ParsedCommand::Cancel
        | ParsedCommand::Steer { .. }
        | ParsedCommand::Interrupt { .. }
        | ParsedCommand::Queue { .. } => AdminLevel::Operator,
        ParsedCommand::Bugs { args } => match bugs_cmd::parse_bugs_args(args) {
            Ok(BugsCommand::Fix { .. } | BugsCommand::Close { .. } | BugsCommand::Auto { .. }) => {
                AdminLevel::Admin
            }
            Ok(BugsCommand::List { .. } | BugsCommand::Show { .. }) => AdminLevel::Operator,
            Err(_) => {
                let head = args
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(head.as_str(), "fix" | "close" | "auto") {
                    AdminLevel::Admin
                } else {
                    AdminLevel::Operator
                }
            }
        },
        _ => AdminLevel::Admin,
    }
}

/// Checks whether `principal` may execute `cmd`, allowing `principal.static_admin` in
/// authorized non-Notify groups to reach group-safe ACL and read-only `/accounts` commands.
fn command_allowed(cmd: &ParsedCommand, principal: &TgPrincipal) -> bool {
    let is_dm = principal.chat_id > 0 && principal.chat_id == principal.user_id;
    match cmd {
        ParsedCommand::AllowUser { .. }
        | ParsedCommand::RevokeUser { .. }
        | ParsedCommand::Users => principal.static_admin,
        ParsedCommand::Accounts { args } => {
            if is_dm {
                principal.level >= AdminLevel::Admin
            } else {
                principal.static_admin && accounts::is_group_readonly_subcommand(args)
            }
        }
        ParsedCommand::Bugs { .. } => {
            principal.static_admin || principal.level >= required_level(cmd)
        }
        _ => principal.level >= required_level(cmd),
    }
}

/// Parses an inbound message according to DM vs group routing rules.
///
/// In groups (`chat.id < 0`), privacy mode stays ON: only `/cmd` (optionally `/cmd@botname`),
/// `@botname` mentions, and replies to bot messages are processed.
pub fn parse_message_command(
    msg: &Message,
    bot_username: Option<&str>,
    bot_id: Option<i64>,
) -> ParsedCommand {
    let has_media = media::has_media(msg);
    let has_own_media = media::has_own_media(msg);
    let raw = msg
        .text
        .as_deref()
        .or(msg.caption.as_deref().filter(|_| has_own_media))
        .unwrap_or("")
        .trim();
    if raw.is_empty() && !has_media {
        return ParsedCommand::Ignore;
    }

    let is_group = msg.chat.id < 0;
    let reply_to_bot = msg.reply_to_message.as_deref().is_some_and(|replied| {
        replied.from.as_ref().is_some_and(|u| {
            bot_id.is_some_and(|bid| u.id == bid)
                || (u.is_bot
                    && bot_username.is_some_and(|bn| {
                        u.username
                            .as_deref()
                            .is_some_and(|un| un.eq_ignore_ascii_case(bn))
                    }))
        })
    });

    // A media caption may only prompt the agent, never run a command.
    if has_media && raw.is_empty() {
        return if !is_group || reply_to_bot {
            ParsedCommand::Ask {
                prompt: String::new(),
            }
        } else {
            ParsedCommand::Ignore
        };
    }

    if let Some(after_slash) = raw
        .strip_prefix('/')
        .filter(|rest| !has_own_media || rest.starts_with("ask"))
    {
        // Telegram command names cannot contain `!`, so `/steer! <text>` never reaches the
        // command table: recognise it from the raw text.
        if let Some(head) = after_slash.get(..6)
            && head.eq_ignore_ascii_case("steer!")
        {
            return ParsedCommand::Interrupt {
                text: after_slash[6..].trim().to_string(),
            };
        }
        let mut split = after_slash.splitn(2, char::is_whitespace);
        let head = split.next().unwrap_or("");
        let rest = split.next().unwrap_or("").trim();

        let (cmd, target_bot) = match head.split_once('@') {
            Some((c, b)) => (c.to_ascii_lowercase(), Some(b)),
            None => (head.to_ascii_lowercase(), None),
        };
        if let Some(target) = target_bot
            && let Some(bn) = bot_username
            && !target.eq_ignore_ascii_case(bn)
        {
            return ParsedCommand::Ignore;
        }
        return match commands::lookup_command(&cmd) {
            Some(CommandKind::Status) => ParsedCommand::Status,
            Some(CommandKind::Workers) => ParsedCommand::Workers {
                group: (!rest.is_empty()).then(|| rest.to_string()),
            },
            Some(CommandKind::Tasks) => ParsedCommand::Tasks,
            Some(CommandKind::Agents) => ParsedCommand::Agents,
            Some(CommandKind::Task) => ParsedCommand::Task {
                id: rest.to_string(),
            },
            Some(CommandKind::Approvals) => ParsedCommand::Approvals,
            Some(CommandKind::Token) => ParsedCommand::Token,
            Some(CommandKind::Cancel) => ParsedCommand::Cancel,
            Some(CommandKind::Steer) => ParsedCommand::Steer {
                text: rest.trim().to_string(),
            },
            Some(CommandKind::Interrupt) => ParsedCommand::Interrupt {
                text: rest.trim().to_string(),
            },
            Some(CommandKind::Queue) => ParsedCommand::Queue {
                args: rest.trim().to_string(),
            },
            Some(CommandKind::Mode) => ParsedCommand::Mode {
                args: rest.trim().to_string(),
            },
            Some(CommandKind::Accounts) => ParsedCommand::Accounts {
                args: rest.trim().to_string(),
            },
            Some(CommandKind::Role) => ParsedCommand::Role {
                args: rest.trim().to_string(),
            },
            Some(CommandKind::Settings) => ParsedCommand::Settings {
                args: rest.trim().to_string(),
            },
            Some(CommandKind::Update) => ParsedCommand::Update {
                args: rest.trim().to_string(),
            },
            Some(CommandKind::Bugs) => ParsedCommand::Bugs {
                args: rest.trim().to_string(),
            },
            Some(CommandKind::Project) => ParsedCommand::Project {
                args: rest.trim().to_string(),
            },
            Some(CommandKind::Projects) => ParsedCommand::Projects {
                args: rest.trim().to_string(),
            },
            Some(CommandKind::Yolo) => ParsedCommand::Yolo {
                args: rest.trim().to_string(),
            },
            Some(CommandKind::ChannelToken) => ParsedCommand::ChannelToken {
                args: rest.to_string(),
            },
            Some(CommandKind::Chats) => ParsedCommand::Chats,
            Some(CommandKind::RevokeChat) => ParsedCommand::RevokeChat {
                args: rest.to_string(),
            },
            Some(CommandKind::AllowUser) => ParsedCommand::AllowUser {
                args: rest.to_string(),
            },
            Some(CommandKind::RevokeUser) => ParsedCommand::RevokeUser {
                args: rest.to_string(),
            },
            Some(CommandKind::Users) => ParsedCommand::Users,
            Some(CommandKind::UserToken) => ParsedCommand::UserToken {
                args: rest.to_string(),
            },
            Some(CommandKind::UserAgent) => ParsedCommand::UserAgent {
                args: rest.to_string(),
            },
            Some(CommandKind::Run) => {
                let mut parts = rest.splitn(2, char::is_whitespace);
                let worker_id = parts.next().unwrap_or("").trim().to_string();
                let task = parts.next().unwrap_or("").trim().to_string();
                ParsedCommand::Run { worker_id, task }
            }
            Some(CommandKind::Exec) => {
                let mut parts = rest.splitn(2, char::is_whitespace);
                let worker_id = parts.next().unwrap_or("").trim().to_string();
                let command = parts.next().unwrap_or("").trim().to_string();
                ParsedCommand::Exec { worker_id, command }
            }
            Some(CommandKind::Ask) => {
                if rest.is_empty() && !has_media && media::quoted_text_block(msg).is_none() {
                    ParsedCommand::Ignore
                } else {
                    ParsedCommand::Ask {
                        prompt: rest.to_string(),
                    }
                }
            }
            Some(
                CommandKind::Auth | CommandKind::Help | CommandKind::Start | CommandKind::Activate,
            )
            | None => ParsedCommand::Ignore,
        };
    }

    if is_group {
        if bot_username.is_some_and(|bn| !mention_ranges(raw, bn).is_empty()) {
            let prompt = strip_bot_mention(raw, bot_username);
            if prompt.is_empty() && !has_media && media::quoted_text_block(msg).is_none() {
                return ParsedCommand::Ignore;
            }
            return ParsedCommand::Ask { prompt };
        }
        if reply_to_bot {
            return ParsedCommand::Ask {
                prompt: raw.to_string(),
            };
        }
        return ParsedCommand::Ignore;
    }

    // Direct message free text -> agent prompt.
    ParsedCommand::Ask {
        prompt: raw.to_string(),
    }
}

/// Dispatches an authorized [`Update`] (message or callback query).
pub async fn handle_authorized_update(
    hub: &Arc<TelegramHub>,
    update: Update,
    principal: TgPrincipal,
) {
    if let Some(cb) = update.callback_query {
        Box::pin(handle_callback_query(hub, cb, principal)).await;
    } else if let Some(msg) = update.message {
        Box::pin(handle_message(hub, msg, principal)).await;
    }
}

/// Heap-allocates a command future. It is built in this frame, not in the caller's: inlined into
/// `handle_message`, the command futures overflow 2 MiB task stacks in debug builds.
#[inline(never)]
fn boxed<F: Future>(make: impl FnOnce() -> F) -> std::pin::Pin<Box<F>> {
    Box::pin(make())
}

async fn handle_message(hub: &Arc<TelegramHub>, msg: Message, principal: TgPrincipal) {
    // A pending `/accounts add` login consumes the next plain-text message as its code, so
    // the code never reaches the agent. Runs after authorization and before command parsing.
    if accounts::try_feed_login_code(hub, &msg, &principal).await {
        return;
    }
    if boxed(|| handle_ask_text_reply(hub, &msg, &principal)).await {
        return;
    }
    let bot_username = hub.bot_username();
    let bot_id = hub.bot_id();
    let mut cmd = parse_message_command(&msg, bot_username.as_deref(), bot_id);
    // A group album sibling admitted by the gate carries no mention of its own.
    if cmd == ParsedCommand::Ignore && msg.chat.id < 0 && album::album_key(&msg).is_some() {
        let caption = msg.caption.as_deref().unwrap_or("").trim();
        if !caption.starts_with('/') {
            cmd = ParsedCommand::Ask {
                prompt: caption.to_string(),
            };
        }
    }
    let reply_to = Some(msg.message_id);

    if user_workspace::is_personal(&principal) {
        boxed(|| handle_personal(hub, msg, principal, cmd)).await;
        return;
    }
    if !command_allowed(&cmd, &principal) {
        hub.core.audit.denied(
            "tg.denied",
            principal.audit_actor(),
            None,
            json!({ "chat_id": principal.chat_id, "message_id": msg.message_id }),
            "insufficient role for this command",
        );
        return;
    }

    match cmd {
        ParsedCommand::Ignore => {}
        ParsedCommand::Accounts { args } => {
            boxed(|| accounts::handle_accounts(hub, &principal, msg.message_id, &args)).await;
        }
        ParsedCommand::Role { args } => {
            boxed(|| role_cmd::handle_role(hub, &principal, msg.message_id, &args)).await;
        }
        ParsedCommand::Settings { args } => {
            boxed(|| settings_cmd::handle_settings(hub, &principal, msg.message_id, &args)).await;
        }
        ParsedCommand::Update { args } => {
            boxed(|| update_cmd::handle_update(hub, &principal, msg.message_id, &args)).await;
        }
        ParsedCommand::Bugs { args } => {
            boxed(|| handle_bugs_command(hub, &principal, msg.message_id, &args)).await;
        }
        ParsedCommand::Project { args } => {
            boxed(|| project_cmd::handle_project(hub, &principal, msg.message_id, &args)).await;
        }
        ParsedCommand::Projects { args } => {
            boxed(|| projects_cmd::handle_projects(hub, &principal, msg.message_id, &args)).await;
        }
        ParsedCommand::Yolo { args } => {
            boxed(|| yolo_cmd::handle_yolo(hub, &principal, msg.message_id, &args)).await;
        }
        ParsedCommand::ChannelToken { args } => {
            boxed(|| acl_cmd::handle_channel_token(hub, &principal, msg.message_id, &args)).await;
        }
        ParsedCommand::Chats => {
            boxed(|| acl_cmd::handle_chats(hub, &principal, msg.message_id)).await;
        }
        ParsedCommand::RevokeChat { args } => {
            boxed(|| acl_cmd::handle_revoke_chat(hub, &principal, msg.message_id, &args)).await;
        }
        ParsedCommand::AllowUser { args } => {
            boxed(|| acl_cmd::handle_allow_user(hub, &principal, &msg, &args)).await;
        }
        ParsedCommand::RevokeUser { args } => {
            boxed(|| acl_cmd::handle_revoke_user(hub, &principal, &msg, &args)).await;
        }
        ParsedCommand::Users => {
            boxed(|| acl_cmd::handle_users(hub, &principal, msg.message_id)).await;
        }
        ParsedCommand::UserToken { args } => {
            boxed(|| acl_cmd::handle_user_token(hub, &principal, msg.message_id, &args)).await;
        }
        ParsedCommand::UserAgent { args } => {
            boxed(|| user_agent_cmd::handle_user_agent(hub, &principal, msg.message_id, &args))
                .await;
        }
        ParsedCommand::Status => {
            let overview = hub.core.overview();
            let workers = hub.core.list_workers();
            let online = workers.iter().filter(|w| w.status == "online").count();
            let pending_enroll = workers.iter().filter(|w| w.status == "pending").count();
            let pending_ap = hub.core.fleet.list_approvals().len();
            let (acp_used, acp_max) = hub.core.fleet.acp_counts();
            let conns = overview
                .get("connections")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let html = format!(
                "📊 <b>Fleet Status</b>\n\
                 • Workers: <b>{online}</b> online / {} total\n\
                 • Pending enrollments: <b>{pending_enroll}</b>\n\
                 • Pending worker approvals: <b>{pending_ap}</b>\n\
                 • Connections: <b>{conns}</b>\n\
                 • ACP slots: <b>{acp_used}/{acp_max}</b>",
                workers.len()
            );
            let _ = hub
                .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
                .await;
        }
        ParsedCommand::Workers { group } => {
            let mut workers = hub.core.list_workers();
            if let Some(ref filter) = group {
                let f = filter.to_ascii_lowercase();
                workers.retain(|w| {
                    w.id.to_ascii_lowercase().contains(&f)
                        || w.tags.iter().any(|t| t.to_ascii_lowercase().contains(&f))
                });
            }
            if workers.is_empty() {
                let msg_text = match group {
                    Some(g) => format!("No workers matched <code>{}</code>.", hub.safe_html(&g)),
                    None => "No workers registered.".to_string(),
                };
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        msg_text,
                        None,
                    )
                    .await;
                return;
            }
            let mut lines = Vec::with_capacity(workers.len() + 1);
            lines.push(format!("🖥️ <b>Workers ({})</b>", workers.len()));
            for w in workers.iter().take(40) {
                let icon = match w.status.as_str() {
                    "online" => "🟢",
                    "pending" => "🟡",
                    _ => "⚪",
                };
                let tags = if w.tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", hub.safe_html(&w.tags.join(", ")))
                };
                lines.push(format!(
                    "{icon} <code>{}</code> ({}) — {}{tags}",
                    hub.safe_html(&w.id),
                    hub.safe_html(&w.status),
                    hub.safe_html(&w.hostname),
                ));
            }
            let _ = hub
                .send_rendered(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    &lines.join("\n"),
                    true,
                    false,
                    "workers.txt",
                )
                .await;
        }
        ParsedCommand::Agents => agents_cmd::handle(hub, &principal, reply_to).await,
        ParsedCommand::Tasks => {
            let tasks = hub.core.history.query(&TaskQuery {
                limit: 10,
                ..Default::default()
            });
            if tasks.is_empty() {
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        "No recent tasks.".to_string(),
                        None,
                    )
                    .await;
                return;
            }
            let mut lines = vec![format!("📋 <b>Recent Tasks ({})</b>", tasks.len())];
            for t in tasks {
                let preview: String = if principal.level == AdminLevel::Viewer {
                    "[redacted]".to_string()
                } else {
                    t.text.chars().take(60).collect()
                };
                lines.push(format!(
                    "• <code>{}</code> [<b>{}</b>] {} — {}",
                    hub.safe_html(&t.id),
                    hub.safe_html(&t.status),
                    hub.safe_html(&t.workers.join(",")),
                    hub.safe_html(&preview),
                ));
            }
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    lines.join("\n"),
                    None,
                )
                .await;
        }
        ParsedCommand::Task { id } => {
            if id.is_empty() {
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        "Usage: <code>/task &lt;id&gt;</code>".to_string(),
                        None,
                    )
                    .await;
                return;
            }
            match hub.core.history.get(&id) {
                Some(mut t) => {
                    if principal.level == AdminLevel::Viewer {
                        t.text = "[redacted]".to_string();
                        t.summary = String::new();
                        t.error = None;
                    }
                    let mut text = format!(
                        "Task: {}\nStatus: {}\nWorkers: {}\nPrompt/Cmd: {}\n",
                        t.id,
                        t.status,
                        t.workers.join(", "),
                        t.text
                    );
                    if let Some(d) = t.duration_ms {
                        text.push_str(&format!("Duration: {}ms\n", d));
                    }
                    if !t.summary.is_empty() {
                        text.push_str(&format!("Summary:\n{}\n", t.summary));
                    }
                    if let Some(err) = t.error {
                        text.push_str(&format!("Error: {err}\n"));
                    }
                    let _ = hub
                        .send_rendered(
                            principal.chat_id,
                            principal.thread_id,
                            reply_to,
                            &text,
                            false,
                            true,
                            &format!("task_{}.txt", t.id),
                        )
                        .await;
                }
                None => {
                    let _ = hub
                        .send_html(
                            principal.chat_id,
                            principal.thread_id,
                            reply_to,
                            format!("Task <code>{}</code> not found.", hub.safe_html(&id)),
                            None,
                        )
                        .await;
                }
            }
        }
        ParsedCommand::Approvals => {
            boxed(|| handle_list_approvals(hub, &principal, reply_to)).await;
        }
        ParsedCommand::Token => {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    "Manage tokens in Neovim or through the Admin API.".to_string(),
                    None,
                )
                .await;
        }
        ParsedCommand::Cancel => {
            let mut cancelled = hub
                .sessions
                .cancel((principal.chat_id, principal.thread_id))
                .await;
            cancelled |= hub.cancel_project_task((principal.chat_id, principal.thread_id));
            cancelled |= drop_pending(hub, &principal);
            if let Some(main) = routed_main(hub)
                && main.status().busy
            {
                cancelled |= main.cancel().await;
            }
            let text = if cancelled {
                format!(
                    "🛑 Cancelled active agent turn (by {}).",
                    hub.safe_html(&principal.user_name)
                )
            } else {
                "No active agent session in this chat.".to_string()
            };
            let _ = hub
                .send_html(principal.chat_id, principal.thread_id, reply_to, text, None)
                .await;
        }
        ParsedCommand::Steer { text } => {
            boxed(|| handle_steer(hub, &principal, &msg, reply_to, text)).await;
        }
        ParsedCommand::Interrupt { text } => {
            boxed(|| handle_interrupt(hub, &principal, &msg, reply_to, text)).await;
        }
        ParsedCommand::Queue { args } => {
            boxed(|| handle_queue(hub, &principal, reply_to, &args)).await;
        }
        ParsedCommand::Mode { args } => {
            boxed(|| handle_mode(hub, &principal, reply_to, &args)).await;
        }
        ParsedCommand::Run { worker_id, task } => {
            if worker_id.is_empty() || task.is_empty() {
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        "Usage: <code>/run &lt;worker&gt; &lt;task...&gt;</code>".to_string(),
                        None,
                    )
                    .await;
                return;
            }
            let summary = format!("Run task on `{worker_id}`:\n{task}");
            let html = format!(
                "⚠️ <b>Confirm Action (60s)</b>\n<b>Command:</b> <code>/run</code>\n<b>Worker:</b> <code>{}</code>\n<pre>{}</pre>",
                hub.safe_html(&worker_id),
                hub.safe_html(&task),
            );
            boxed(|| {
                post_step_up_confirm(
                    hub,
                    &principal,
                    reply_to,
                    PendingAction::RunTask { worker_id, task },
                    summary,
                    html,
                )
            })
            .await;
        }
        ParsedCommand::Exec { worker_id, command } => {
            if worker_id.is_empty() || command.is_empty() {
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        "Usage: <code>/exec &lt;worker&gt; &lt;cmd&gt;</code>".to_string(),
                        None,
                    )
                    .await;
                return;
            }
            let summary = format!("Exec on `{worker_id}`: {command}");
            let html = format!(
                "⚠️ <b>Confirm Shell Exec (60s)</b>\n<b>Worker:</b> <code>{}</code>\n<pre>{}</pre>",
                hub.safe_html(&worker_id),
                hub.safe_html(&command),
            );
            boxed(|| {
                post_step_up_confirm(
                    hub,
                    &principal,
                    reply_to,
                    PendingAction::ExecCmd { worker_id, command },
                    summary,
                    html,
                )
            })
            .await;
        }
        ParsedCommand::Ask { prompt } => boxed(|| submit_ask(hub, principal, msg, prompt)).await,
    }
}

async fn submit_ask(hub: &Arc<TelegramHub>, principal: TgPrincipal, msg: Message, prompt: String) {
    // A pasted channel token must not end up in an agent transcript.
    if prompt.contains(CHANNEL_TOKEN_PREFIX) {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                Some(msg.message_id),
                "Channel tokens are only used with <code>/auth</code> in a group.".to_string(),
                None,
            )
            .await;
        return;
    }
    album::submit(hub, principal, msg, prompt);
}

/// Drops the sender's pending album batch and queued project messages.
fn drop_pending(hub: &Arc<TelegramHub>, principal: &TgPrincipal) -> bool {
    let batch = hub
        .albums
        .drop_batch((principal.chat_id, principal.thread_id, principal.user_id));
    let queued = project_route::drop_queued(hub, principal);
    batch || queued
}

const PERSONAL_HELP: &str = "👋 Kişisel asistanın hazır. Mesaj yaz veya dosya gönder; kendi çalışma alanında işlenir.\n\
/ask &lt;mesaj&gt; — soru sor (grupta)\n\
/cancel — çalışan görevini veya bekleyen mesajlarını iptal et\n\
/help — bu yardım";

/// `/start` or `/help` addressed to this bot; both parse as [`ParsedCommand::Ignore`].
fn is_help_command(msg: &Message, bot_username: Option<&str>) -> bool {
    let Some(head) = msg
        .text
        .as_deref()
        .and_then(|t| t.split_whitespace().next())
        .and_then(|t| t.strip_prefix('/'))
    else {
        return false;
    };
    let (name, target) = match head.split_once('@') {
        Some((name, target)) => (name, Some(target)),
        None => (head, None),
    };
    let mine = target.is_none_or(|t| bot_username.is_some_and(|b| t.eq_ignore_ascii_case(b)));
    mine && (name.eq_ignore_ascii_case("help") || name.eq_ignore_ascii_case("start"))
}

/// The whole command surface of a user below Admin: nothing here can reach the Main Agent, the
/// admin agent, the fleet or another user's project.
async fn handle_personal(
    hub: &Arc<TelegramHub>,
    msg: Message,
    principal: TgPrincipal,
    cmd: ParsedCommand,
) {
    let reply_to = Some(msg.message_id);
    let text = match cmd {
        ParsedCommand::Ignore => {
            if !is_help_command(&msg, hub.bot_username().as_deref()) {
                return;
            }
            PERSONAL_HELP.to_string()
        }
        ParsedCommand::Ask { prompt } => {
            submit_ask(hub, principal, msg, prompt).await;
            return;
        }
        ParsedCommand::Cancel => {
            let mut cancelled = hub.cancel_project_task(user_workspace::task_key(&principal));
            cancelled |= drop_pending(hub, &principal);
            if cancelled {
                "🛑 İptal edildi.".to_string()
            } else {
                "İptal edilecek bir görevin yok.".to_string()
            }
        }
        ParsedCommand::Steer { text } => {
            boxed(|| handle_steer(hub, &principal, &msg, reply_to, text)).await;
            return;
        }
        ParsedCommand::Interrupt { text } => {
            boxed(|| handle_interrupt(hub, &principal, &msg, reply_to, text)).await;
            return;
        }
        ParsedCommand::Queue { .. } => "Bu komut kişisel çalışma alanında kullanılamıyor. \
             Mesajını normal gönder; çalışan bir iş varsa sıraya alınır."
            .to_string(),
        _ => {
            hub.core.audit.denied(
                "tg.denied",
                principal.audit_actor(),
                None,
                json!({ "chat_id": principal.chat_id, "message_id": msg.message_id }),
                "command not available in a personal workspace",
            );
            return;
        }
    };
    let _ = hub
        .send_html(principal.chat_id, principal.thread_id, reply_to, text, None)
        .await;
}

/// Runs one agent turn for a batch of authorized messages (usually one). The chat target is
/// resolved here, when the turn actually starts.
pub(crate) async fn run_turn(
    hub: Arc<TelegramHub>,
    principal: TgPrincipal,
    msgs: Vec<Message>,
    prompt: String,
) {
    // Before the chat target, which never applies to a personal principal.
    if user_workspace::is_personal(&principal) {
        match user_workspace::ensure_user_project(&hub, principal.user_id, principal.audit_actor())
            .await
        {
            Ok(project) => {
                project_route::route(&hub, principal, msgs, prompt, project.id).await;
            }
            Err(reason) => {
                let reply_id = album::reply_id(&msgs);
                project_route::report_personal_unavailable(&hub, &principal, reply_id, &reason)
                    .await;
            }
        }
        return;
    }
    match hub.targets.resolve(principal.chat_id, principal.thread_id) {
        ChatTarget::Project { project_id } => {
            project_route::route(&hub, principal, msgs, prompt, project_id).await;
        }
        ChatTarget::Main => match routed_main(&hub) {
            Some(main) => run_main_prompt(&hub, main, principal, msgs, prompt).await,
            None => {
                let busy = hub
                    .sessions
                    .get((principal.chat_id, principal.thread_id))
                    .is_some_and(|a| a.status().busy);
                let compact = msgs.len() > 1 || busy;
                let Some((text, _blocks)) = album::collect_all(
                    &hub,
                    &principal,
                    &msgs,
                    &prompt,
                    &Value::Null,
                    None,
                    compact,
                    None,
                )
                .await
                else {
                    return;
                };
                run_agent_prompt(&hub, principal, album::reply_id(&msgs), text).await;
            }
        },
    }
}

/// `/mode`: shows or changes approval modes. Reachable only from an authorized admin's
/// message, never from an agent tool.
async fn handle_mode(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: Option<i64>,
    args: &str,
) {
    if args.is_empty() {
        let _ = hub
            .send_rendered(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                &mode_summary(hub),
                true,
                false,
                "modes.txt",
            )
            .await;
        return;
    }
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.as_slice() == ["main", "full-auto"] {
        if !(principal.level >= AdminLevel::Admin && principal.chat_id > 0) {
            hub.core.audit.denied(
                "tg.denied",
                principal.audit_actor(),
                None,
                json!({
                    "command": "mode",
                    "mode": "full-auto",
                    "stage": "request",
                    "chat_id": principal.chat_id,
                }),
                "admin + private chat required",
            );
            return;
        }
        if hub.core.fleet.main_hub().is_none() {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    "❌ The Main Agent is not running.".to_string(),
                    None,
                )
                .await;
            return;
        }
        let summary = "Enable full-auto mode for Main Agent".to_string();
        let html = "⚠️ <b>Confirm Main Agent Full-Auto Mode (60s)</b>\n\
            <b>Target:</b> <code>main</code>\n\
            <b>Mode:</b> <code>full-auto</code> (no TTL; cleared on restart)\n\
            <b>Effect:</b> Auto-approves <b>every</b> Main Agent tool (including \
            <code>provision</code>, <code>update_request</code>, <code>project archive</code>) \
            and worker/scope approvals originating from Main Agent or Main Agent handoffs.\n\
            Use <code>/mode main ask</code> to disable."
            .to_string();
        post_step_up_confirm(
            hub,
            principal,
            reply_to,
            PendingAction::MainModeFullAuto,
            summary,
            html,
        )
        .await;
        return;
    }
    let html = match apply_mode(hub, principal, args) {
        Ok(done) => done,
        Err(err) => format!("❌ {}\n{MODE_USAGE}", hub.safe_html(&err)),
    };
    let _ = hub
        .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
        .await;
}

async fn handle_bugs_command(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: i64,
    args: &str,
) {
    let Some(main) = hub.core.fleet.main_hub() else {
        if !project_route::is_notify_chat(hub, principal.chat_id) {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to),
                    "❌ Main Agent is not running.".to_string(),
                    None,
                )
                .await;
        }
        return;
    };
    let Some(store) = main.bugs() else {
        if !project_route::is_notify_chat(hub, principal.chat_id) {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to),
                    "❌ Bug store is unavailable.".to_string(),
                    None,
                )
                .await;
        }
        return;
    };

    match bugs_cmd::handle_bugs(
        hub,
        &store,
        main.bugs_config(),
        main.bug_autofix(),
        principal,
        reply_to,
        args,
    )
    .await
    {
        BugsCmdOutcome::Replied | BugsCmdOutcome::Denied => {}
        BugsCmdOutcome::FixStarted { bug, prompt } => {
            let admin_p = principal.admin_principal();
            let origin = Origin {
                frontend: "telegram".to_string(),
                principal_id: admin_p.token_id,
                level: admin_p.level,
            };
            match main.launch_bug_fix_handoff(&bug, prompt, origin, Some(principal.chat_id)) {
                Ok(handoff) => {
                    let project_id = handoff.project_id.as_deref().unwrap_or("mini-harness");
                    let _ = hub
                        .send_html(
                            principal.chat_id,
                            principal.thread_id,
                            Some(reply_to),
                            format!(
                                "🚀 Fix handoff <code>{}</code> started on project <code>{}</code>.",
                                hub.safe_html(&handoff.id),
                                hub.safe_html(project_id),
                            ),
                            None,
                        )
                        .await;
                }
                Err(err) => {
                    let _ = hub
                        .send_html(
                            principal.chat_id,
                            principal.thread_id,
                            Some(reply_to),
                            format!(
                                "⚠️ Could not start fix handoff for <code>{}</code>: {} (returned to <code>open</code>).",
                                hub.safe_html(&bug.id),
                                hub.safe_html(&err),
                            ),
                            None,
                        )
                        .await;
                }
            }
        }
    }
}

fn mode_summary(hub: &TelegramHub) -> String {
    let mut lines = vec!["🔐 <b>Approval Modes</b>".to_string()];
    if let Some(main) = hub.core.fleet.main_hub() {
        lines.push(format!("Main Agent: <b>{}</b>", main.approval_mode()));
    }
    let now = now_unix();
    for project in hub.core.fleet.projects.list() {
        let permission = &project.permission;
        // Only `auto-all` expires.
        let ttl = match permission.unattended_until {
            Some(until) if permission.mode == PermissionMode::AutoAll => {
                if until > now {
                    format!(" ({} dk kaldi)", (until - now).div_ceil(60))
                } else {
                    " (expired -&gt; ask)".to_string()
                }
            }
            _ => String::new(),
        };
        lines.push(format!(
            "• <code>{}</code>: <b>{}</b>{ttl}",
            hub.safe_html(&project.id),
            permission.mode
        ));
    }
    lines.push(format!("\n{MODE_USAGE}"));
    lines.join("\n")
}

/// Applies `/mode <args>` and returns the HTML confirmation, or a plain-text error.
fn apply_mode(hub: &TelegramHub, principal: &TgPrincipal, args: &str) -> Result<String, String> {
    let parts: Vec<&str> = args.split_whitespace().collect();
    match parts.as_slice() {
        ["main", raw] => {
            let mode = MainApprovalMode::parse(raw)
                .ok_or_else(|| format!("Unknown Main Agent mode: {raw}"))?;
            if mode == MainApprovalMode::FullAuto {
                return Err("full-auto requires private Admin DM step-up confirmation.".to_string());
            }
            let main = hub
                .core
                .fleet
                .main_hub()
                .ok_or("The Main Agent is not running.")?;
            hub.bump_yolo_main_gen();
            main.set_approval_mode_by(mode, Some(principal.admin_principal()))
                .map_err(|e| format!("Could not save the mode: {e:#}"))?;
            hub.core.audit.ok(
                "tg.main.mode",
                principal.audit_actor(),
                None,
                json!({ "mode": mode }),
            );
            Ok(format!("✅ Main Agent mode: <b>{mode}</b>"))
        }
        [id, raw, rest @ ..] if *id != "main" && rest.len() <= 1 => {
            let mode =
                PermissionMode::parse(raw).ok_or_else(|| format!("Unknown project mode: {raw}"))?;
            let ttl_mins = match rest.first() {
                None => None,
                Some(_) if mode != PermissionMode::AutoAll => {
                    return Err("A TTL only applies to auto-all.".to_string());
                }
                Some(raw) => Some(
                    raw.parse::<u64>()
                        .ok()
                        .filter(|mins| *mins > 0)
                        .ok_or_else(|| format!("Invalid TTL in minutes: {raw}"))?
                        .min(MODE_MAX_TTL_MINS),
                ),
            };
            let permission = ProjectPermission {
                mode,
                unattended_until: ttl_mins.map(|mins| now_unix() + mins * 60),
            };
            let project = hub
                .core
                .fleet
                .projects
                .set_permission(id, permission)
                .map_err(|(_, msg)| msg)?;
            hub.core.audit.ok(
                "tg.project.mode",
                principal.audit_actor(),
                Some(project.id.clone()),
                json!({ "mode": mode, "ttl_mins": ttl_mins }),
            );
            let ttl = ttl_mins.map_or_else(String::new, |mins| format!(" (TTL {mins} dk)"));
            Ok(format!(
                "✅ Project <code>{}</code> mode: <b>{mode}</b>{ttl}",
                hub.safe_html(&project.id)
            ))
        }
        _ => Err("Invalid arguments.".to_string()),
    }
}

pub(crate) async fn post_step_up_confirm(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: Option<i64>,
    action: PendingAction,
    summary: String,
    html: String,
) {
    let min_level = match action {
        PendingAction::RunTask { .. } | PendingAction::ExecCmd { .. } => AdminLevel::Operator,
        _ => AdminLevel::Admin,
    };
    let nonce = InteractionStore::generate_nonce();
    let kb = InteractionStore::confirm_abort_keyboard(&nonce);
    match hub
        .send_html(
            principal.chat_id,
            principal.thread_id,
            reply_to,
            html.clone(),
            Some(kb),
        )
        .await
    {
        Ok(sent) => {
            hub.interactions.insert(PendingInteraction {
                nonce,
                kind: InteractionKind::Confirm { action, summary },
                chat_id: principal.chat_id,
                message_id: sent.message_id,
                // Strict step-up invariant: ONLY the originating user can confirm.
                allowed_users: vec![principal.user_id],
                min_level,
                expires_at: Instant::now() + STEP_UP_CONFIRM_TTL,
                base_html: html,
            });
        }
        Err(err) => {
            eprintln!("[telegram] failed to send step-up prompt: {err}");
        }
    }
}

async fn handle_list_approvals(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: Option<i64>,
) {
    let worker_approvals = hub.core.fleet.list_approvals();
    let pending_pairings = hub.core.list_pairings();
    let pending_enrollments: Vec<_> = hub
        .core
        .list_workers()
        .into_iter()
        .filter(|w| w.status == "pending")
        .collect();

    let mut agent_approvals: Vec<(Arc<AdminAgent>, crate::admin::agent::PendingApprovalView)> =
        Vec::new();
    let mut seen_agents: Vec<Arc<AdminAgent>> = Vec::new();
    let mut collect_agent = |agent: Arc<AdminAgent>| {
        if seen_agents
            .iter()
            .any(|existing| Arc::ptr_eq(existing, &agent))
        {
            return;
        }
        seen_agents.push(Arc::clone(&agent));
        for view in agent.status().pending_approvals {
            agent_approvals.push((Arc::clone(&agent), view));
        }
    };
    for agent in hub.sessions.agents() {
        collect_agent(agent);
    }
    if let Some(web_agent) = hub.web_agent() {
        collect_agent(web_agent);
    }
    if let Some(main_hub) = hub.core.fleet.main_hub() {
        collect_agent(Arc::clone(main_hub.agent()));
    }

    if worker_approvals.is_empty()
        && pending_pairings.is_empty()
        && pending_enrollments.is_empty()
        && agent_approvals.is_empty()
    {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                "✅ No pending approvals or enrollments.".to_string(),
                None,
            )
            .await;
        return;
    }

    let ttl = Duration::from_secs(hub.approval_ttl_secs());
    let allowed_users = hub.allowed_users_for_chat(principal.chat_id, principal.thread_id);
    let now = Instant::now();
    let mut posted_any = false;

    for ap in worker_approvals {
        let target = ExternalTarget::WorkerApproval(&ap.approval_id);
        if hub
            .interactions
            .has_active_external(principal.chat_id, target, now)
        {
            continue;
        }
        let nonce = InteractionStore::generate_nonce();
        let kb = InteractionStore::approve_deny_keyboard(&nonce);
        let html = format!(
            "🛡️ <b>Worker Approval</b>\n<b>ID:</b> <code>{}</code>\n<b>Worker:</b> <code>{}</code>\n<b>Action:</b> {}",
            hub.safe_html(&ap.approval_id),
            hub.safe_html(&ap.worker_id),
            hub.safe_html(&ap.title),
        );
        if let Ok(sent) = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                html.clone(),
                Some(kb),
            )
            .await
        {
            posted_any = true;
            hub.interactions.insert(PendingInteraction {
                nonce,
                kind: InteractionKind::WorkerApproval {
                    approval_id: ap.approval_id,
                    worker_id: ap.worker_id,
                    title: ap.title,
                },
                chat_id: principal.chat_id,
                message_id: sent.message_id,
                allowed_users: allowed_users.clone(),
                min_level: AdminLevel::Admin,
                expires_at: Instant::now() + ttl,
                base_html: html,
            });
        }
    }

    for p in pending_pairings {
        let target = ExternalTarget::Pairing(&p.id);
        if hub
            .interactions
            .has_active_external(principal.chat_id, target, now)
        {
            continue;
        }
        let nonce = InteractionStore::generate_nonce();
        let kb = InteractionStore::approve_deny_keyboard(&nonce);
        let name_line = p
            .worker_name
            .as_deref()
            .map(|n| format!("\n<b>Name:</b> <code>{}</code>", hub.safe_html(n)))
            .unwrap_or_default();
        let html = format!(
            "🔗 <b>Pending Worker Pairing</b>\n<b>Code:</b> <code>{}</code>\n<b>Fingerprint:</b> <code>{}</code>\n<b>ID:</b> <code>{}</code>{}\n<b>Host:</b> <code>{}</code> ({}/{})",
            hub.safe_html(&p.pair_code),
            hub.safe_html(&p.fingerprint),
            hub.safe_html(&p.id),
            name_line,
            hub.safe_html(&p.hostname),
            hub.safe_html(&p.os),
            hub.safe_html(&p.arch),
        );
        if let Ok(sent) = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                html.clone(),
                Some(kb),
            )
            .await
        {
            posted_any = true;
            hub.interactions.insert(PendingInteraction {
                nonce,
                kind: InteractionKind::Pairing {
                    pair_id: p.id,
                    pair_code: p.pair_code,
                    fingerprint: p.fingerprint,
                },
                chat_id: principal.chat_id,
                message_id: sent.message_id,
                allowed_users: allowed_users.clone(),
                min_level: AdminLevel::Admin,
                expires_at: Instant::now() + ttl,
                base_html: html,
            });
        }
    }

    for w in pending_enrollments {
        let target = ExternalTarget::Enrollment(&w.id);
        if hub
            .interactions
            .has_active_external(principal.chat_id, target, now)
        {
            continue;
        }
        let nonce = InteractionStore::generate_nonce();
        let kb = InteractionStore::approve_deny_keyboard(&nonce);
        let html = format!(
            "🆕 <b>Pending Worker Enrollment</b>\n<b>Worker:</b> <code>{}</code>\n<b>Host:</b> <code>{}</code>",
            hub.safe_html(&w.id),
            hub.safe_html(&w.hostname),
        );
        if let Ok(sent) = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                html.clone(),
                Some(kb),
            )
            .await
        {
            posted_any = true;
            hub.interactions.insert(PendingInteraction {
                nonce,
                kind: InteractionKind::Enrollment { worker_id: w.id },
                chat_id: principal.chat_id,
                message_id: sent.message_id,
                allowed_users: allowed_users.clone(),
                min_level: AdminLevel::Admin,
                expires_at: Instant::now() + ttl,
                base_html: html,
            });
        }
    }

    for (agent, view) in agent_approvals {
        let target = ExternalTarget::AgentApproval(&view.req_id);
        if hub
            .interactions
            .has_active_external(principal.chat_id, target, now)
        {
            continue;
        }
        let nonce = InteractionStore::generate_nonce();
        let kb = InteractionStore::approve_deny_keyboard(&nonce);
        let html = format!(
            "🤖 <b>Agent Tool Approval</b>\n<b>ID:</b> <code>{}</code>\n<b>Tool:</b> <code>{}</code>\n<b>Summary:</b> {}",
            hub.safe_html(&view.req_id),
            hub.safe_html(&view.tool),
            hub.safe_html(&view.summary),
        );
        if let Ok(sent) = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                html.clone(),
                Some(kb),
            )
            .await
        {
            posted_any = true;
            hub.interactions.insert(PendingInteraction {
                nonce,
                kind: InteractionKind::AgentApproval {
                    agent,
                    req_id: view.req_id,
                    summary: view.summary,
                },
                chat_id: principal.chat_id,
                message_id: sent.message_id,
                allowed_users: allowed_users.clone(),
                min_level: view.required_level,
                expires_at: Instant::now() + ttl,
                base_html: html,
            });
        }
    }

    if !posted_any {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                "ℹ️ Pending approval cards are already active above in this chat.".to_string(),
                None,
            )
            .await;
    }
}

async fn run_agent_prompt(
    hub: &Arc<TelegramHub>,
    principal: TgPrincipal,
    reply_to_msg_id: i64,
    prompt: String,
) {
    let chat_key = (principal.chat_id, principal.thread_id);
    let agent = match hub.sessions.acquire_for_turn(chat_key).await {
        Ok(a) => a,
        Err(crate::telegram::session::SessionPoolError::ChatBusy) => {
            let from = format!("telegram:{}", principal.user_name);
            let reply_html = match hub.sessions.enqueue_for_busy_chat(
                chat_key,
                &from,
                harness_core::inbox::InboxKind::Queued,
                &prompt,
            ) {
                Ok((id, pos)) => format!(
                    "📥 Sıraya alındı (#{pos}, id=<code>{id}</code>). Tur bitince otomatik işlenecek. Anında iletmek için <code>/steer</code>, kuyruk için <code>/queue</code>."
                ),
                Err(e) => format!("❌ Kuyruğa alınamadı: {}", hub.safe_html(&e)),
            };
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to_msg_id),
                    reply_html,
                    None,
                )
                .await;
            return;
        }
        Err(err) => {
            let cancel_nonce = InteractionStore::generate_nonce();
            let kb = InteractionStore::cancel_keyboard(&cancel_nonce);
            let html = format!("⏳ {}", escape_html(&err.to_string()));
            if let Ok(sent) = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to_msg_id),
                    html.clone(),
                    Some(kb),
                )
                .await
            {
                hub.interactions.insert(PendingInteraction {
                    nonce: cancel_nonce,
                    kind: InteractionKind::Cancel {
                        chat_id: principal.chat_id,
                        thread_id: principal.thread_id,
                    },
                    chat_id: principal.chat_id,
                    message_id: sent.message_id,
                    allowed_users: hub
                        .allowed_users_for_chat(principal.chat_id, principal.thread_id),
                    min_level: AdminLevel::Operator,
                    expires_at: Instant::now() + Duration::from_secs(300),
                    base_html: html,
                });
            }
            return;
        }
    };

    let mut current_prompt = prompt;
    const MAX_AUTO_DRAIN_TURNS: usize = 8;
    for drain_step in 0..=MAX_AUTO_DRAIN_TURNS {
        let kind = InteractionKind::Cancel {
            chat_id: principal.chat_id,
            thread_id: principal.thread_id,
        };
        let Some(turn) = post_placeholder(hub, &principal, reply_to_msg_id, kind).await else {
            return;
        };

        // SECURITY INVARIANT (D4): Subscribe ONLY to redacted `events_tx` (Viewer stream),
        // NEVER `admin_events_tx`.
        let (_replay, events_rx) = agent.subscribe(None);

        hub.core.audit.ok(
            "tg.agent.prompt",
            principal.audit_actor(),
            None,
            json!({
                "chat_id": principal.chat_id,
                "prompt_len": current_prompt.len(),
                "drain_step": drain_step,
            }),
        );

        if let Err(err) = agent
            .prompt(
                current_prompt,
                None,
                None,
                None,
                principal.admin_principal(),
            )
            .await
        {
            hub.interactions.remove_nonce(&turn.cancel_nonce);
            let _ = hub
                .edit_html(
                    principal.chat_id,
                    turn.message_id,
                    format!("❌ Agent error: {}", hub.safe_html(&format!("{err:#}"))),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
            return;
        }

        // Per-chat session: this turn owns its approval cards.
        Box::pin(stream_turn(
            hub,
            &principal,
            reply_to_msg_id,
            Arc::clone(&agent),
            events_rx,
            turn,
            true,
        ))
        .await;

        let drained = agent.inbox().read_all();
        if drained.is_empty() {
            break;
        }
        current_prompt = harness_core::inbox::format_merged_prompt(&drained);
        if current_prompt.trim().is_empty() {
            break;
        }
    }
}

/// The Main Agent, when this bridge routes natural language to it and one is running.
fn routed_main(hub: &TelegramHub) -> Option<Arc<MainAgentHub>> {
    (hub.config().route == TelegramRoute::Main)
        .then(|| hub.core.fleet.main_hub())
        .flatten()
}

/// Appends any quoted-message block and collected media text to the user's prompt.
pub(crate) fn assemble_prompt(prompt: &str, msg: &Message, media_text: &str) -> String {
    let quoted = media::quoted_text_block(msg).unwrap_or_default();
    format!("{prompt}{quoted}{media_text}")
}

/// Downloads the message's media; on failure tells the user and returns `None`.
pub(crate) async fn collect_media(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    msg: &Message,
    capabilities: &Value,
    agent: Option<(&str, Option<&str>)>,
    original: &mut Option<media::Original>,
) -> Option<media::MediaInput> {
    let agent = agent.and_then(|(backend, model)| {
        crate::config::parse_backend_name(backend)
            .ok()
            .map(|preset| (preset, model))
    });
    match media::collect(hub, msg, capabilities, agent, original).await {
        Ok(input) => Some(input),
        Err(err) => {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(msg.message_id),
                    format!("❌ Could not read the attachment: {}", hub.safe_html(&err)),
                    None,
                )
                .await;
            None
        }
    }
}

async fn run_main_prompt(
    hub: &Arc<TelegramHub>,
    main: Arc<MainAgentHub>,
    principal: TgPrincipal,
    msgs: Vec<Message>,
    prompt: String,
) {
    let reply_id = album::reply_id(&msgs);
    let _ = hub
        .send_typing(principal.chat_id, principal.thread_id)
        .await;
    let capabilities = if msgs.iter().any(media::has_media) {
        main.agent()
            .prompt_capabilities()
            .await
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let status = main.status();
    let Some((text, blocks)) = album::collect_all(
        hub,
        &principal,
        &msgs,
        &prompt,
        &capabilities,
        Some((status.backend.as_str(), status.model.as_deref())),
        msgs.len() > 1 || status.busy,
        None,
    )
    .await
    else {
        return;
    };

    // Subscribe before prompting so the start of the turn is not missed.
    let (_backlog, events_rx) = main.subscribe(None);
    // Tell the approval forwarder where this turn lives (topic + reply target) BEFORE the turn
    // can raise an approval; restored below if the turn never starts.
    let prev_origin =
        hub.set_main_turn_origin(principal.chat_id, principal.thread_id, Some(reply_id));
    match main
        .prompt_from_telegram(
            &text,
            blocks,
            principal.admin_principal(),
            principal.chat_id,
        )
        .await
    {
        Ok(crate::main_agent::PromptOutcome::Started) => {}
        Ok(crate::main_agent::PromptOutcome::Queued { id, position, .. }) => {
            hub.restore_main_turn_origin(principal.chat_id, prev_origin);
            hub.core.audit.ok(
                "tg.agent.queued",
                principal.audit_actor(),
                None,
                json!({
                    "chat_id": principal.chat_id,
                    "prompt_len": text.len(),
                    "route": "main",
                    "id": id,
                    "position": position,
                }),
            );
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_id),
                    format!(
                        "📥 Sıraya alındı (#{position}, id=<code>{id}</code>). Tur bitince otomatik işlenecek. Anında iletmek için <code>/steer</code>, kuyruk için <code>/queue</code>."
                    ),
                    None,
                )
                .await;
            return;
        }
        Err(err) => {
            hub.restore_main_turn_origin(principal.chat_id, prev_origin);
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_id),
                    format!("❌ {}", hub.safe_html(&err.to_string())),
                    None,
                )
                .await;
            return;
        }
    }
    hub.core.audit.ok(
        "tg.agent.prompt",
        principal.audit_actor(),
        None,
        json!({ "chat_id": principal.chat_id, "prompt_len": text.len(), "route": "main" }),
    );
    // Posted only once the turn is ours, so `[Cancel]` cannot hit another frontend's turn.
    let Some(turn) = post_placeholder(hub, &principal, reply_id, InteractionKind::MainCancel).await
    else {
        return;
    };
    let agent = Arc::clone(main.agent());
    // Main Agent cards are owned by the always-on forwarder (`agent_approvals`): this turn
    // neither posts them nor sweeps them at the end, so a pending approval keeps live buttons.
    Box::pin(stream_turn(
        hub, &principal, reply_id, agent, events_rx, turn, false,
    ))
    .await;
}

enum ProjectSteerDispatch {
    NotProjectRoute,
    Handled,
}

fn tg_steer_mode_str(mode: FleetSteerMode) -> &'static str {
    match mode {
        FleetSteerMode::Steer => "steer",
        FleetSteerMode::Queue => "queue",
        FleetSteerMode::Interrupt => "interrupt",
    }
}

fn tg_steer_preview(text: &str) -> String {
    let clipped: String = text
        .chars()
        .take(80)
        .map(|c| if c == '\n' { ' ' } else { c })
        .collect();
    redact_secrets(&clipped)
}

struct ProjectSteerTarget<'a> {
    project: &'a Project,
    task_id: &'a str,
    cross_holder: Option<&'a Value>,
}

async fn send_project_steer(
    hub: &TelegramHub,
    principal: &TgPrincipal,
    target: &ProjectSteerTarget<'_>,
    mode: FleetSteerMode,
    from: &str,
    text: &str,
) -> Result<SteerTaskResult, String> {
    let res = hub
        .core
        .fleet
        .steer_task(
            target.task_id,
            mode,
            from,
            text,
            CancelAuthority::AdminFull,
            None,
            Some(&target.project.worker_id),
            None,
        )
        .await
        .map_err(|(_, err)| redact_secrets(&err))?;

    let preview = tg_steer_preview(text);
    hub.core.audit.ok(
        "tg.project.steer",
        principal.audit_actor(),
        Some(target.project.id.clone()),
        json!({
            "chat_id": principal.chat_id,
            "thread_id": principal.thread_id,
            "project_id": target.project.id,
            "task_id": target.task_id,
            "worker_id": target.project.worker_id,
            "mode": tg_steer_mode_str(mode),
            "effective_mode": tg_steer_mode_str(res.effective_mode),
            "message_id": res.message_id,
            "queue_len": res.queue_len,
            "cross_holder": target.cross_holder.is_some(),
            "holder": target.cross_holder,
            "preview": preview,
        }),
    );
    Ok(res)
}

fn format_promote_steer_reply(
    hub: &TelegramHub,
    project_id: Option<&str>,
    promoted: usize,
    skipped_attachments: usize,
    failure: Option<(usize, &str)>,
) -> String {
    if let Some((returned, err)) = failure {
        let err_html = hub.safe_html(err);
        return match (project_id, promoted > 0, skipped_attachments > 0) {
            (Some(pid), true, true) => format!(
                "⚠️ Kuyruktaki {promoted} mesaj proje turuna yönlendirme (steer) olarak iletildi; {returned} mesaj iletilemediği için kuyruğa geri alındı, ekli {skipped_attachments} mesaj kuyrukta bırakıldı (proje: <code>{}</code>): {err_html}",
                hub.safe_html(pid),
            ),
            (Some(pid), true, false) => format!(
                "⚠️ Kuyruktaki {promoted} mesaj proje turuna yönlendirme (steer) olarak iletildi; {returned} mesaj iletilemediği için kuyruğa geri alındı (proje: <code>{}</code>): {err_html}",
                hub.safe_html(pid),
            ),
            (_, false, true) => format!(
                "❌ Steer iletilemedi (0 mesaj iletildi, {returned} mesaj kuyrukta kaldı, ekli {skipped_attachments} mesaj kuyrukta bırakıldı): {err_html}"
            ),
            (_, false, false) => format!(
                "❌ Steer iletilemedi (0 mesaj iletildi, {returned} mesaj kuyrukta kaldı): {err_html}"
            ),
            (None, true, true) => format!(
                "⚠️ Kuyruktaki {promoted} mesaj çalışan tura iletildi; {returned} mesaj kuyruğa geri alındı, ekli {skipped_attachments} mesaj kuyrukta bırakıldı: {err_html}"
            ),
            (None, true, false) => format!(
                "⚠️ Kuyruktaki {promoted} mesaj çalışan tura iletildi; {returned} mesaj kuyruğa geri alındı: {err_html}"
            ),
        };
    }

    match (project_id, promoted, skipped_attachments) {
        (_, 0, 0) => "Kuyrukta bekleyen mesaj yok.".to_string(),
        (_, 0, skipped) => {
            format!("📎 0 mesaj yönlendirildi; ekli {skipped} mesaj kuyrukta bırakıldı.")
        }
        (Some(pid), count, 0) => format!(
            "⚡ Kuyruktaki {count} mesaj proje turuna yönlendirme (steer) olarak iletildi (proje: <code>{}</code>).",
            hub.safe_html(pid),
        ),
        (Some(pid), count, skipped) => format!(
            "⚡ Kuyruktaki {count} mesaj proje turuna yönlendirme (steer) olarak iletildi (proje: <code>{}</code>); ekli {skipped} mesaj kuyrukta bırakıldı.",
            hub.safe_html(pid),
        ),
        (None, count, 0) => {
            format!("⚡ Kuyruktaki {count} mesaj çalışan tura yönlendirme (steer) olarak iletildi.")
        }
        (None, count, skipped) => format!(
            "⚡ Kuyruktaki {count} mesaj çalışan tura yönlendirme (steer) olarak iletildi; ekli {skipped} mesaj kuyrukta bırakıldı."
        ),
    }
}

async fn steer_queued_project(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: Option<i64>,
    project: &Project,
    target: Option<(&str, Option<&Value>)>,
    holder_exists: bool,
) {
    let html = if let Some((task_id, cross_holder)) = target {
        let (mut guard, skipped_attachments) =
            project_route::take_queued_for_steer(hub, principal, &project.id);
        if guard.is_empty() {
            format_promote_steer_reply(hub, Some(&project.id), 0, skipped_attachments, None)
        } else {
            let steer_target = ProjectSteerTarget {
                project,
                task_id,
                cross_holder,
            };
            let mut delivered = 0usize;
            let mut failure: Option<String> = None;
            while let Some((sender_principal, text)) = guard.next_candidate() {
                let from = format!("telegram:{}", sender_principal.user_name);
                match send_project_steer(
                    hub,
                    principal,
                    &steer_target,
                    FleetSteerMode::Steer,
                    &from,
                    text,
                )
                .await
                {
                    Ok(_) => {
                        delivered += 1;
                        guard.mark_delivered();
                    }
                    Err(err) => {
                        failure = Some(err);
                        break;
                    }
                }
            }
            let returned = guard.finish();
            format_promote_steer_reply(
                hub,
                Some(&project.id),
                delivered,
                skipped_attachments,
                failure.as_deref().map(|err| (returned, err)),
            )
        }
    } else {
        let (text_count, media_count) =
            project_route::queued_steer_counts(hub, principal, &project.id);
        if text_count == 0 {
            format_promote_steer_reply(hub, Some(&project.id), 0, media_count, None)
        } else if holder_exists {
            if media_count > 0 {
                format!(
                    "⏳ Proje aktif ancak çalışan worker görevi henüz başlamadı; {text_count} mesaj ve ekli {media_count} mesaj kuyrukta bekliyor."
                )
            } else {
                format!(
                    "⏳ Proje aktif ancak çalışan worker görevi henüz başlamadı; {text_count} mesaj kuyrukta bekliyor."
                )
            }
        } else if media_count > 0 {
            format!(
                "❌ Steer iletilemedi: şu an çalışan bir proje turu yok ({text_count} mesaj ve ekli {media_count} mesaj kuyrukta kaldı)."
            )
        } else {
            format!(
                "❌ Steer iletilemedi: şu an çalışan bir proje turu yok ({text_count} mesaj kuyrukta kaldı)."
            )
        }
    };
    let _ = hub
        .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
        .await;
}

async fn try_steer_project_route(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    msg: &Message,
    reply_to: Option<i64>,
    trimmed: &str,
    mode: FleetSteerMode,
) -> ProjectSteerDispatch {
    if project_route::is_notify_chat(hub, principal.chat_id) {
        hub.core.audit.denied(
            "tg.denied",
            principal.audit_actor(),
            None,
            json!({ "chat_id": principal.chat_id, "message_id": msg.message_id }),
            "notify chat cannot steer",
        );
        return ProjectSteerDispatch::Handled;
    }

    let personal = user_workspace::is_personal(principal);
    let project_id = if personal {
        let pid = user_workspace::project_id(principal.user_id);
        if hub.core.fleet.projects.get(&pid).is_none() {
            if trimmed.is_empty() {
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        "Kuyrukta bekleyen mesaj yok.".to_string(),
                        None,
                    )
                    .await;
                return ProjectSteerDispatch::Handled;
            }
            let hub_clone = Arc::clone(hub);
            let principal_clone = principal.clone();
            let msg_clone = msg.clone();
            let prompt_owned = trimmed.to_string();
            tokio::spawn(async move {
                match user_workspace::ensure_user_project(
                    &hub_clone,
                    principal_clone.user_id,
                    principal_clone.audit_actor(),
                )
                .await
                {
                    Ok(project) => {
                        project_route::route(
                            &hub_clone,
                            principal_clone,
                            vec![msg_clone],
                            prompt_owned,
                            project.id,
                        )
                        .await;
                    }
                    Err(reason) => {
                        project_route::report_personal_unavailable(
                            &hub_clone,
                            &principal_clone,
                            msg_clone.message_id,
                            &reason,
                        )
                        .await;
                    }
                }
            });
            return ProjectSteerDispatch::Handled;
        }
        pid
    } else {
        match hub.targets.resolve(principal.chat_id, principal.thread_id) {
            ChatTarget::Main => return ProjectSteerDispatch::NotProjectRoute,
            ChatTarget::Project { project_id } => project_id,
        }
    };

    let (project, _) = match project_route::verify_route_target(hub, principal, &project_id) {
        Ok(ok) => ok,
        Err(reason) => {
            if personal {
                project_route::report_personal_unavailable(hub, principal, msg.message_id, &reason)
                    .await;
            } else {
                if let Err(acl_reason) = project_route::check_principal_can_route(hub, principal) {
                    hub.core.audit.denied(
                        "tg.denied",
                        principal.audit_actor(),
                        Some(project_id.clone()),
                        json!({
                            "chat_id": principal.chat_id,
                            "thread_id": principal.thread_id,
                            "mode": tg_steer_mode_str(mode),
                        }),
                        acl_reason,
                    );
                }
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        format!("❌ {}", hub.safe_html(&reason)),
                        None,
                    )
                    .await;
            }
            return ProjectSteerDispatch::Handled;
        }
    };

    let chat_key = user_workspace::task_key(principal);
    let own_active = hub.active_project_task(chat_key).filter(|t| {
        t.project_id == project.id
            && t.worker_id == project.worker_id
            && t.owner_chat_key == chat_key
    });

    let mut holder_exists = own_active.is_some();
    let resolved_target = if let Some(active) = own_active {
        Some((active.task_id, None))
    } else if let Some(holder) = hub.core.fleet.project_gate.holder(&project.id) {
        holder_exists = true;
        if principal.level < AdminLevel::Admin {
            hub.core.audit.denied(
                "tg.denied",
                principal.audit_actor(),
                Some(project.id.clone()),
                json!({
                    "chat_id": principal.chat_id,
                    "thread_id": principal.thread_id,
                    "mode": tg_steer_mode_str(mode),
                }),
                "cross-holder project steer requires Admin",
            );
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    "❌ Bu proje şu an başka bir sohbet veya iş akışı tarafından kullanılıyor; çapraz yönlendirme için Admin yetkisi gerekir.".to_string(),
                    None,
                )
                .await;
            return ProjectSteerDispatch::Handled;
        }

        match &holder {
            GateHolder::Telegram { chat_id, thread_id } => hub
                .active_project_task((*chat_id, *thread_id))
                .filter(|t| t.project_id == project.id && t.worker_id == project.worker_id)
                .or_else(|| {
                    hub.active_project_task_for_project(&project.id)
                        .filter(|t| t.worker_id == project.worker_id)
                })
                .map(|t| {
                    (
                        t.task_id,
                        Some(json!({
                            "kind": "telegram",
                            "chat_id": chat_id,
                            "thread_id": thread_id,
                        })),
                    )
                }),
            GateHolder::MainHandoff { turn_id } => hub
                .core
                .fleet
                .main_hub()
                .and_then(|m| m.active_handoff_task(turn_id))
                .filter(|t| t.worker_id == project.worker_id)
                .map(|t| {
                    (
                        t.task_id,
                        Some(json!({
                            "kind": "main_handoff",
                            "handoff_id": turn_id,
                        })),
                    )
                }),
        }
    } else if !trimmed.is_empty() {
        let hub_clone = Arc::clone(hub);
        let principal_clone = principal.clone();
        let msg_clone = msg.clone();
        let prompt_owned = trimmed.to_string();
        let project_id_owned = project.id.clone();
        tokio::spawn(async move {
            project_route::route(
                &hub_clone,
                principal_clone,
                vec![msg_clone],
                prompt_owned,
                project_id_owned,
            )
            .await;
        });
        return ProjectSteerDispatch::Handled;
    } else {
        None
    };

    if trimmed.is_empty() {
        let target_ref = resolved_target
            .as_ref()
            .map(|(task_id, cross_holder)| (task_id.as_str(), cross_holder.as_ref()));
        steer_queued_project(
            hub,
            principal,
            reply_to,
            &project,
            target_ref,
            holder_exists,
        )
        .await;
        return ProjectSteerDispatch::Handled;
    }

    let Some((target_task_id, cross_holder)) = resolved_target else {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                "⏳ Proje aktif ancak çalışan worker görevi henüz başlamadı; biraz sonra tekrar deneyin.".to_string(),
                None,
            )
            .await;
        return ProjectSteerDispatch::Handled;
    };

    let from = format!("telegram:{}", principal.user_name);
    let steer_target = ProjectSteerTarget {
        project: &project,
        task_id: &target_task_id,
        cross_holder: cross_holder.as_ref(),
    };
    let html = match send_project_steer(hub, principal, &steer_target, mode, &from, trimmed).await {
        Ok(res) => {
            if mode == FleetSteerMode::Interrupt && res.effective_mode == FleetSteerMode::Interrupt
            {
                format!(
                    "⚡ Proje mesajı en öne alındı, çalışan tur durduruluyor (proje: <code>{}</code>, id=<code>{}</code>).",
                    hub.safe_html(&project.id),
                    res.message_id,
                )
            } else {
                format!(
                    "⚡ Proje turuna yönlendirme (steer) iletildi (proje: <code>{}</code>, id=<code>{}</code>, kuyruk: {}).",
                    hub.safe_html(&project.id),
                    res.message_id,
                    res.queue_len,
                )
            }
        }
        Err(safe) => format!("❌ Steer iletilemedi: {}", hub.safe_html(&safe)),
    };
    let _ = hub
        .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
        .await;
    ProjectSteerDispatch::Handled
}

async fn handle_steer(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    msg: &Message,
    reply_to: Option<i64>,
    text: String,
) {
    let trimmed = text.trim();
    if matches!(
        try_steer_project_route(
            hub,
            principal,
            msg,
            reply_to,
            trimmed,
            FleetSteerMode::Steer
        )
        .await,
        ProjectSteerDispatch::Handled
    ) {
        return;
    }
    if trimmed.is_empty() {
        let html = if let Some(main) = routed_main(hub) {
            let outcome = main.promote_queued_to_steer();
            if outcome.promoted > 0 {
                hub.core.audit.ok(
                    "tg.agent.steer",
                    principal.audit_actor(),
                    None,
                    json!({
                        "chat_id": principal.chat_id,
                        "route": "main",
                        "outcome": "promoted",
                        "count": outcome.promoted,
                        "skipped_attachments": outcome.skipped_attachments,
                    }),
                );
            }
            format_promote_steer_reply(
                hub,
                None,
                outcome.promoted,
                outcome.skipped_attachments,
                None,
            )
        } else {
            let chat_key = (principal.chat_id, principal.thread_id);
            let promoted = hub.sessions.promote_queued_for_chat(chat_key);
            if !promoted.is_empty() {
                hub.core.audit.ok(
                    "tg.agent.steer",
                    principal.audit_actor(),
                    None,
                    json!({
                        "chat_id": principal.chat_id,
                        "route": "session",
                        "outcome": "promoted",
                        "count": promoted.len(),
                    }),
                );
            }
            format_promote_steer_reply(hub, None, promoted.len(), 0, None)
        };
        let _ = hub
            .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
            .await;
        return;
    }
    if let Some(main) = routed_main(hub) {
        let (_backlog, events_rx) = main.subscribe(None);
        let prev_origin =
            hub.set_main_turn_origin(principal.chat_id, principal.thread_id, Some(msg.message_id));
        match main
            .steer(
                trimmed,
                principal.admin_principal(),
                "telegram",
                Some(principal.chat_id),
            )
            .await
        {
            Ok(crate::main_agent::PromptOutcome::Started) => {
                hub.core.audit.ok(
                    "tg.agent.steer",
                    principal.audit_actor(),
                    None,
                    json!({ "chat_id": principal.chat_id, "route": "main", "outcome": "started" }),
                );
                let Some(turn) =
                    post_placeholder(hub, principal, msg.message_id, InteractionKind::MainCancel)
                        .await
                else {
                    return;
                };
                let agent = Arc::clone(main.agent());
                Box::pin(stream_turn(
                    hub,
                    principal,
                    msg.message_id,
                    agent,
                    events_rx,
                    turn,
                    false,
                ))
                .await;
            }
            Ok(crate::main_agent::PromptOutcome::Queued { id, position, .. }) => {
                hub.restore_main_turn_origin(principal.chat_id, prev_origin);
                hub.core.audit.ok(
                    "tg.agent.steer",
                    principal.audit_actor(),
                    None,
                    json!({
                        "chat_id": principal.chat_id,
                        "route": "main",
                        "outcome": "steered",
                        "id": id,
                        "position": position,
                    }),
                );
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        format!(
                            "⚡ Anında mesaj (steer) iletildi (id=<code>{id}</code>, kuyruk: {position}). Çalışan tur sonraki araç çağrısında veya tur sonunda görecek."
                        ),
                        None,
                    )
                    .await;
            }
            Err(err) => {
                hub.restore_main_turn_origin(principal.chat_id, prev_origin);
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        format!("❌ {}", hub.safe_html(&err.to_string())),
                        None,
                    )
                    .await;
            }
        }
        return;
    }

    let chat_key = (principal.chat_id, principal.thread_id);
    if let Some(agent) = hub.sessions.get(chat_key)
        && agent.status().busy
    {
        let from = format!("telegram:{}", principal.user_name);
        let html = match hub.sessions.enqueue_for_busy_chat(
            chat_key,
            &from,
            harness_core::inbox::InboxKind::Steer,
            trimmed,
        ) {
            Ok((id, pos)) => {
                format!("⚡ Anında mesaj (steer) iletildi (id=<code>{id}</code>, kuyruk: {pos}).")
            }
            Err(e) => format!("❌ Steer iletilemedi: {}", hub.safe_html(&e)),
        };
        let _ = hub
            .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
            .await;
        return;
    }

    // Idle chat session: run immediately as a normal prompt.
    let hub_clone = Arc::clone(hub);
    let principal_clone = principal.clone();
    let msg_id = msg.message_id;
    let prompt_text = trimmed.to_string();
    tokio::spawn(async move {
        run_agent_prompt(&hub_clone, principal_clone, msg_id, prompt_text).await;
    });
}

/// `/steer! <text>` / `/interrupt <text>`: stop the running turn (project or Main Agent) and process
/// the message next. Idle: behaves like a normal prompt.
async fn handle_interrupt(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    msg: &Message,
    reply_to: Option<i64>,
    text: String,
) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                "Usage: <code>/steer! &lt;mesaj&gt;</code> veya <code>/interrupt &lt;mesaj&gt;</code> — mevcut turu durdurur ve mesaji hemen isler.".to_string(),
                None,
            )
            .await;
        return;
    }
    if matches!(
        try_steer_project_route(
            hub,
            principal,
            msg,
            reply_to,
            trimmed,
            FleetSteerMode::Interrupt,
        )
        .await,
        ProjectSteerDispatch::Handled
    ) {
        return;
    }
    let Some(main) = routed_main(hub) else {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                "❌ Interrupt yalnizca Main Agent rotasinda kullanilabilir.".to_string(),
                None,
            )
            .await;
        return;
    };
    let (_backlog, events_rx) = main.subscribe(None);
    let prev_origin =
        hub.set_main_turn_origin(principal.chat_id, principal.thread_id, Some(msg.message_id));
    match main
        .interrupt(
            trimmed,
            principal.admin_principal(),
            "telegram",
            Some(principal.chat_id),
        )
        .await
    {
        Ok(crate::main_agent::PromptOutcome::Started) => {
            hub.core.audit.ok(
                "tg.agent.interrupt",
                principal.audit_actor(),
                None,
                json!({ "chat_id": principal.chat_id, "route": "main", "outcome": "started" }),
            );
            let Some(turn) =
                post_placeholder(hub, principal, msg.message_id, InteractionKind::MainCancel).await
            else {
                return;
            };
            let agent = Arc::clone(main.agent());
            Box::pin(stream_turn(
                hub,
                principal,
                msg.message_id,
                agent,
                events_rx,
                turn,
                false,
            ))
            .await;
        }
        Ok(crate::main_agent::PromptOutcome::Queued { id, .. }) => {
            hub.restore_main_turn_origin(principal.chat_id, prev_origin);
            hub.core.audit.ok(
                "tg.agent.interrupt",
                principal.audit_actor(),
                None,
                json!({
                    "chat_id": principal.chat_id,
                    "route": "main",
                    "outcome": "interrupted",
                    "id": id,
                }),
            );
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    "⚡ mesaj en öne alındı, çalışan tur durduruluyor".to_string(),
                    None,
                )
                .await;
        }
        Err(err) => {
            hub.restore_main_turn_origin(principal.chat_id, prev_origin);
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    format!("❌ {}", hub.safe_html(&err.to_string())),
                    None,
                )
                .await;
        }
    }
}

async fn handle_queue(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: Option<i64>,
    args: &str,
) {
    let mut parts = args.split_whitespace();
    let sub = parts.next().unwrap_or("list").to_ascii_lowercase();
    let main = routed_main(hub);
    let chat_key = (principal.chat_id, principal.thread_id);

    let html = match sub.as_str() {
        "" | "list" | "show" => {
            let items = if let Some(ref m) = main {
                m.queue_list()
            } else if let Some(agent) = hub.sessions.get(chat_key) {
                agent.inbox().peek()
            } else {
                Vec::new()
            };
            if items.is_empty() {
                "📭 Kuyruk boş (0 bekleyen mesaj).".to_string()
            } else {
                let mut lines = vec![format!("📬 <b>Kuyruk ({} mesaj)</b>", items.len())];
                for item in &items {
                    let badge = if item.kind == harness_core::inbox::InboxKind::Steer {
                        "⚡ steer"
                    } else {
                        "📥 queued"
                    };
                    let preview = harness_core::inbox::format_redacted_preview(item, 80);
                    lines.push(format!(
                        "• <code>#{}</code> [{}] <i>{}</i>: {}",
                        item.id,
                        badge,
                        hub.safe_html(&item.from),
                        hub.safe_html(&preview)
                    ));
                }
                lines.push("\n<i>Temizlemek için:</i> <code>/queue clear</code> veya <code>/queue drop &lt;id&gt;</code>".to_string());
                lines.join("\n")
            }
        }
        "clear" => {
            let cleared = if let Some(ref m) = main {
                m.queue_clear()
            } else if let Some(agent) = hub.sessions.get(chat_key) {
                agent.inbox().clear()
            } else {
                0
            };
            format!("🧹 Kuyruk temizlendi ({cleared} mesaj silindi).")
        }
        "drop" | "rm" | "remove" => {
            let Some(id) = parts
                .next()
                .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
            else {
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        "Usage: <code>/queue drop &lt;id&gt;</code>".to_string(),
                        None,
                    )
                    .await;
                return;
            };
            let removed = if let Some(ref m) = main {
                m.queue_drop(id).is_some()
            } else if let Some(agent) = hub.sessions.get(chat_key) {
                agent.inbox().drop_by_id(id).is_some()
            } else {
                false
            };
            if removed {
                format!("🗑️ Kuyruk mesajı <code>#{id}</code> silindi.")
            } else {
                format!("Kuyruk mesajı <code>#{id}</code> bulunamadı.")
            }
        }
        _ => "Usage: <code>/queue [list | clear | drop &lt;id&gt;]</code>".to_string(),
    };

    let _ = hub
        .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
        .await;
}

pub(crate) struct TurnMessage {
    pub(crate) cancel_nonce: String,
    pub(crate) message_id: i64,
    pub(crate) send_seq: u64,
}

/// Sends the `Working...` message carrying the `[Cancel]` button.
pub(crate) async fn post_placeholder(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to_msg_id: i64,
    kind: InteractionKind,
) -> Option<TurnMessage> {
    let cancel_nonce = InteractionStore::generate_nonce();
    let html = "⏳ Working...".to_string();
    match hub
        .send_html(
            principal.chat_id,
            principal.thread_id,
            Some(reply_to_msg_id),
            html.clone(),
            Some(InteractionStore::cancel_keyboard(&cancel_nonce)),
        )
        .await
    {
        Ok(sent) => {
            let send_seq = hub.current_send_seq(principal.chat_id, principal.thread_id);
            let mut allowed_users =
                hub.allowed_users_for_chat(principal.chat_id, principal.thread_id);
            if user_workspace::is_personal(principal) && !allowed_users.contains(&principal.user_id)
            {
                allowed_users.push(principal.user_id);
            }
            hub.interactions.insert(PendingInteraction {
                nonce: cancel_nonce.clone(),
                kind,
                chat_id: principal.chat_id,
                message_id: sent.message_id,
                allowed_users,
                // A Viewer may cancel their own personal turn.
                min_level: principal.level.min(AdminLevel::Operator),
                expires_at: Instant::now() + Duration::from_secs(1800),
                base_html: html,
            });
            Some(TurnMessage {
                cancel_nonce,
                message_id: sent.message_id,
                send_seq,
            })
        }
        Err(err) => {
            eprintln!("[telegram] failed to send working placeholder: {err}");
            None
        }
    }
}

/// Delivers the final turn output to Telegram.
///
/// If no newer bot messages (such as approval cards, `ask_human`, or `telegram_reply` updates)
/// were posted in this chat/thread after the working placeholder, edits the placeholder in place
/// for zero message churn. Otherwise deletes (or collapses) the stale placeholder and sends the
/// final reply as a fresh message at the bottom so approval cards never bury the report.
pub(crate) async fn deliver_turn_output(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to_msg_id: i64,
    turn: Option<&TurnMessage>,
    output: RenderedOutput,
) {
    let relocated = turn.is_some_and(|t| {
        hub.has_newer_message_after(principal.chat_id, principal.thread_id, t.send_seq)
    });
    if relocated && let Some(t) = turn {
        if !matches!(
            hub.delete_message(principal.chat_id, t.message_id).await,
            Ok(true)
        ) {
            let _ = hub
                .edit_html(
                    principal.chat_id,
                    t.message_id,
                    "<i>(Yanıt aşağıda gönderildi ↓)</i>".to_string(),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
        }
    }

    let edit_target = if relocated {
        None
    } else {
        turn.map(|t| t.message_id)
    };

    match output {
        RenderedOutput::Chunks(chunks) => {
            let mut iter = chunks.into_iter();
            if let Some(first) = iter.next() {
                if let Some(placeholder_id) = edit_target {
                    let sent = hub
                        .edit_html(
                            principal.chat_id,
                            placeholder_id,
                            first,
                            Some(InlineKeyboardMarkup::empty()),
                        )
                        .await;
                    log_reply_failure(hub, sent);
                } else {
                    let sent = hub
                        .send_html(
                            principal.chat_id,
                            principal.thread_id,
                            Some(reply_to_msg_id),
                            first,
                            None,
                        )
                        .await;
                    log_reply_failure(hub, sent);
                }
            }
            for chunk in iter {
                let sent = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        Some(reply_to_msg_id),
                        chunk,
                        None,
                    )
                    .await;
                log_reply_failure(hub, sent);
            }
        }
        RenderedOutput::Document {
            caption,
            filename,
            bytes,
        } => {
            if let Some(placeholder_id) = edit_target {
                let edited = hub
                    .edit_html(
                        principal.chat_id,
                        placeholder_id,
                        caption.clone(),
                        Some(InlineKeyboardMarkup::empty()),
                    )
                    .await;
                log_reply_failure(hub, edited);
            }
            let sent = hub
                .send_document(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to_msg_id),
                    Some(&caption),
                    &filename,
                    &bytes,
                )
                .await;
            log_reply_failure(hub, sent);
        }
    }
}

/// A redacted agent event of either route.
trait TurnEvent: Clone + Send + Sync + 'static {
    fn payload(&self) -> &Value;
}

impl TurnEvent for AdminAgentEvent {
    fn payload(&self) -> &Value {
        &self.payload
    }
}

impl TurnEvent for MainEvent {
    fn payload(&self) -> &Value {
        &self.payload
    }
}

/// Mirrors one turn into Telegram until `turn_done`. `agent` resolves its approvals.
///
/// With `post_approvals` the turn posts (and at its end sweeps) the agent's approval cards
/// itself; without it (Main Agent) the always-on forwarder owns them.
async fn stream_turn<E: TurnEvent>(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to_msg_id: i64,
    agent: Arc<AdminAgent>,
    mut events_rx: broadcast::Receiver<E>,
    turn: TurnMessage,
    post_approvals: bool,
) {
    let placeholder_msg_id = turn.message_id;
    let placeholder_send_seq = turn.send_seq;
    let cancel_kb = InteractionStore::cancel_keyboard(&turn.cancel_nonce);
    // Skips what a previous turn may still be flushing.
    let mut started = false;
    let mut accumulated = AgentTextJoiner::default();
    let mut last_edited_text = String::new();
    let mut last_edit = Instant::now();
    let mut typing_tick = tokio::time::interval(TYPING_INTERVAL);
    let mut edit_tick = tokio::time::interval(STREAM_EDIT_INTERVAL);
    let mut turn_error: Option<String> = None;
    let mut blocked_tools: Vec<String> = Vec::new();
    let mut turn_approval_nonces: Vec<String> = Vec::new();

    let allowed_users = hub.allowed_users_for_chat(principal.chat_id, principal.thread_id);

    loop {
        tokio::select! {
            _ = typing_tick.tick() => {
                let _ = hub.send_typing(principal.chat_id, principal.thread_id).await;
            }
            _ = edit_tick.tick() => {
                if !accumulated.is_empty()
                    && accumulated.as_str() != last_edited_text
                    && last_edit.elapsed() >= STREAM_EDIT_INTERVAL
                    && !hub.has_newer_message_after(
                        principal.chat_id,
                        principal.thread_id,
                        placeholder_send_seq,
                    )
                {
                    let preview = render_progress_html(accumulated.as_str(), hub.token_str());
                    if !preview.is_empty() {
                        // Never waits for a rate-limit token: a skipped tick just retries
                        // next time, so progress edits cannot queue ahead of approval cards.
                        let edited = hub
                            .edit_html_if_ready(
                                principal.chat_id,
                                placeholder_msg_id,
                                preview,
                                Some(cancel_kb.clone()),
                            )
                            .await;
                        if !matches!(edited, Ok(None)) {
                            last_edited_text = accumulated.as_str().to_string();
                            last_edit = Instant::now();
                        }
                    }
                }
            }
            ev = events_rx.recv() => {
                match ev {
                    Ok(ev) => {
                        let payload = ev.payload();
                        let kind = payload.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                        started |= kind == "turn_start";
                        if !started {
                            continue;
                        }
                        match kind {
                            "agent" => {
                                if let Some(txt) = payload.get("text").and_then(|v| v.as_str()) {
                                    accumulated.push_text(txt);
                                }
                            }
                            // A tool call splits the reply: the next text starts a paragraph.
                            k if k.starts_with("tool") => accumulated.boundary(),
                            // Main Agent cards belong to the forwarder (`post_approvals == false`).
                            "approval_request" if post_approvals => {
                                let req_id = payload.get("req_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let tool = payload.get("tool").and_then(|v| v.as_str()).unwrap_or("tool");
                                let summary = payload.get("summary").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let required_level = parse_required_level(payload.get("required_level"));
                                if let Some(nonce) = Box::pin(post_agent_approval_card(
                                    hub,
                                    &agent,
                                    principal.chat_id,
                                    principal.thread_id,
                                    Some(reply_to_msg_id),
                                    allowed_users.clone(),
                                    &req_id,
                                    tool,
                                    &summary,
                                    required_level,
                                ))
                                .await
                                {
                                    turn_approval_nonces.push(nonce);
                                }
                            }
                            "approval_resolved" => {
                                if let Some(req_id) = payload.get("req_id").and_then(|v| v.as_str()) {
                                    let allowed = payload.get("allowed").and_then(|v| v.as_bool()).unwrap_or(false);
                                    let by = payload.get("by").and_then(|v| v.as_str()).unwrap_or("operator");
                                    let source = payload.get("source").and_then(|v| v.as_str()).unwrap_or("web");
                                    hub.sync_external_resolution(
                                        ExternalTarget::AgentApproval(req_id),
                                        allowed,
                                        by,
                                        source,
                                    ).await;
                                }
                            }
                            "error" => {
                                if let Some(txt) = payload.get("text").and_then(|v| v.as_str()) {
                                    accumulated.push_line(txt);
                                }
                            }
                            "blocked" => {
                                if let Some(title) = payload.get("title").and_then(|v| v.as_str())
                                    && blocked_tools.len() < 8
                                    && !blocked_tools.iter().any(|t| t == title)
                                {
                                    blocked_tools.push(title.chars().take(120).collect());
                                }
                            }
                            "turn_done" => {
                                let ok = payload.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
                                if !ok {
                                    turn_error = payload.get("error").and_then(|v| v.as_str()).map(ToString::to_string);
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    // Drain any buffered approval resolutions before sweeping leftover turn approval cards.
    while let Ok(ev) = events_rx.try_recv() {
        let payload = ev.payload();
        if payload.get("kind").and_then(|v| v.as_str()) == Some("approval_resolved")
            && let Some(req_id) = payload.get("req_id").and_then(|v| v.as_str())
        {
            let allowed = payload
                .get("allowed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let by = payload
                .get("by")
                .and_then(|v| v.as_str())
                .unwrap_or("operator");
            let source = payload
                .get("source")
                .and_then(|v| v.as_str())
                .unwrap_or("web");
            hub.sync_external_resolution(
                ExternalTarget::AgentApproval(req_id),
                allowed,
                by,
                source,
            )
            .await;
        }
    }

    // Never leave dangling live approval buttons from a finished turn.
    for (chat_id, msg_id, base_html) in hub.interactions.remove_by_nonces(&turn_approval_nonces) {
        let _ = hub
            .edit_html(
                chat_id,
                msg_id,
                format_resolved_card_html(&base_html, "ℹ️ Closed (turn ended)"),
                Some(InlineKeyboardMarkup::empty()),
            )
            .await;
    }

    hub.interactions.remove_nonce(&turn.cancel_nonce);

    let final_raw = if !accumulated.as_str().trim().is_empty() {
        accumulated.into_string()
    } else if let Some(err) = turn_error {
        format!("Agent turn failed: {err}")
    } else if !blocked_tools.is_empty() {
        format_blocked_tools_notice(&blocked_tools)
    } else {
        "(empty response)".to_string()
    };

    let output = render_text(&final_raw, hub.token_str(), false, "agent_response.txt");
    deliver_turn_output(hub, principal, reply_to_msg_id, Some(&turn), output).await;
}

/// Message shown instead of `(empty response)` when every tool call of a turn was
/// rejected by the permission layer and the agent produced no text.
fn format_blocked_tools_notice(blocked: &[String]) -> String {
    format!("⚠️ Araç izin katmanında engellendi: {}", blocked.join(", "))
}

/// Callback toast for a failed action, with secrets removed.
fn callback_error(hub: &TelegramHub, msg: &str) -> String {
    format!("Error: {}", redact_for_telegram(msg, hub.token_str()))
}

/// Logs a final reply Telegram did not accept; the turn is over, so nothing retries it.
pub(crate) fn log_reply_failure<T, E: std::fmt::Display>(hub: &TelegramHub, result: Result<T, E>) {
    if let Err(err) = result {
        let err = redact_for_telegram(&err.to_string(), hub.token_str());
        eprintln!("[telegram] failed to deliver the final reply: {err}");
    }
}

async fn handle_ask_text_reply(hub: &TelegramHub, msg: &Message, principal: &TgPrincipal) -> bool {
    let Some(text) = msg.text.as_deref().map(str::trim) else {
        return false;
    };
    let Some(card) = msg.reply_to_message.as_deref() else {
        return false;
    };
    if text.is_empty()
        || text.starts_with('/')
        || card.chat.id != msg.chat.id
        || user_workspace::is_personal(principal)
    {
        return false;
    }

    let entry = match hub.interactions.try_take_text(
        msg.chat.id,
        card.message_id,
        principal.user_id,
        principal.level,
        Instant::now(),
    ) {
        TakeTextOutcome::Ignored => return false,
        TakeTextOutcome::ButtonsOnly => {
            let _ = hub
                .send_html(
                    msg.chat.id,
                    principal.thread_id,
                    Some(msg.message_id),
                    "Lütfen karttaki seçeneklerden birini kullanın.".into(),
                    None,
                )
                .await;
            return true;
        }
        TakeTextOutcome::Taken(entry) => entry,
    };
    let InteractionKind::Ask { reply, .. } = entry.kind else {
        return false;
    };
    let text: String = redact_for_telegram(text, hub.token_str())
        .chars()
        .take(MAX_ASK_REPLY_CHARS)
        .collect();
    let preview: String = text.chars().take(120).collect();
    let suffix = if preview.len() < text.len() {
        "…"
    } else {
        ""
    };
    let status = format!("✅ Yanıt: <b>{}{suffix}</b>", escape_html(&preview));
    hub.core.audit.ok(
        "tg.ask.answer",
        principal.audit_actor(),
        Some(format!("msg:{}", entry.message_id)),
        json!({ "text": text }),
    );
    let _ = reply.send(HumanAnswer {
        choice: None,
        choice_index: None,
        text: Some(text),
        user_id: principal.user_id,
        user_name: principal.user_name.clone(),
        at_ms: now_ms(),
    });
    let budget = MAX_CHUNK_CHARS - status.chars().count() - 2;
    let base = split_html_preserving_pre(&entry.base_html, budget)
        .into_iter()
        .next()
        .unwrap_or_default();
    let _ = hub
        .edit_html(
            entry.chat_id,
            entry.message_id,
            format!("{base}\n\n{status}"),
            Some(InlineKeyboardMarkup::empty()),
        )
        .await;
    true
}

async fn handle_callback_query(hub: &Arc<TelegramHub>, cb: CallbackQuery, principal: TgPrincipal) {
    let Some(msg) = cb.message.as_ref() else {
        let _ = hub
            .answer_callback(&cb.id, Some("Invalid callback".to_string()), false)
            .await;
        return;
    };
    let data = cb.data.as_deref().unwrap_or("");
    let outcome = hub.interactions.try_take(
        data,
        msg.chat.id,
        msg.message_id,
        principal.user_id,
        principal.level,
        Instant::now(),
    );

    match outcome {
        TakeOutcome::InvalidData => {
            let _ = hub
                .answer_callback(&cb.id, Some("Invalid action".to_string()), false)
                .await;
        }
        TakeOutcome::AlreadyHandled => {
            let _ = hub
                .answer_callback(&cb.id, Some("Already handled".to_string()), false)
                .await;
        }
        TakeOutcome::Unauthorized | TakeOutcome::MessageMismatch => {
            hub.core.audit.denied(
                "tg.callback.denied",
                principal.audit_actor(),
                Some(format!("msg:{}", msg.message_id)),
                json!({ "chat_id": msg.chat.id, "message_id": msg.message_id }),
                "not authorized for this interaction",
            );
            let _ = hub
                .answer_callback(
                    &cb.id,
                    Some("Not authorized for this button".to_string()),
                    true,
                )
                .await;
        }
        TakeOutcome::Expired {
            chat_id,
            message_id,
            base_html,
        } => {
            let _ = hub
                .answer_callback(&cb.id, Some("Expired".to_string()), false)
                .await;
            let _ = hub
                .edit_html(
                    chat_id,
                    message_id,
                    format_resolved_card_html(&base_html, "⌛ Expired"),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
        }
        TakeOutcome::Taken {
            entry,
            choice_index,
        } => {
            if user_workspace::is_personal(&principal)
                && !user_workspace::owns_button(&principal, &entry.kind)
            {
                // Someone else's button: put it back untouched.
                hub.interactions.insert(entry);
                hub.core.audit.denied(
                    "tg.callback.denied",
                    principal.audit_actor(),
                    Some(format!("msg:{}", msg.message_id)),
                    json!({ "chat_id": msg.chat.id, "message_id": msg.message_id }),
                    "not available in a personal workspace",
                );
                let _ = hub
                    .answer_callback(
                        &cb.id,
                        Some("Not authorized for this button".to_string()),
                        true,
                    )
                    .await;
                return;
            }
            resolve_taken_interaction(hub, &cb.id, entry, choice_index, principal).await;
        }
    }
}

async fn resolve_taken_interaction(
    hub: &Arc<TelegramHub>,
    callback_id: &str,
    entry: PendingInteraction,
    choice_index: usize,
    principal: TgPrincipal,
) {
    let user_label = hub.safe_html(&principal.user_name);
    match entry.kind {
        InteractionKind::WorkerApproval {
            approval_id,
            worker_id: _,
            title: _,
        } => {
            let allow = choice_index == 1;
            let res = hub.core.fleet.resolve_approval(
                &approval_id,
                allow,
                ApprovalAuthority::AdminFull,
                principal.audit_actor(),
            );
            match res {
                Ok(true) => {
                    let verb = if allow { "✅ Approved" } else { "❌ Denied" };
                    let _ = hub
                        .answer_callback(callback_id, Some(verb.to_string()), false)
                        .await;
                    let _ = hub
                        .edit_html(
                            entry.chat_id,
                            entry.message_id,
                            format_resolved_card_html(
                                &entry.base_html,
                                &format!("{verb} by {user_label} (telegram)"),
                            ),
                            Some(InlineKeyboardMarkup::empty()),
                        )
                        .await;
                    hub.sync_external_resolution(
                        ExternalTarget::WorkerApproval(&approval_id),
                        allow,
                        &principal.user_name,
                        "telegram",
                    )
                    .await;
                    hub.schedule_approval_card_delete(entry.chat_id, entry.message_id);
                }
                Ok(false) => {
                    hub.interactions
                        .mark_resolved(ExternalTarget::WorkerApproval(&approval_id));
                    let _ = hub
                        .answer_callback(callback_id, Some("Resolved elsewhere".to_string()), false)
                        .await;
                    let _ = hub
                        .edit_html(
                            entry.chat_id,
                            entry.message_id,
                            format_resolved_card_html(&entry.base_html, "ℹ️ Resolved elsewhere"),
                            Some(InlineKeyboardMarkup::empty()),
                        )
                        .await;
                    hub.schedule_approval_card_delete(entry.chat_id, entry.message_id);
                }
                Err((_, msg)) => {
                    let _ = hub
                        .answer_callback(callback_id, Some(callback_error(hub, &msg)), true)
                        .await;
                }
            }
        }
        InteractionKind::Pairing {
            pair_id,
            pair_code,
            fingerprint,
        } => {
            let approve = choice_index == 1;
            if approve {
                match hub.core.approve_pairing(
                    Some(&pair_id),
                    Some(&pair_code),
                    Some(&fingerprint),
                    None,
                    &principal.user_name,
                    "telegram",
                ) {
                    Ok((view, _)) => {
                        hub.interactions
                            .mark_resolved(ExternalTarget::Pairing(&pair_id));
                        let _ = hub
                            .answer_callback(callback_id, Some("✅ Paired".to_string()), false)
                            .await;
                        let _ = hub
                            .edit_html(
                                entry.chat_id,
                                entry.message_id,
                                format_resolved_card_html(
                                    &entry.base_html,
                                    &format!(
                                        "✅ Paired as <code>{}</code> by {user_label} (telegram)",
                                        hub.safe_html(&view.id),
                                    ),
                                ),
                                Some(InlineKeyboardMarkup::empty()),
                            )
                            .await;
                        hub.sync_external_resolution(
                            ExternalTarget::Pairing(&pair_id),
                            true,
                            &principal.user_name,
                            "telegram",
                        )
                        .await;
                        hub.schedule_approval_card_delete(entry.chat_id, entry.message_id);
                    }
                    Err((status, msg)) => {
                        let cb_text = if status == 404 || status == 410 {
                            "Resolved elsewhere".to_string()
                        } else {
                            callback_error(hub, &msg)
                        };
                        let _ = hub
                            .answer_callback(
                                callback_id,
                                Some(cb_text),
                                status != 404 && status != 410,
                            )
                            .await;
                        let _ = hub
                            .edit_html(
                                entry.chat_id,
                                entry.message_id,
                                format!("{}\n\nℹ️ Resolved elsewhere", entry.base_html),
                                Some(InlineKeyboardMarkup::empty()),
                            )
                            .await;
                    }
                }
            } else {
                match hub
                    .core
                    .deny_pairing(&pair_id, &principal.user_name, "telegram")
                {
                    Ok(_) => {
                        let _ = hub
                            .answer_callback(callback_id, Some("❌ Denied".to_string()), false)
                            .await;
                        let _ = hub
                            .edit_html(
                                entry.chat_id,
                                entry.message_id,
                                format!(
                                    "{}\n\n❌ Denied by {user_label} (telegram)",
                                    entry.base_html
                                ),
                                Some(InlineKeyboardMarkup::empty()),
                            )
                            .await;
                        hub.schedule_approval_card_delete(entry.chat_id, entry.message_id);
                    }
                    Err(_) => {
                        let _ = hub
                            .answer_callback(
                                callback_id,
                                Some("Resolved elsewhere".to_string()),
                                false,
                            )
                            .await;
                        let _ = hub
                            .edit_html(
                                entry.chat_id,
                                entry.message_id,
                                format!("{}\n\nℹ️ Resolved elsewhere", entry.base_html),
                                Some(InlineKeyboardMarkup::empty()),
                            )
                            .await;
                    }
                }
            }
        }
        InteractionKind::Enrollment { worker_id } => {
            let approve = choice_index == 1;
            if approve {
                match hub.core.approve_worker_by(&worker_id, &principal.user_name) {
                    Ok((_, true)) => {
                        hub.interactions
                            .mark_resolved(ExternalTarget::Enrollment(&worker_id));
                        hub.core.audit.ok(
                            "worker.approve",
                            principal.audit_actor(),
                            Some(worker_id.clone()),
                            json!({ "source": "telegram" }),
                        );
                        let _ = hub
                            .answer_callback(callback_id, Some("✅ Approved".to_string()), false)
                            .await;
                        let _ = hub
                            .edit_html(
                                entry.chat_id,
                                entry.message_id,
                                format_resolved_card_html(
                                    &entry.base_html,
                                    &format!("✅ Approved by {user_label} (telegram)"),
                                ),
                                Some(InlineKeyboardMarkup::empty()),
                            )
                            .await;
                        hub.sync_external_resolution(
                            ExternalTarget::Enrollment(&worker_id),
                            true,
                            &principal.user_name,
                            "telegram",
                        )
                        .await;
                        hub.schedule_approval_card_delete(entry.chat_id, entry.message_id);
                    }
                    Ok((_, false)) => {
                        let _ = hub
                            .answer_callback(
                                callback_id,
                                Some("Resolved elsewhere".to_string()),
                                false,
                            )
                            .await;
                        let _ = hub
                            .edit_html(
                                entry.chat_id,
                                entry.message_id,
                                format!("{}\n\nℹ️ Resolved elsewhere", entry.base_html),
                                Some(InlineKeyboardMarkup::empty()),
                            )
                            .await;
                    }
                    Err((_, msg)) => {
                        let _ = hub
                            .answer_callback(callback_id, Some(callback_error(hub, &msg)), true)
                            .await;
                        let _ = hub
                            .edit_html(
                                entry.chat_id,
                                entry.message_id,
                                format!("{}\n\nℹ️ Resolved elsewhere", entry.base_html),
                                Some(InlineKeyboardMarkup::empty()),
                            )
                            .await;
                    }
                }
            } else {
                match hub.core.reject_worker_by(&worker_id, &principal.user_name) {
                    Ok(()) => {
                        hub.core.audit.ok(
                            "worker.reject",
                            principal.audit_actor(),
                            Some(worker_id.clone()),
                            json!({ "source": "telegram" }),
                        );
                        let _ = hub
                            .answer_callback(callback_id, Some("❌ Rejected".to_string()), false)
                            .await;
                        let _ = hub
                            .edit_html(
                                entry.chat_id,
                                entry.message_id,
                                format!(
                                    "{}\n\n❌ Rejected by {user_label} (telegram)",
                                    entry.base_html
                                ),
                                Some(InlineKeyboardMarkup::empty()),
                            )
                            .await;
                        hub.schedule_approval_card_delete(entry.chat_id, entry.message_id);
                    }
                    Err(_) => {
                        let _ = hub
                            .answer_callback(
                                callback_id,
                                Some("Resolved elsewhere".to_string()),
                                false,
                            )
                            .await;
                        let _ = hub
                            .edit_html(
                                entry.chat_id,
                                entry.message_id,
                                format!("{}\n\nℹ️ Resolved elsewhere", entry.base_html),
                                Some(InlineKeyboardMarkup::empty()),
                            )
                            .await;
                    }
                }
            }
        }
        InteractionKind::AgentApproval {
            agent,
            req_id,
            summary: _,
        } => {
            let allow = choice_index == 1;
            let outcome =
                agent.approve_with_source(&req_id, allow, &principal.admin_principal(), "telegram");
            match outcome {
                ApproveOutcome::Resolved => {
                    let verb = if allow { "✅ Approved" } else { "❌ Denied" };
                    let _ = hub
                        .answer_callback(callback_id, Some(verb.to_string()), false)
                        .await;
                    let _ = hub
                        .edit_html(
                            entry.chat_id,
                            entry.message_id,
                            format_resolved_card_html(
                                &entry.base_html,
                                &format!("{verb} by {user_label} (telegram)"),
                            ),
                            Some(InlineKeyboardMarkup::empty()),
                        )
                        .await;
                    hub.sync_external_resolution(
                        ExternalTarget::AgentApproval(&req_id),
                        allow,
                        &principal.user_name,
                        "telegram",
                    )
                    .await;
                    hub.schedule_approval_card_delete(entry.chat_id, entry.message_id);
                }
                ApproveOutcome::Unknown => {
                    hub.interactions
                        .mark_resolved(ExternalTarget::AgentApproval(&req_id));
                    let _ = hub
                        .answer_callback(callback_id, Some("Resolved elsewhere".to_string()), false)
                        .await;
                    let _ = hub
                        .edit_html(
                            entry.chat_id,
                            entry.message_id,
                            format_resolved_card_html(&entry.base_html, "ℹ️ Resolved elsewhere"),
                            Some(InlineKeyboardMarkup::empty()),
                        )
                        .await;
                    hub.schedule_approval_card_delete(entry.chat_id, entry.message_id);
                }
                ApproveOutcome::Forbidden { required } => {
                    let _ = hub
                        .answer_callback(
                            callback_id,
                            Some(format!("Requires {}", required.as_str())),
                            true,
                        )
                        .await;
                }
            }
        }
        InteractionKind::Confirm { action, summary } => {
            if choice_index != 1 {
                if let PendingAction::BindUser {
                    user_id,
                    ref username_lc,
                } = action
                {
                    acl_cmd::reject_binding(hub, &principal, user_id, username_lc);
                }
                let _ = hub
                    .answer_callback(callback_id, Some("Aborted".to_string()), false)
                    .await;
                let _ = hub
                    .edit_html(
                        entry.chat_id,
                        entry.message_id,
                        format!("{}\n\n🛑 Aborted by {user_label}", entry.base_html),
                        Some(InlineKeyboardMarkup::empty()),
                    )
                    .await;
                return;
            }
            let _ = hub
                .answer_callback(
                    callback_id,
                    Some("Confirmed, running...".to_string()),
                    false,
                )
                .await;
            let _ = hub
                .edit_html(
                    entry.chat_id,
                    entry.message_id,
                    format!(
                        "{}\n\n✅ Confirmed by {user_label} — running...",
                        entry.base_html
                    ),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
            let hub_clone = Arc::clone(hub);
            tokio::spawn(async move {
                boxed(|| {
                    execute_confirmed_action(
                        &hub_clone,
                        action,
                        summary,
                        principal,
                        entry.chat_id,
                        entry.message_id,
                    )
                })
                .await;
            });
        }
        InteractionKind::Provision { id, params_hash } => {
            let approve = choice_index == 1;
            let decided = hub.core.fleet.provision.decide(
                &hub.core,
                &id,
                approve,
                Some(&params_hash),
                principal.audit_actor(),
                "telegram",
            );
            match decided {
                Ok(_) => {
                    hub.interactions
                        .mark_resolved(ExternalTarget::Provision(&id));
                    let verb = if approve {
                        "✅ Approved"
                    } else {
                        "❌ Denied"
                    };
                    let _ = hub
                        .answer_callback(callback_id, Some(verb.to_string()), false)
                        .await;
                    // The secret is only ever claimed by an Admin bearer client (e.g. Neovim).
                    let next = if approve {
                        let id = hub.safe_html(&id);
                        format!(
                            "\nApproved. Claim with <code>/provision claim {id}</code> in \
                             Neovim within 15 min."
                        )
                    } else {
                        String::new()
                    };
                    let _ = hub
                        .edit_html(
                            entry.chat_id,
                            entry.message_id,
                            format_resolved_card_html(
                                &entry.base_html,
                                &format!("{verb} by {user_label} (telegram){next}"),
                            ),
                            Some(InlineKeyboardMarkup::empty()),
                        )
                        .await;
                    hub.sync_external_resolution(
                        ExternalTarget::Provision(&id),
                        approve,
                        &principal.user_name,
                        "telegram",
                    )
                    .await;
                    if !approve {
                        hub.schedule_approval_card_delete(entry.chat_id, entry.message_id);
                    }
                }
                Err((_, msg)) => {
                    let _ = hub
                        .answer_callback(callback_id, Some(callback_error(hub, &msg)), true)
                        .await;
                    let _ = hub
                        .edit_html(
                            entry.chat_id,
                            entry.message_id,
                            format!("{}\n\nℹ️ {}", entry.base_html, hub.safe_html(&msg)),
                            Some(InlineKeyboardMarkup::empty()),
                        )
                        .await;
                }
            }
        }
        InteractionKind::MainCancel => {
            let _ = hub
                .answer_callback(callback_id, Some("Cancelling...".to_string()), false)
                .await;
            if let Some(main) = hub.core.fleet.main_hub() {
                main.cancel().await;
            }
            let _ = hub
                .edit_html(
                    entry.chat_id,
                    entry.message_id,
                    format!("🛑 Cancelled by {user_label}"),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
        }
        InteractionKind::Cancel { chat_id, thread_id } => {
            let _ = hub
                .answer_callback(callback_id, Some("Cancelling...".to_string()), false)
                .await;
            let _ = hub.sessions.cancel((chat_id, thread_id)).await;
            let _ = hub.cancel_project_task((chat_id, thread_id));
            let _ = hub
                .edit_html(
                    entry.chat_id,
                    entry.message_id,
                    format!("🛑 Cancelled by {user_label}"),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
        }
        InteractionKind::Ask { options, reply, .. } => {
            let Some(choice) = options.get(choice_index).cloned() else {
                let _ = hub
                    .answer_callback(callback_id, Some("Invalid option".to_string()), false)
                    .await;
                return;
            };
            let _ = hub
                .answer_callback(callback_id, Some(format!("Selected: {choice}")), false)
                .await;
            let _ = hub
                .edit_html(
                    entry.chat_id,
                    entry.message_id,
                    format!(
                        "{}\n\n✅ Selected <b>{}</b> by {user_label}",
                        entry.base_html,
                        hub.safe_html(&choice)
                    ),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
            let _ = reply.send(HumanAnswer {
                choice: Some(choice),
                choice_index: Some(choice_index),
                text: None,
                user_id: principal.user_id,
                user_name: principal.user_name,
                at_ms: now_ms(),
            });
        }
    }
}

async fn execute_confirmed_action(
    hub: &Arc<TelegramHub>,
    action: PendingAction,
    _summary: String,
    principal: TgPrincipal,
    chat_id: i64,
    reply_to_msg_id: i64,
) {
    match action {
        action @ (PendingAction::ChannelToken { .. }
        | PendingAction::AllowUser { .. }
        | PendingAction::RevokeUser { .. }
        | PendingAction::RevokeChat { .. }
        | PendingAction::BindUser { .. }) => {
            // `None`: silently refused.
            if let Some(html) = acl_cmd::execute_acl_action(hub, &principal, action).await {
                let _ = hub
                    .send_html(
                        chat_id,
                        principal.thread_id,
                        Some(reply_to_msg_id),
                        html,
                        None,
                    )
                    .await;
            }
        }
        PendingAction::Account(account_action) => {
            let text = accounts::execute_account_action(hub, &principal, account_action).await;
            let _ = hub
                .send_html(
                    chat_id,
                    principal.thread_id,
                    Some(reply_to_msg_id),
                    hub.safe_html(&text),
                    None,
                )
                .await;
        }
        PendingAction::RoleCandidates { args } => {
            let text = role_cmd::execute_role_action(hub, &principal, args).await;
            let _ = hub
                .send_html(
                    chat_id,
                    principal.thread_id,
                    Some(reply_to_msg_id),
                    hub.safe_html(&text),
                    None,
                )
                .await;
        }
        PendingAction::HarnessSetting { key, value_json } => {
            let text =
                settings_cmd::execute_settings_action(hub, &principal, key, value_json).await;
            let _ = hub
                .send_html(
                    chat_id,
                    principal.thread_id,
                    Some(reply_to_msg_id),
                    hub.safe_html(&text),
                    None,
                )
                .await;
        }
        PendingAction::Update(mode) => {
            let text = update_cmd::execute_update(hub, &principal, mode).await;
            let _ = hub
                .send_html(
                    chat_id,
                    principal.thread_id,
                    Some(reply_to_msg_id),
                    hub.safe_html(&text),
                    None,
                )
                .await;
        }
        PendingAction::YoloEnable { target, ttl_mins } => {
            // `None`: silently refused.
            if let Some(html) = yolo_cmd::execute_yolo_enable(hub, &principal, target, ttl_mins) {
                let _ = hub
                    .send_html(
                        chat_id,
                        principal.thread_id,
                        Some(reply_to_msg_id),
                        html,
                        None,
                    )
                    .await;
            }
        }
        PendingAction::MainModeFullAuto => {
            if !(principal.level >= AdminLevel::Admin && principal.chat_id > 0) {
                hub.core.audit.denied(
                    "tg.denied",
                    principal.audit_actor(),
                    None,
                    json!({
                        "command": "mode",
                        "mode": "full-auto",
                        "stage": "confirm",
                        "chat_id": principal.chat_id,
                    }),
                    "admin + private chat required",
                );
                return;
            }
            hub.bump_yolo_main_gen();
            let html = match hub.core.fleet.main_hub() {
                None => "❌ The Main Agent is not running.".to_string(),
                Some(main) => match main.set_approval_mode_by(
                    MainApprovalMode::FullAuto,
                    Some(principal.admin_principal()),
                ) {
                    Ok(()) => {
                        hub.core.audit.ok(
                            "tg.main.mode",
                            principal.audit_actor(),
                            None,
                            json!({ "mode": MainApprovalMode::FullAuto }),
                        );
                        "✅ Main Agent mode: <b>full-auto</b>\n\
                         ℹ️ Active until changed or server restart. Use <code>/mode main ask</code> to disable."
                            .to_string()
                    }
                    Err(err) => format!(
                        "❌ Could not save the mode: {}",
                        hub.safe_html(&format!("{err:#}"))
                    ),
                },
            };
            let _ = hub
                .send_html(
                    chat_id,
                    principal.thread_id,
                    Some(reply_to_msg_id),
                    html,
                    None,
                )
                .await;
        }
        PendingAction::ExecCmd { worker_id, command } => {
            let Some(worker) = hub.core.fleet.worker(&worker_id) else {
                let _ = hub
                    .send_html(
                        chat_id,
                        principal.thread_id,
                        Some(reply_to_msg_id),
                        format!(
                            "❌ Worker <code>{}</code> is not online.",
                            hub.safe_html(&worker_id)
                        ),
                        None,
                    )
                    .await;
                return;
            };
            hub.core.audit.ok(
                "tg.exec",
                principal.audit_actor(),
                Some(worker_id.clone()),
                json!({ "command": command }),
            );
            let mut exec = hub.core.fleet.start_exec(
                &worker,
                ExecRequest {
                    command: command.clone(),
                    cwd: None,
                    timeout_ms: EXEC_TIMEOUT_MS,
                    max_bytes: EXEC_MAX_BYTES,
                },
            );
            let mut output = String::new();
            while let Some(ev) = exec.events.recv().await {
                if let ExecEvent::Out { data, .. } = ev {
                    output.push_str(&String::from_utf8_lossy(&data));
                }
            }
            let status_line = match exec.done.await {
                Ok(res) => format!(
                    "worker={} status={} exit_code={:?} ({}ms)\n",
                    worker_id, res.status, res.exit_code, res.duration_ms
                ),
                Err(_) => format!("worker={worker_id} exec ended unexpectedly\n"),
            };
            let full = format!("{status_line}{output}");
            let _ = hub
                .send_rendered(
                    chat_id,
                    principal.thread_id,
                    Some(reply_to_msg_id),
                    &full,
                    false,
                    true,
                    &format!("exec_{worker_id}.txt"),
                )
                .await;
        }
        PendingAction::RunTask { worker_id, task } => {
            hub.core.audit.ok(
                "tg.run",
                principal.audit_actor(),
                Some(worker_id.clone()),
                json!({ "task_len": task.len() }),
            );
            let req = PromptRequest {
                selector: worker_id.clone(),
                prompt: task,
                backend: None,
                model: None,
                reasoning: None,
                timeout_secs: RUN_TIMEOUT_SECS,
                queue_secs: 0,
                show_thoughts: false,
                advisor: None,
                resume_session: None,
            };
            match hub
                .core
                .fleet
                .start_prompt(&req, TaskOwner::Admin(0), None, None)
                .await
            {
                Ok(mut handle) => {
                    let mut events = handle.take_events();
                    let mut collected = String::new();
                    let drain = tokio::spawn(async move {
                        while let Some(ev) = events.recv().await {
                            if let Some(txt) = ev.get("text").and_then(|v| v.as_str()) {
                                collected.push_str(txt);
                            }
                        }
                        collected
                    });
                    let wait_res = handle.wait().await;
                    let text_out = drain.await.unwrap_or_default();
                    let final_text = match wait_res {
                        Ok(val) => {
                            let task_id = val.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
                            let stop = val
                                .get("stop_reason")
                                .and_then(|v| v.as_str())
                                .unwrap_or("done");
                            if text_out.trim().is_empty() {
                                format!("Task {task_id} on {worker_id} finished ({stop}).")
                            } else {
                                format!("Task {task_id} ({stop}):\n{text_out}")
                            }
                        }
                        Err((_, msg)) => format!("Task on {worker_id} failed: {msg}"),
                    };
                    let _ = hub
                        .send_rendered(
                            chat_id,
                            principal.thread_id,
                            Some(reply_to_msg_id),
                            &final_text,
                            false,
                            false,
                            &format!("run_{worker_id}.txt"),
                        )
                        .await;
                }
                Err((_, msg)) => {
                    let _ = hub
                        .send_html(
                            chat_id,
                            principal.thread_id,
                            Some(reply_to_msg_id),
                            format!(
                                "❌ Failed to start task on <code>{}</code>: {}",
                                safe_html(&worker_id, hub.token_str()),
                                safe_html(&msg, hub.token_str()),
                            ),
                            None,
                        )
                        .await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group_msg(text: &str) -> Message {
        serde_json::from_value(json!({
            "message_id": 1,
            "chat": { "id": -100, "type": "supergroup" },
            "text": text,
        }))
        .unwrap()
    }

    #[test]
    fn mention_gate_matches_whole_words_only() {
        let addressed =
            |text: &str| is_addressed_to_bot(&group_msg(text), Some(999), Some("mh_bot"));
        for yes in [
            "@mh_bot hi",
            "@MH_Bot hi",
            "selam @mh_bot.",
            "(@mh_bot)",
            "/status",
            "/status@MH_BOT",
            "şğ 🚀@mh_bot🚀",
        ] {
            assert!(addressed(yes), "{yes}");
        }
        for no in [
            "@mh_bot_evil hi",
            "x@mh_bot.com",
            "mail @mh_bot.com",
            "@mh_botç",
            "@mh_bo🚀",
            "/status@other_bot @mh_bot",
            "hello",
            "/",
        ] {
            assert!(!addressed(no), "{no}");
        }
        let dm: Message = serde_json::from_value(json!({
            "message_id": 1,
            "chat": { "id": 5, "type": "private" },
            "text": "hello",
        }))
        .unwrap();
        assert!(is_addressed_to_bot(&dm, None, None));
        // Without a known identity, mentions stay closed.
        assert!(!is_addressed_to_bot(&group_msg("@mh_bot hi"), None, None));
        assert!(!is_addressed_to_bot(
            &group_msg("/status@mh_bot"),
            None,
            None
        ));
    }

    #[test]
    fn reply_to_bot_is_addressed() {
        let reply = |id: i64| -> Message {
            serde_json::from_value(json!({
                "message_id": 2,
                "chat": { "id": -100, "type": "supergroup" },
                "text": "and this?",
                "reply_to_message": {
                    "message_id": 1,
                    "chat": { "id": -100, "type": "supergroup" },
                    "from": { "id": id, "is_bot": true },
                },
            }))
            .unwrap()
        };
        assert!(is_addressed_to_bot(&reply(999), Some(999), None));
        assert!(!is_addressed_to_bot(&reply(998), Some(999), None));
    }

    #[test]
    fn mention_stripping_is_utf8_safe() {
        let strip = |text: &str| strip_bot_mention(text, Some("mh_bot"));
        assert_eq!(strip("@mh_bot diski kontrol et"), "diski kontrol et");
        assert_eq!(
            strip("lütfen @MH_BOT şu işi 🚀 yap"),
            "lütfen şu işi 🚀 yap"
        );
        assert_eq!(strip("🚀@mh_bot ığ @mh_bot"), "🚀 ığ");
        assert_eq!(strip("x@mh_bot.com kalsın"), "x@mh_bot.com kalsın");
        assert_eq!(strip("@mh_bot"), "");
    }

    #[test]
    fn command_levels() {
        let level = |text: &str| {
            let msg: Message = serde_json::from_value(json!({
                "message_id": 1,
                "chat": { "id": 1, "type": "private" },
                "text": text,
            }))
            .unwrap();
            required_level(&parse_message_command(&msg, None, None))
        };
        assert_eq!(level("/status"), AdminLevel::Viewer);
        assert_eq!(level("/exec w ls"), AdminLevel::Admin);
        assert_eq!(level("/run w task"), AdminLevel::Admin);
        assert_eq!(level("hello"), AdminLevel::Operator);
        for admin in [
            "/mode main auto-all",
            "/accounts list",
            "/update",
            "/yolo main",
            "/approvals",
            "/channel-token",
            "/allow-user 5",
            "/user_token",
            "/user_agent",
        ] {
            assert_eq!(level(admin), AdminLevel::Admin, "{admin}");
        }
    }

    #[test]
    fn blocked_tools_notice_replaces_empty_response() {
        let msg = format_blocked_tools_notice(&["Bash".to_string(), "Read".to_string()]);
        assert_eq!(msg, "⚠️ Araç izin katmanında engellendi: Bash, Read");
        assert!(!msg.contains("(empty response)"));
    }

    #[test]
    fn parse_project_command_variants() {
        for (text, expected) in [
            ("/project net proj-a on", "net proj-a on"),
            ("/project@mybot podman proj-a ask", "podman proj-a ask"),
            ("/project", ""),
        ] {
            let msg: Message = serde_json::from_value(json!({
                "message_id": 1,
                "chat": { "id": 1, "type": "private" },
                "text": text,
            }))
            .unwrap();
            assert_eq!(
                parse_message_command(&msg, Some("mybot"), None),
                ParsedCommand::Project {
                    args: expected.to_string()
                },
                "{text}"
            );
        }
    }

    #[test]
    fn parse_mode_command_variants() {
        for (text, expected) in [
            ("/mode", ""),
            ("/mode main auto-safe", "main auto-safe"),
            ("/mode mini-harness auto-all 60", "mini-harness auto-all 60"),
            ("/mode@mybot mini-harness ask", "mini-harness ask"),
        ] {
            let msg: Message = serde_json::from_value(json!({
                "message_id": 1,
                "chat": { "id": 1, "type": "private" },
                "text": text,
            }))
            .unwrap();
            assert_eq!(
                parse_message_command(&msg, Some("mybot"), None),
                ParsedCommand::Mode {
                    args: expected.to_string()
                },
                "{text}"
            );
        }
    }

    #[test]
    fn parse_yolo_command_variants() {
        for (text, expected) in [
            ("/yolo proj-a", "proj-a"),
            ("/yolo main 60", "main 60"),
            ("/yolo@mybot proj-a off", "proj-a off"),
            ("/dangerously-skip-permissions proj-a 45", "proj-a 45"),
            ("/dangerously-skip-permissions@mybot main off", "main off"),
        ] {
            let msg: Message = serde_json::from_value(json!({
                "message_id": 1,
                "chat": { "id": 1, "type": "private" },
                "text": text,
            }))
            .unwrap();
            assert_eq!(
                parse_message_command(&msg, Some("mybot"), None),
                ParsedCommand::Yolo {
                    args: expected.to_string()
                },
                "{text}"
            );
        }
    }

    #[test]
    fn mention_only_reply_to_text_or_media_is_not_dropped() {
        let reply_text: Message = serde_json::from_value(json!({
            "message_id": 2,
            "chat": { "id": -100, "type": "supergroup" },
            "text": "@mh_bot",
            "reply_to_message": {
                "message_id": 1,
                "chat": { "id": -100, "type": "supergroup" },
                "from": { "id": 7, "first_name": "Alice" },
                "text": "bu hata ne?",
            },
        }))
        .unwrap();
        assert_eq!(
            parse_message_command(&reply_text, Some("mh_bot"), Some(999)),
            ParsedCommand::Ask {
                prompt: String::new()
            }
        );

        let reply_gif: Message = serde_json::from_value(json!({
            "message_id": 3,
            "chat": { "id": -100, "type": "supergroup" },
            "text": "@mh_bot",
            "reply_to_message": {
                "message_id": 1,
                "chat": { "id": -100, "type": "supergroup" },
                "animation": { "file_id": "G1", "file_unique_id": "ug1", "duration": 2 },
            },
        }))
        .unwrap();
        assert_eq!(
            parse_message_command(&reply_gif, Some("mh_bot"), Some(999)),
            ParsedCommand::Ask {
                prompt: String::new()
            }
        );

        // Plain @mention with no reply and no media is still ignored.
        assert_eq!(
            parse_message_command(&group_msg("@mh_bot"), Some("mh_bot"), Some(999)),
            ParsedCommand::Ignore
        );

        // Replying with a slash command to a media message still executes the command.
        let reply_cmd: Message = serde_json::from_value(json!({
            "message_id": 4,
            "chat": { "id": -100, "type": "supergroup" },
            "text": "/status",
            "reply_to_message": {
                "message_id": 1,
                "chat": { "id": -100, "type": "supergroup" },
                "animation": { "file_id": "G1", "file_unique_id": "ug1", "duration": 2 },
            },
        }))
        .unwrap();
        assert_eq!(
            parse_message_command(&reply_cmd, Some("mh_bot"), Some(999)),
            ParsedCommand::Status
        );

        let assembled = assemble_prompt(
            "bunu açıkla",
            &reply_text,
            "\n\n<data type=\"attachment\" name=\"a\">x</data>",
        );
        assert!(
            assembled.starts_with("bunu açıkla\n\n<data type=\"quoted_message\" name=\"Alice\">")
        );
        assert!(assembled.contains("bu hata ne?"));
        assert!(assembled.ends_with("<data type=\"attachment\" name=\"a\">x</data>"));
    }

    #[test]
    fn parse_bugs_command_and_permissions() {
        let parse = |text: &str| {
            let msg: Message = serde_json::from_value(json!({
                "message_id": 1,
                "chat": { "id": 1, "type": "private" },
                "text": text,
            }))
            .unwrap();
            parse_message_command(&msg, Some("mybot"), None)
        };
        for (text, expected) in [
            ("/bugs", ""),
            ("/bugs list open", "list open"),
            ("/bugs@mybot show bug_1", "show bug_1"),
            ("/bugs fix bug_1", "fix bug_1"),
            ("/bugs close bug_1 dup", "close bug_1 dup"),
            ("/bugs auto on", "auto on"),
        ] {
            let cmd = parse(text);
            assert_eq!(
                cmd,
                ParsedCommand::Bugs {
                    args: expected.to_string()
                },
                "{text}"
            );
            assert_eq!(cmd.spec().map(|s| s.name), Some("bugs"));
        }

        let viewer = TgPrincipal {
            user_id: 1,
            user_name: "v".into(),
            chat_id: 1,
            thread_id: None,
            level: AdminLevel::Viewer,
            toolset: harness_core::tools::Toolset::All,
            static_admin: false,
        };
        let operator = TgPrincipal {
            level: AdminLevel::Operator,
            ..viewer.clone()
        };
        let static_admin_group = TgPrincipal {
            chat_id: -100,
            level: AdminLevel::Operator,
            static_admin: true,
            ..viewer.clone()
        };
        let admin_dm = TgPrincipal {
            level: AdminLevel::Admin,
            ..viewer.clone()
        };

        for read_cmd in [
            parse("/bugs"),
            parse("/bugs list open"),
            parse("/bugs show bug_1"),
        ] {
            assert_eq!(required_level(&read_cmd), AdminLevel::Operator);
            assert!(!command_allowed(&read_cmd, &viewer));
            assert!(command_allowed(&read_cmd, &operator));
            assert!(command_allowed(&read_cmd, &static_admin_group));
            assert!(command_allowed(&read_cmd, &admin_dm));
        }

        for admin_cmd in [
            parse("/bugs fix bug_1"),
            parse("/bugs close bug_1 reason"),
            parse("/bugs auto on"),
        ] {
            assert_eq!(required_level(&admin_cmd), AdminLevel::Admin);
            assert!(!command_allowed(&admin_cmd, &viewer));
            assert!(!command_allowed(&admin_cmd, &operator));
            assert!(command_allowed(&admin_cmd, &static_admin_group));
            assert!(command_allowed(&admin_cmd, &admin_dm));
        }
    }
}
