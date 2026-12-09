//! Command routing, step-up confirmation, callback resolution, and agent streaming for Telegram.

use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_core::permission::PermissionMode;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::admin::agent::{AdminAgent, AdminAgentEvent, ApproveOutcome};
use crate::fleet::server::{ApprovalAuthority, ExecEvent, ExecRequest, PromptRequest, TaskOwner};
use crate::fleet::store_util::now_unix;
use crate::fleet::task_history::TaskQuery;
use crate::fleet::tokens::AdminLevel;
use crate::main_agent::{MainAgentHub, MainApprovalMode, MainEvent};
use crate::projects::ProjectPermission;
use crate::telegram::TelegramHub;
use crate::telegram::accounts;
use crate::telegram::auth::TgPrincipal;
use crate::telegram::config::TelegramRoute;
use crate::telegram::interact::{
    ExternalTarget, HumanAnswer, InteractionKind, InteractionStore, PendingAction,
    PendingInteraction, STEP_UP_CONFIRM_TTL, TakeOutcome, now_ms,
};
use crate::telegram::media;
use crate::telegram::render::{
    RenderedOutput, escape_html, redact_for_telegram, render_progress_html, render_text, safe_html,
};
use crate::telegram::types::{CallbackQuery, InlineKeyboardMarkup, Message, Update};
use crate::telegram::update_cmd;

const STREAM_EDIT_INTERVAL: Duration = Duration::from_millis(1500);
const TYPING_INTERVAL: Duration = Duration::from_secs(4);
const EXEC_TIMEOUT_MS: u64 = 60_000;
const EXEC_MAX_BYTES: u64 = 64 * 1024;
const RUN_TIMEOUT_SECS: u64 = 600;
/// Longest `/mode` TTL (30 days).
const MODE_MAX_TTL_MINS: u64 = 43_200;
const MODE_USAGE: &str = "<code>/mode main &lt;ask|auto-safe|auto-all&gt;</code>\n\
    <code>/mode &lt;project_id&gt; &lt;ask|auto-read|plan|auto-all&gt; [ttl_dakika]</code>";

/// Parsed command or agent prompt extracted from an authorized Telegram [`Message`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedCommand {
    Status,
    Workers { group: Option<String> },
    Tasks,
    Task { id: String },
    Approvals,
    Token,
    Cancel,
    Mode { args: String },
    Accounts { args: String },
    Update { args: String },
    Run { worker_id: String, task: String },
    Exec { worker_id: String, command: String },
    Ask { prompt: String },
    Ignore,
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
    let raw = msg
        .text
        .as_deref()
        .or(msg.caption.as_deref().filter(|_| has_media))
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
        .filter(|rest| !has_media || rest.starts_with("ask"))
    {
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
        return match cmd.as_str() {
            "status" => ParsedCommand::Status,
            "workers" => ParsedCommand::Workers {
                group: (!rest.is_empty()).then(|| rest.to_string()),
            },
            "tasks" => ParsedCommand::Tasks,
            "task" => ParsedCommand::Task {
                id: rest.to_string(),
            },
            "approvals" => ParsedCommand::Approvals,
            "token" | "tokens" => ParsedCommand::Token,
            "cancel" => ParsedCommand::Cancel,
            "mode" => ParsedCommand::Mode {
                args: rest.trim().to_string(),
            },
            "accounts" => ParsedCommand::Accounts {
                args: rest.trim().to_string(),
            },
            "update" => ParsedCommand::Update {
                args: rest.trim().to_string(),
            },
            "run" => {
                let mut parts = rest.splitn(2, char::is_whitespace);
                let worker_id = parts.next().unwrap_or("").trim().to_string();
                let task = parts.next().unwrap_or("").trim().to_string();
                ParsedCommand::Run { worker_id, task }
            }
            "exec" => {
                let mut parts = rest.splitn(2, char::is_whitespace);
                let worker_id = parts.next().unwrap_or("").trim().to_string();
                let command = parts.next().unwrap_or("").trim().to_string();
                ParsedCommand::Exec { worker_id, command }
            }
            "ask" => {
                if rest.is_empty() {
                    ParsedCommand::Ignore
                } else {
                    ParsedCommand::Ask {
                        prompt: rest.to_string(),
                    }
                }
            }
            _ => ParsedCommand::Ignore,
        };
    }

    if is_group {
        if let Some(bn) = bot_username {
            let mention = format!("@{bn}");
            let lower = raw.to_ascii_lowercase();
            let mention_lower = mention.to_ascii_lowercase();
            if lower.contains(&mention_lower) {
                let cleaned = strip_case_insensitive(raw, &mention).trim().to_string();
                if cleaned.is_empty() {
                    return ParsedCommand::Ignore;
                }
                return ParsedCommand::Ask { prompt: cleaned };
            }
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

fn strip_case_insensitive(input: &str, needle: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    if let Some(pos) = lower.find(&needle_lower) {
        let mut out = String::with_capacity(input.len());
        out.push_str(&input[..pos]);
        out.push_str(&input[pos + needle.len()..]);
        out
    } else {
        input.to_string()
    }
}

/// Dispatches an authorized [`Update`] (message or callback query).
pub async fn handle_authorized_update(
    hub: &Arc<TelegramHub>,
    update: Update,
    principal: TgPrincipal,
) {
    if let Some(cb) = update.callback_query {
        handle_callback_query(hub, cb, principal).await;
    } else if let Some(msg) = update.message {
        handle_message(hub, msg, principal).await;
    }
}

async fn handle_message(hub: &Arc<TelegramHub>, msg: Message, principal: TgPrincipal) {
    // A pending `/accounts add` login consumes the next plain-text message as its code, so
    // the code never reaches the agent. Runs after authorization and before command parsing.
    if accounts::try_feed_login_code(hub, &msg, &principal).await {
        return;
    }
    let bot_username = hub.bot_username();
    let bot_id = hub.bot_id();
    let cmd = parse_message_command(&msg, bot_username.as_deref(), bot_id);
    let reply_to = Some(msg.message_id);

    match cmd {
        ParsedCommand::Ignore => {}
        ParsedCommand::Accounts { args } => {
            accounts::handle_accounts(hub, &principal, msg.message_id, &args).await;
        }
        ParsedCommand::Update { args } => {
            update_cmd::handle_update(hub, &principal, msg.message_id, &args).await;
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
                let preview: String = t.text.chars().take(60).collect();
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
                Some(t) => {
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
            handle_list_approvals(hub, &principal, reply_to).await;
        }
        ParsedCommand::Token => {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    "Use the Web UI.".to_string(),
                    None,
                )
                .await;
        }
        ParsedCommand::Cancel => {
            let mut cancelled = hub
                .sessions
                .cancel((principal.chat_id, principal.thread_id))
                .await;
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
        ParsedCommand::Mode { args } => {
            handle_mode(hub, &principal, reply_to, &args).await;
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
            post_step_up_confirm(
                hub,
                &principal,
                reply_to,
                PendingAction::RunTask { worker_id, task },
                summary,
                html,
            )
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
            post_step_up_confirm(
                hub,
                &principal,
                reply_to,
                PendingAction::ExecCmd { worker_id, command },
                summary,
                html,
            )
            .await;
        }
        ParsedCommand::Ask { prompt } => {
            let hub_clone = Arc::clone(hub);
            tokio::spawn(async move {
                match routed_main(&hub_clone) {
                    Some(main) => run_main_prompt(&hub_clone, main, principal, msg, prompt).await,
                    None => {
                        let Some(input) =
                            collect_media(&hub_clone, &principal, &msg, &Value::Null, None).await
                        else {
                            return;
                        };
                        let prompt = format!("{prompt}{}", input.text);
                        run_agent_prompt(&hub_clone, principal, msg.message_id, prompt).await;
                    }
                }
            });
        }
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
    let html = match apply_mode(hub, principal, args) {
        Ok(done) => done,
        Err(err) => format!("❌ {}\n{MODE_USAGE}", hub.safe_html(&err)),
    };
    let _ = hub
        .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
        .await;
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
            let main = hub
                .core
                .fleet
                .main_hub()
                .ok_or("The Main Agent is not running.")?;
            main.set_approval_mode(mode)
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
                min_level: AdminLevel::Admin,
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
    for agent in hub.sessions.agents() {
        for view in agent.status().pending_approvals {
            agent_approvals.push((Arc::clone(&agent), view));
        }
    }
    if let Some(web_agent) = hub.web_agent() {
        for view in web_agent.status().pending_approvals {
            agent_approvals.push((Arc::clone(&web_agent), view));
        }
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

    for ap in worker_approvals {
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
                    min_level: AdminLevel::Admin,
                    expires_at: Instant::now() + Duration::from_secs(300),
                    base_html: html,
                });
            }
            return;
        }
    };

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
            "prompt_len": prompt.len(),
        }),
    );

    if let Err(err) = agent
        .prompt(prompt, None, None, None, principal.admin_principal())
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

    stream_turn(hub, &principal, reply_to_msg_id, agent, events_rx, turn).await;
}

/// The Main Agent, when this bridge routes natural language to it and one is running.
fn routed_main(hub: &TelegramHub) -> Option<Arc<MainAgentHub>> {
    (hub.config().route == TelegramRoute::Main)
        .then(|| hub.core.fleet.main_hub())
        .flatten()
}

/// Downloads the message's media; on failure tells the user and returns `None`.
async fn collect_media(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    msg: &Message,
    capabilities: &Value,
    agent: Option<(&str, Option<&str>)>,
) -> Option<media::MediaInput> {
    let agent = agent.and_then(|(backend, model)| {
        crate::config::parse_backend_name(backend)
            .ok()
            .map(|preset| (preset, model))
    });
    match media::collect(hub, msg, capabilities, agent).await {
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
    msg: Message,
    prompt: String,
) {
    let _ = hub
        .send_typing(principal.chat_id, principal.thread_id)
        .await;
    let capabilities = if media::has_media(&msg) {
        main.agent()
            .prompt_capabilities()
            .await
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let status = main.status();
    let Some(input) = collect_media(
        hub,
        &principal,
        &msg,
        &capabilities,
        Some((status.backend.as_str(), status.model.as_deref())),
    )
    .await
    else {
        return;
    };
    let text = format!("{prompt}{}", input.text);

    // Subscribe before prompting so the start of the turn is not missed.
    let (_backlog, events_rx) = main.subscribe(None);
    if let Err(err) = main
        .prompt_from_telegram(
            &text,
            input.blocks,
            principal.admin_principal(),
            principal.chat_id,
        )
        .await
    {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                Some(msg.message_id),
                format!("❌ {}", hub.safe_html(&err.to_string())),
                None,
            )
            .await;
        return;
    }
    hub.core.audit.ok(
        "tg.agent.prompt",
        principal.audit_actor(),
        None,
        json!({ "chat_id": principal.chat_id, "prompt_len": text.len(), "route": "main" }),
    );
    // Posted only once the turn is ours, so `[Cancel]` cannot hit another frontend's turn.
    let Some(turn) =
        post_placeholder(hub, &principal, msg.message_id, InteractionKind::MainCancel).await
    else {
        return;
    };
    let agent = Arc::clone(main.agent());
    stream_turn(hub, &principal, msg.message_id, agent, events_rx, turn).await;
}

struct TurnMessage {
    cancel_nonce: String,
    message_id: i64,
}

/// Sends the `Working...` message carrying the `[Cancel]` button.
async fn post_placeholder(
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
            hub.interactions.insert(PendingInteraction {
                nonce: cancel_nonce.clone(),
                kind,
                chat_id: principal.chat_id,
                message_id: sent.message_id,
                allowed_users: hub.allowed_users_for_chat(principal.chat_id, principal.thread_id),
                min_level: AdminLevel::Admin,
                expires_at: Instant::now() + Duration::from_secs(1800),
                base_html: html,
            });
            Some(TurnMessage {
                cancel_nonce,
                message_id: sent.message_id,
            })
        }
        Err(err) => {
            eprintln!("[telegram] failed to send working placeholder: {err}");
            None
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
async fn stream_turn<E: TurnEvent>(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to_msg_id: i64,
    agent: Arc<AdminAgent>,
    mut events_rx: broadcast::Receiver<E>,
    turn: TurnMessage,
) {
    let TurnMessage {
        cancel_nonce,
        message_id: placeholder_msg_id,
    } = turn;
    let cancel_kb = InteractionStore::cancel_keyboard(&cancel_nonce);
    // Skips what a previous turn may still be flushing.
    let mut started = false;
    let mut accumulated = String::new();
    let mut last_edited_text = String::new();
    let mut last_edit = Instant::now();
    let mut typing_tick = tokio::time::interval(TYPING_INTERVAL);
    let mut edit_tick = tokio::time::interval(STREAM_EDIT_INTERVAL);
    let mut turn_error: Option<String> = None;
    let mut blocked_tools: Vec<String> = Vec::new();

    let allowed_users = hub.allowed_users_for_chat(principal.chat_id, principal.thread_id);
    let ttl = Duration::from_secs(hub.approval_ttl_secs());

    loop {
        tokio::select! {
            _ = typing_tick.tick() => {
                let _ = hub.send_typing(principal.chat_id, principal.thread_id).await;
            }
            _ = edit_tick.tick() => {
                if !accumulated.is_empty()
                    && accumulated != last_edited_text
                    && last_edit.elapsed() >= STREAM_EDIT_INTERVAL
                {
                    let preview = render_progress_html(&accumulated, hub.token_str());
                    if !preview.is_empty() {
                        let _ = hub
                            .edit_html(
                                principal.chat_id,
                                placeholder_msg_id,
                                preview,
                                Some(cancel_kb.clone()),
                            )
                            .await;
                        last_edited_text = accumulated.clone();
                        last_edit = Instant::now();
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
                                    accumulated.push_str(txt);
                                }
                            }
                            "approval_request" => {
                                let req_id = payload.get("req_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let tool = payload.get("tool").and_then(|v| v.as_str()).unwrap_or("tool");
                                let summary = payload.get("summary").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                if !req_id.is_empty() {
                                    let nonce = InteractionStore::generate_nonce();
                                    let kb = InteractionStore::approve_deny_keyboard(&nonce);
                                    let html = format!(
                                        "🤖 <b>Agent Approval Needed</b>\n<b>ID:</b> <code>{}</code>\n<b>Tool:</b> <code>{}</code>\n<b>Summary:</b> {}",
                                        hub.safe_html(&req_id),
                                        hub.safe_html(tool),
                                        hub.safe_html(&summary),
                                    );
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
                                            nonce,
                                            kind: InteractionKind::AgentApproval {
                                                agent: Arc::clone(&agent),
                                                req_id,
                                                summary,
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
                                    if !accumulated.is_empty() {
                                        accumulated.push('\n');
                                    }
                                    accumulated.push_str(txt);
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

    hub.interactions.remove_nonce(&cancel_nonce);

    let final_raw = if !accumulated.trim().is_empty() {
        accumulated
    } else if let Some(err) = turn_error {
        format!("Agent turn failed: {err}")
    } else if !blocked_tools.is_empty() {
        format_blocked_tools_notice(&blocked_tools)
    } else {
        "(empty response)".to_string()
    };

    match render_text(&final_raw, hub.token_str(), false, "agent_response.txt") {
        RenderedOutput::Chunks(chunks) => {
            let mut iter = chunks.into_iter();
            if let Some(first) = iter.next() {
                let sent = hub
                    .edit_html(
                        principal.chat_id,
                        placeholder_msg_id,
                        first,
                        Some(InlineKeyboardMarkup::empty()),
                    )
                    .await;
                log_reply_failure(hub, sent);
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
            let edited = hub
                .edit_html(
                    principal.chat_id,
                    placeholder_msg_id,
                    caption.clone(),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
            log_reply_failure(hub, edited);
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
fn log_reply_failure<T, E: std::fmt::Display>(hub: &TelegramHub, result: Result<T, E>) {
    if let Err(err) = result {
        let err = redact_for_telegram(&err.to_string(), hub.token_str());
        eprintln!("[telegram] failed to deliver the final reply: {err}");
    }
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
                    format!("{base_html}\n\n⌛ Expired"),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
        }
        TakeOutcome::Taken {
            entry,
            choice_index,
        } => {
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
                            format!("{}\n\n{verb} by {user_label} (telegram)", entry.base_html),
                            Some(InlineKeyboardMarkup::empty()),
                        )
                        .await;
                }
                Ok(false) => {
                    let _ = hub
                        .answer_callback(callback_id, Some("Resolved elsewhere".to_string()), false)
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
                        let _ = hub
                            .answer_callback(callback_id, Some("✅ Paired".to_string()), false)
                            .await;
                        let _ = hub
                            .edit_html(
                                entry.chat_id,
                                entry.message_id,
                                format!(
                                    "{}\n\n✅ Paired as <code>{}</code> by {user_label} (telegram)",
                                    entry.base_html,
                                    hub.safe_html(&view.id),
                                ),
                                Some(InlineKeyboardMarkup::empty()),
                            )
                            .await;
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
                                format!(
                                    "{}\n\n✅ Approved by {user_label} (telegram)",
                                    entry.base_html
                                ),
                                Some(InlineKeyboardMarkup::empty()),
                            )
                            .await;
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
                            format!("{}\n\n{verb} by {user_label} (telegram)", entry.base_html),
                            Some(InlineKeyboardMarkup::empty()),
                        )
                        .await;
                }
                ApproveOutcome::Unknown => {
                    let _ = hub
                        .answer_callback(callback_id, Some("Resolved elsewhere".to_string()), false)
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
                execute_confirmed_action(
                    &hub_clone,
                    action,
                    summary,
                    principal,
                    entry.chat_id,
                    entry.message_id,
                )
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
                    let verb = if approve {
                        "✅ Approved"
                    } else {
                        "❌ Denied"
                    };
                    let _ = hub
                        .answer_callback(callback_id, Some(verb.to_string()), false)
                        .await;
                    // The secret is only ever claimed from the Web UI or an admin client.
                    let next = if approve {
                        let id = hub.safe_html(&id);
                        format!(
                            "\nApproved. Claim at <code>&lt;web&gt;/provision/{id}</code> or \
                             <code>/provision claim {id}</code> within 15 min."
                        )
                    } else {
                        String::new()
                    };
                    let _ = hub
                        .edit_html(
                            entry.chat_id,
                            entry.message_id,
                            format!(
                                "{}\n\n{verb} by {user_label} (telegram){next}",
                                entry.base_html
                            ),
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
            let _ = hub
                .edit_html(
                    entry.chat_id,
                    entry.message_id,
                    format!("🛑 Cancelled by {user_label}"),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
        }
        InteractionKind::Ask {
            question: _,
            options,
            reply,
        } => {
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
                choice,
                choice_index,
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

    #[test]
    fn blocked_tools_notice_replaces_empty_response() {
        let msg = format_blocked_tools_notice(&["Bash".to_string(), "Read".to_string()]);
        assert_eq!(msg, "⚠️ Araç izin katmanında engellendi: Bash, Read");
        assert!(!msg.contains("(empty response)"));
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
}
