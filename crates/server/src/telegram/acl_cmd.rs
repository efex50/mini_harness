//! Access-list commands: `/channel-token`, `/auth`, `/chats`, `/revoke-chat`, `/allow-user`,
//! `/revoke-user`, `/users`, `/user_token` and the `@username` binding flow.
//!
//! Security contract (`AGENTS.md` §3):
//! - Management commands: private Admin DM only, mutations behind a step-up button that is
//!   re-checked on confirm. Reachable from a human's message, never from an agent tool.
//! - `/auth` needs both a valid token and its creator as the sender. Failures are silent in
//!   the group. No token or hash is ever audited or logged.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::fleet::audit::AuditActor;
use crate::fleet::store_util::now_unix;
use crate::fleet::tokens::AdminLevel;
use crate::telegram::TelegramHub;
use crate::telegram::acl::{
    Binding, CHANNEL_TOKEN_PREFIX, ChatCap, TelegramAcl, TokenOutcome, UserRole, UserTarget,
    UserTokenInfo,
};
use crate::telegram::acl_target;
use crate::telegram::auth::{TgPrincipal, audit_denied_action};
use crate::telegram::config::TelegramConfig;
use crate::telegram::dispatch::post_step_up_confirm;
use crate::telegram::interact::{
    InteractionKind, InteractionStore, PendingAction, PendingInteraction,
};
use crate::telegram::types::Message;

const BIND_CARD_TTL: Duration = Duration::from_secs(crate::telegram::acl::CLAIM_TTL_SECS);

const CHANNEL_TOKEN_USAGE: &str = "<code>/channel-token [operator|admin|notify]</code>";
const USER_TOKEN_USAGE: &str = "<code>/user_token [ad] | list | revoke &lt;id&gt;</code>";
const REVOKE_CHAT_USAGE: &str = "<code>/revoke-chat &lt;chat_id&gt;</code>";
const ALLOW_USER_USAGE: &str = "<code>/allow_user &lt;@username|user_id&gt; [viewer|operator|admin]</code> (or reply to / mention a user)";
const REVOKE_USER_USAGE: &str =
    "<code>/revoke_user &lt;@username|user_id&gt;</code> (or reply to / mention a user)";

/// The argument of an `/auth` (or `/auth@this_bot`) message.
pub(crate) fn parse_auth_command<'a>(
    msg: &'a Message,
    bot_username: Option<&str>,
) -> Option<&'a str> {
    let rest = msg.text.as_deref()?.trim().strip_prefix('/')?;
    let (head, arg) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let (cmd, target) = match head.split_once('@') {
        Some((cmd, target)) => (cmd, Some(target)),
        None => (head, None),
    };
    if !cmd.eq_ignore_ascii_case("auth") {
        return None;
    }
    if let Some(target) = target
        && !bot_username.is_some_and(|bn| bn.eq_ignore_ascii_case(target))
    {
        return None;
    }
    Some(arg.trim())
}

async fn dm(hub: &TelegramHub, user_id: i64, html: String) {
    let _ = hub.send_html(user_id, None, None, html, None).await;
}

/// `/auth <token>` in a group or supergroup.
pub(crate) async fn handle_auth(
    hub: &Arc<TelegramHub>,
    cfg: &TelegramConfig,
    update_id: i64,
    msg: &Message,
    token: &str,
) {
    // Anything that does not come straight from a person is ignored without a trace.
    if msg.sender_chat.is_some()
        || msg.via_bot.is_some()
        || msg.forward_origin.is_some()
        || msg.forward_from.is_some()
        || msg.forward_from_chat.is_some()
        || !matches!(msg.chat.kind.as_str(), "group" | "supergroup")
    {
        return;
    }
    let Some(from) = msg.from.as_ref().filter(|u| !u.is_bot) else {
        return;
    };
    let chat_id = msg.chat.id;
    let fail = |reason: &str| {
        audit_denied_action(
            &hub.core.audit,
            "tg.auth_fail",
            Some(chat_id),
            Some(from.id),
            update_id,
            reason,
        );
    };
    if !token.starts_with(CHANNEL_TOKEN_PREFIX) {
        fail("malformed_token");
        return;
    }

    // Consume before any network call so the token cannot be raced.
    let outcome = hub.acl.tokens.consume(token, from.id, Instant::now());
    let deleted = match hub.client() {
        Some(client) => client.delete_message(chat_id, msg.message_id).await.is_ok(),
        None => false,
    };
    let title: String = msg
        .chat
        .title
        .as_deref()
        .unwrap_or("")
        .chars()
        .take(128)
        .collect();

    let cap = match outcome {
        TokenOutcome::Accepted { cap } => cap,
        TokenOutcome::BurnedByUnauthorized { creator_user_id } => {
            fail("token_burned_by_unauthorized");
            dm(
                hub,
                creator_user_id,
                format!(
                    "🚨 A channel token of yours was used by user <code>{}</code> in chat <code>{chat_id}</code>. The token has been revoked.",
                    from.id
                ),
            )
            .await;
            return;
        }
        TokenOutcome::Invalid => {
            fail("invalid_or_expired_token");
            return;
        }
    };

    if let Err(err) = hub
        .acl
        .register_chat(cfg, chat_id, &title, cap, from.id, now_unix())
    {
        fail("registration_refused");
        dm(
            hub,
            from.id,
            format!(
                "❌ Chat <code>{chat_id}</code> was not registered: {}",
                hub.safe_html(&err)
            ),
        )
        .await;
        return;
    }
    hub.core.audit.ok(
        "tg.chat_registered",
        AuditActor::new("telegram")
            .token(format!("tg:{}", from.id), format!("tg:{}", from.id))
            .peer_str(format!("tg:chat:{chat_id}")),
        Some(chat_id.to_string()),
        json!({ "chat_id": chat_id, "cap": cap.as_str(), "message_deleted": deleted }),
    );
    let _ = hub
        .send_html(
            chat_id,
            msg.message_thread_id,
            None,
            format!("✅ Chat activated ({}).", cap.as_str()),
            None,
        )
        .await;
    let warning = if deleted {
        ""
    } else {
        "\n⚠️ The <code>/auth</code> message could not be deleted (give the bot <i>delete messages</i> permission). The token is already used up."
    };
    dm(
        hub,
        from.id,
        format!(
            "✅ Registered chat <code>{chat_id}</code> ({}) as <b>{}</b>.{warning}",
            hub.safe_html(&title),
            cap.as_str()
        ),
    )
    .await;
}

/// A private message from the holder of a pending `@username`. Returns `true` when consumed.
pub(crate) async fn try_claim_binding(
    hub: &Arc<TelegramHub>,
    cfg: &TelegramConfig,
    msg: &Message,
) -> bool {
    if msg.sender_chat.is_some()
        || msg.via_bot.is_some()
        || msg.forward_origin.is_some()
        || msg.forward_from.is_some()
        || msg.forward_from_chat.is_some()
        || msg.chat.kind != "private"
    {
        return false;
    }
    let Some(from) = msg
        .from
        .as_ref()
        .filter(|u| !u.is_bot && u.id == msg.chat.id)
    else {
        return false;
    };
    let Some(username) = from.username.as_deref() else {
        return false;
    };
    let Some(claim) = hub.acl.claim(cfg, username, from.id, now_unix()) else {
        return false;
    };
    hub.core.audit.ok(
        "tg.user_claimed",
        AuditActor::new("telegram")
            .token(format!("tg:{}", from.id), format!("tg:{}", from.id))
            .peer_str(format!("tg:chat:{}", msg.chat.id)),
        Some(from.id.to_string()),
        json!({ "user_id": from.id, "added_by": claim.added_by }),
    );

    let nonce = InteractionStore::generate_nonce();
    let html = format!(
        "👤 <b>Confirm user binding (15 min)</b>\n@{} → id <code>{}</code>\n<b>Name:</b> {}\n<b>Role:</b> {}",
        hub.safe_html(&claim.username_lc),
        from.id,
        hub.safe_html(&from.first_name),
        claim.role.as_str(),
    );
    let keyboard = InteractionStore::approve_deny_keyboard(&nonce);
    if let Ok(sent) = hub
        .send_html(claim.added_by, None, None, html.clone(), Some(keyboard))
        .await
    {
        hub.interactions.insert(PendingInteraction {
            nonce,
            kind: InteractionKind::Confirm {
                action: PendingAction::BindUser {
                    user_id: from.id,
                    username_lc: claim.username_lc,
                },
                summary: "Bind Telegram user".to_string(),
            },
            chat_id: claim.added_by,
            message_id: sent.message_id,
            allowed_users: vec![claim.added_by],
            min_level: AdminLevel::Admin,
            expires_at: Instant::now() + BIND_CARD_TTL,
            base_html: html,
        });
    }
    dm(
        hub,
        from.id,
        "⏳ Waiting for an admin to confirm.".to_string(),
    )
    .await;
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    GroupOk,
    DmOnly,
}

/// Silent refusal with a `tg.denied` record unless `principal` satisfies `scope`.
fn require_admin(hub: &TelegramHub, principal: &TgPrincipal, command: &str, scope: Scope) -> bool {
    let ok = match scope {
        Scope::GroupOk => {
            principal.static_admin
                && !crate::telegram::project_route::is_notify_chat(hub, principal.chat_id)
        }
        Scope::DmOnly => {
            principal.static_admin
                && principal.chat_id > 0
                && principal.chat_id == principal.user_id
        }
    };
    if !ok {
        let reason = match scope {
            Scope::GroupOk => "static admin required",
            Scope::DmOnly => "admin + private chat required",
        };
        hub.core.audit.denied(
            "tg.denied",
            principal.audit_actor(),
            None,
            json!({ "command": command, "chat_id": principal.chat_id }),
            reason,
        );
    }
    ok
}

async fn reply(hub: &TelegramHub, principal: &TgPrincipal, reply_to: i64, html: String) {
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

async fn confirm(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: i64,
    action: PendingAction,
    summary: String,
) {
    let html = format!("⚠️ <b>Confirm (60s)</b>\n{}", hub.safe_html(&summary));
    post_step_up_confirm(hub, principal, Some(reply_to), action, summary, html).await;
}

pub(crate) async fn handle_channel_token(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: i64,
    args: &str,
) {
    if !require_admin(hub, principal, "channel-token", Scope::DmOnly) {
        return;
    }
    let cap = match args.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => Some(ChatCap::default()),
        [raw] => ChatCap::parse(raw),
        _ => None,
    };
    let Some(cap) = cap else {
        reply(
            hub,
            principal,
            reply_to,
            format!("Usage: {CHANNEL_TOKEN_USAGE}"),
        )
        .await;
        return;
    };
    let summary = format!("Create a one-time channel token ({})", cap.as_str());
    confirm(
        hub,
        principal,
        reply_to,
        PendingAction::ChannelToken { cap },
        summary,
    )
    .await;
}

pub(crate) async fn handle_chats(hub: &Arc<TelegramHub>, principal: &TgPrincipal, reply_to: i64) {
    if !require_admin(hub, principal, "chats", Scope::DmOnly) {
        return;
    }
    let cfg = hub.config();
    let mut lines = vec!["💬 <b>Chats</b>".to_string()];
    for chat in &cfg.chats {
        lines.push(format!(
            "• <code>{}</code> {} (serve.toml)",
            chat.id,
            chat.role.as_str()
        ));
    }
    for (id, chat) in hub.acl.snapshot(now_unix()).chats {
        if !TelegramAcl::is_static_chat(&cfg, id) {
            lines.push(format!(
                "• <code>{id}</code> {} — {}",
                chat.cap.as_str(),
                hub.safe_html(&chat.title)
            ));
        }
    }
    let _ = hub
        .send_rendered(
            principal.chat_id,
            principal.thread_id,
            Some(reply_to),
            &lines.join("\n"),
            true,
            false,
            "chats.txt",
        )
        .await;
}

pub(crate) async fn handle_users(hub: &Arc<TelegramHub>, principal: &TgPrincipal, reply_to: i64) {
    if !require_admin(hub, principal, "users", Scope::GroupOk) {
        return;
    }
    let cfg = hub.config();
    let mut lines = vec!["👥 <b>Users</b>".to_string()];
    for user in &cfg.users {
        lines.push(format!(
            "• <code>{}</code> {} admin (serve.toml)",
            user.id,
            hub.safe_html(&user.name)
        ));
    }
    for user in hub.acl.snapshot(now_unix()).users {
        let uid = user.binding.user_id();
        let name_part = match (
            uid,
            user.display_name.as_deref(),
            user.display_username.as_deref(),
        ) {
            (Some(id), Some(dname), Some(uname)) => format!(
                "<a href=\"tg://user?id={id}\">{}</a> (@{})",
                hub.safe_html(dname),
                hub.safe_html(uname),
            ),
            (Some(id), Some(dname), None) => {
                format!("<a href=\"tg://user?id={id}\">{}</a>", hub.safe_html(dname))
            }
            (_, _, Some(uname)) => format!("@{}", hub.safe_html(uname)),
            (_, _, None) => String::new(),
        };
        let (id, state) = match user.binding {
            Binding::Pending { .. } => ("-".to_string(), "pending"),
            Binding::Claimed { user_id, .. } => (user_id.to_string(), "awaiting confirmation"),
            Binding::Bound { user_id, .. } => (user_id.to_string(), "bound"),
            // Listed by `/user_token list`.
            Binding::Invite { .. } => continue,
        };
        let gap = if name_part.is_empty() { "" } else { " " };
        lines.push(format!(
            "• <code>{id}</code>{gap}{name_part} {} ({state})",
            user.role.as_str()
        ));
    }
    let _ = hub
        .send_rendered(
            principal.chat_id,
            principal.thread_id,
            Some(reply_to),
            &lines.join("\n"),
            true,
            false,
            "users.txt",
        )
        .await;
}

fn expiry_text(unix_secs: u64) -> String {
    format!(
        "{} {:02}:{:02} UTC",
        crate::knowledge::store::format_utc_date(unix_secs),
        unix_secs % 86_400 / 3_600,
        unix_secs % 3_600 / 60,
    )
}

fn token_line(hub: &TelegramHub, token: &UserTokenInfo) -> String {
    format!(
        "• <code>{}</code> {} — son: {}",
        hub.safe_html(&token.id),
        hub.safe_html(token.label.as_deref().unwrap_or("-")),
        expiry_text(token.expires_at),
    )
}

/// `/user_token [name] | list | revoke <id>`: private Admin DM only.
pub(crate) async fn handle_user_token(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: i64,
    args: &str,
) {
    let private_admin = principal.chat_id > 0
        && principal.chat_id == principal.user_id
        && principal.level == AdminLevel::Admin;
    if !private_admin {
        hub.core.audit.denied(
            "tg.denied",
            principal.audit_actor(),
            None,
            json!({ "command": "user_token", "chat_id": principal.chat_id }),
            "admin + private chat required",
        );
        return;
    }
    let cfg = hub.config();
    let now = now_unix();
    let args = args.trim();
    let words: Vec<&str> = args.split_whitespace().collect();
    match words.as_slice() {
        ["list"] => {
            let tokens = hub.acl.user_tokens(now);
            let mut lines = vec![format!("🎟 <b>Bekleyen tokenler ({})</b>", tokens.len())];
            lines.extend(tokens.iter().map(|t| token_line(hub, t)));
            let _ = hub
                .send_rendered(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to),
                    &lines.join("\n"),
                    true,
                    false,
                    "user_tokens.txt",
                )
                .await;
        }
        ["revoke", id] => {
            let html = match hub.acl.revoke_user_token(&cfg, id, principal.user_id, now) {
                Ok(info) => {
                    hub.core.audit.ok(
                        "tg.user_token.revoke",
                        principal.audit_actor(),
                        Some(info.id.clone()),
                        json!({ "token_id": info.id, "label": info.label }),
                    );
                    format!("✅ Token <code>{}</code> iptal edildi.", info.id)
                }
                Err(err) => format!("❌ {}", hub.safe_html(&err)),
            };
            reply(hub, principal, reply_to, html).await;
        }
        ["revoke", ..] => {
            let html = format!("Kullanım: {USER_TOKEN_USAGE}");
            reply(hub, principal, reply_to, html).await;
        }
        _ => {
            let label = (!args.is_empty()).then_some(args);
            let issued = match hub
                .acl
                .issue_user_token(&cfg, label, principal.user_id, now)
            {
                Ok(issued) => issued,
                Err(err) => {
                    let html = format!("❌ {}", hub.safe_html(&err));
                    reply(hub, principal, reply_to, html).await;
                    return;
                }
            };
            hub.core.audit.ok(
                "tg.user_token.issue",
                principal.audit_actor(),
                Some(issued.id.clone()),
                json!({ "token_id": issued.id, "label": issued.label }),
            );
            // Sent verbatim: `safe_html` would redact the token.
            let html = format!(
                "🎟 <b>Kullanıcı tokeni</b> (tek kullanımlık, yalnızca görüntüleyici)\n\
                 <code>{}</code>\n\
                 Kimlik: <code>{}</code>\n\
                 Son geçerlilik: {} (24 saat)\n\n\
                 Kişiye iletin: botu açın, /start yazın, sonra \
                 <code>/activate &lt;token&gt;</code> gönderin.",
                issued.token,
                issued.id,
                expiry_text(issued.expires_at),
            );
            let sent = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to),
                    html,
                    None,
                )
                .await;
            // Nobody saw it, so it must not stay usable.
            if sent.is_err()
                && let Err(err) =
                    hub.acl
                        .revoke_user_token(&cfg, &issued.id, principal.user_id, now)
            {
                eprintln!("[telegram] could not drop an undelivered user token: {err}");
            }
        }
    }
}

pub(crate) async fn handle_revoke_chat(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: i64,
    args: &str,
) {
    if !require_admin(hub, principal, "revoke-chat", Scope::DmOnly) {
        return;
    }
    let Some(chat_id) = args.trim().parse::<i64>().ok().filter(|id| *id < 0) else {
        reply(
            hub,
            principal,
            reply_to,
            format!("Usage: {REVOKE_CHAT_USAGE}"),
        )
        .await;
        return;
    };
    let summary = format!("Revoke chat {chat_id}");
    confirm(
        hub,
        principal,
        reply_to,
        PendingAction::RevokeChat { chat_id },
        summary,
    )
    .await;
}

pub(crate) async fn handle_allow_user(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    msg: &Message,
    args: &str,
) {
    if !require_admin(hub, principal, "allow-user", Scope::GroupOk) {
        return;
    }
    let parsed = match acl_target::parse_acl_target(msg, args, hub.bot_id()) {
        Ok(parsed) => parsed,
        Err(err) => {
            let html = format!("❌ {}\n{ALLOW_USER_USAGE}", hub.safe_html(&err.to_string()));
            reply(hub, principal, msg.message_id, html).await;
            return;
        }
    };
    let role = parsed.role.unwrap_or(UserRole::Operator);
    if let UserTarget::Username(ref uname) = parsed.target
        && hub
            .bot_username()
            .is_some_and(|bn| bn.eq_ignore_ascii_case(uname))
    {
        reply(
            hub,
            principal,
            msg.message_id,
            "❌ Bot accounts cannot be targeted.".to_string(),
        )
        .await;
        return;
    }
    if matches!(parsed.target, UserTarget::Username(_)) && role == UserRole::Admin {
        let html = format!(
            "❌ A @username can be at most operator; use the numeric id for admin.\n{ALLOW_USER_USAGE}"
        );
        reply(hub, principal, msg.message_id, html).await;
        return;
    }
    if role == UserRole::Admin && principal.chat_id <= 0 {
        reply(
            hub,
            principal,
            msg.message_id,
            "❌ Granting the <b>admin</b> role is only allowed in a private DM with the bot. Use <code>viewer</code> or <code>operator</code> in groups.".to_string(),
        )
        .await;
        return;
    }
    let cfg = hub.config();
    if let UserTarget::Id(id) = parsed.target
        && cfg.find_user(id).is_some()
    {
        reply(
            hub,
            principal,
            msg.message_id,
            "❌ This user is configured in serve.toml.".to_string(),
        )
        .await;
        return;
    }
    if role == UserRole::Admin && cfg.find_user(principal.user_id).is_none() {
        reply(
            hub,
            principal,
            msg.message_id,
            "❌ Only a serve.toml admin may grant the admin role.".to_string(),
        )
        .await;
        return;
    }

    let now = now_unix();
    let res = match &parsed.target {
        UserTarget::Id(id) => hub.acl.allow_user_by_id(
            &cfg,
            *id,
            role,
            principal.user_id,
            now,
            parsed.display_name.as_deref(),
            parsed.username.as_deref(),
        ),
        UserTarget::Username(_) => {
            hub.acl
                .allow_user(&cfg, &parsed.target, role, principal.user_id, now)
        }
    };
    match res {
        Ok(()) => {
            let target_id = match &parsed.target {
                UserTarget::Id(id) => Some(*id),
                UserTarget::Username(_) => None,
            };
            hub.core.audit.ok(
                "tg.acl.allow_user",
                principal.audit_actor(),
                Some(parsed.target.describe()),
                json!({
                    "target_id": target_id,
                    "role": role.as_str(),
                    "source": parsed.source.as_str(),
                    "chat_id": principal.chat_id,
                }),
            );
            let html = match (&parsed.target, &parsed.display_name) {
                (UserTarget::Id(id), Some(name)) => format!(
                    "✅ <a href=\"tg://user?id={id}\">{}</a> (<code>{id}</code>) allowed as <b>{}</b>.",
                    hub.safe_html(name),
                    role.as_str(),
                ),
                (UserTarget::Id(id), None) => {
                    format!("✅ <code>{id}</code> allowed as <b>{}</b>.", role.as_str(),)
                }
                (UserTarget::Username(name), _) => format!(
                    "✅ @{} is pending as <b>{}</b>: they must send /start to the bot in private within 24h, then you confirm.",
                    hub.safe_html(name),
                    role.as_str(),
                ),
            };
            reply(hub, principal, msg.message_id, html).await;
        }
        Err(err) => {
            reply(
                hub,
                principal,
                msg.message_id,
                format!("❌ {}", hub.safe_html(&err)),
            )
            .await;
        }
    }
}

pub(crate) async fn handle_revoke_user(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    msg: &Message,
    args: &str,
) {
    if !require_admin(hub, principal, "revoke-user", Scope::GroupOk) {
        return;
    }
    let parsed = match acl_target::parse_acl_target(msg, args, hub.bot_id()) {
        Ok(parsed) => parsed,
        Err(err) => {
            let html = format!(
                "❌ {}\n{REVOKE_USER_USAGE}",
                hub.safe_html(&err.to_string())
            );
            reply(hub, principal, msg.message_id, html).await;
            return;
        }
    };
    if parsed.role.is_some() {
        let html = format!("❌ Unexpected role argument.\n{REVOKE_USER_USAGE}");
        reply(hub, principal, msg.message_id, html).await;
        return;
    }
    let is_self = match &parsed.target {
        UserTarget::Id(id) => *id == principal.user_id,
        UserTarget::Username(uname) => msg
            .from
            .as_ref()
            .and_then(|u| u.username.as_deref())
            .is_some_and(|un| un.eq_ignore_ascii_case(uname)),
    };
    if is_self {
        reply(
            hub,
            principal,
            msg.message_id,
            "❌ You cannot revoke your own access.".to_string(),
        )
        .await;
        return;
    }
    let cfg = hub.config();
    if let UserTarget::Id(id) = parsed.target
        && cfg.find_user(id).is_some()
    {
        reply(
            hub,
            principal,
            msg.message_id,
            "❌ serve.toml users cannot be revoked here.".to_string(),
        )
        .await;
        return;
    }
    match hub
        .acl
        .revoke_user_with_info(&cfg, &parsed.target, principal.user_id, now_unix())
    {
        Ok(info) => {
            hub.core.audit.ok(
                "tg.acl.revoke_user",
                principal.audit_actor(),
                Some(parsed.target.describe()),
                json!({
                    "target_id": info.target_id,
                    "role": info.role.as_str(),
                    "source": parsed.source.as_str(),
                    "chat_id": principal.chat_id,
                }),
            );
            let label = match (&parsed.target, &parsed.display_name) {
                (UserTarget::Id(id), Some(name)) => format!(
                    "<a href=\"tg://user?id={id}\">{}</a> (<code>{id}</code>)",
                    hub.safe_html(name)
                ),
                (UserTarget::Id(id), None) => format!("<code>{id}</code>"),
                (UserTarget::Username(name), _) => format!("@{}", hub.safe_html(name)),
            };
            reply(
                hub,
                principal,
                msg.message_id,
                format!("✅ Revoked {label}."),
            )
            .await;
        }
        Err(err) => {
            reply(
                hub,
                principal,
                msg.message_id,
                format!("❌ {}", hub.safe_html(&err)),
            )
            .await;
        }
    }
}

/// Applies a confirmed access-list action. The principal is re-checked here; `None` means
/// nothing more must be sent.
pub(crate) async fn execute_acl_action(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    action: PendingAction,
) -> Option<String> {
    let scope = match action {
        PendingAction::AllowUser { .. } | PendingAction::RevokeUser { .. } => Scope::GroupOk,
        PendingAction::ChannelToken { .. }
        | PendingAction::RevokeChat { .. }
        | PendingAction::BindUser { .. } => Scope::DmOnly,
        _ => return None,
    };
    if !require_admin(hub, principal, "acl-confirm", scope) {
        return None;
    }
    let cfg = hub.config();
    let by = principal.user_id;
    let now = now_unix();
    let audit = |action: &str, target: String, detail: serde_json::Value| {
        hub.core
            .audit
            .ok(action, principal.audit_actor(), Some(target), detail);
    };
    let result = match action {
        PendingAction::ChannelToken { cap } => {
            match hub.acl.tokens.issue(cap, by, Instant::now()) {
                Ok(token) => {
                    audit(
                        "tg.channel_token_created",
                        cap.as_str().to_string(),
                        json!({ "cap": cap.as_str() }),
                    );
                    return Some(format!(
                        "🔑 Send this in the group (10 min, single use, only you can use it):\n<code>/auth {token}</code>"
                    ));
                }
                Err(err) => Err(err),
            }
        }
        PendingAction::RevokeChat { chat_id } => {
            let res = hub.acl.revoke_chat(&cfg, chat_id, by, now);
            // The chat is already gone from memory even if saving failed.
            if hub.acl.dynamic_chat_cap(&cfg, chat_id).is_none() {
                let _ = hub.sessions.cancel((chat_id, None)).await;
                let _ = hub.targets.purge_chat(chat_id);
                hub.core.fleet.origins.revoke_chat(chat_id);
            }
            res.map(|()| {
                audit(
                    "tg.chat_revoked",
                    chat_id.to_string(),
                    json!({ "chat_id": chat_id }),
                );
                format!("✅ Chat {chat_id} revoked.")
            })
        }
        PendingAction::AllowUser { target, role } => {
            if role == UserRole::Admin && principal.chat_id <= 0 {
                Err("Granting the admin role is only allowed in a private DM.".to_string())
            } else {
                hub.acl
                    .allow_user(&cfg, &target, role, by, now)
                    .map(|()| {
                        let who = target.describe();
                        let target_id = match &target {
                            UserTarget::Id(id) => Some(*id),
                            UserTarget::Username(_) => None,
                        };
                        let source = match &target {
                            UserTarget::Id(_) => "id",
                            UserTarget::Username(_) => "username",
                        };
                        audit(
                            "tg.acl.allow_user",
                            who.clone(),
                            json!({
                                "target_id": target_id,
                                "role": role.as_str(),
                                "source": source,
                                "chat_id": principal.chat_id,
                            }),
                        );
                        match target {
                            UserTarget::Id(_) => format!("✅ {who} allowed as {}.", role.as_str()),
                            UserTarget::Username(_) => format!(
                                "✅ {who} is pending: they must send /start to the bot in private within 24h, then you confirm."
                            ),
                        }
                    })
            }
        }
        PendingAction::RevokeUser { target } => hub
            .acl
            .revoke_user_with_info(&cfg, &target, by, now)
            .map(|info| {
                let who = target.describe();
                let source = match &target {
                    UserTarget::Id(_) => "id",
                    UserTarget::Username(_) => "username",
                };
                audit(
                    "tg.acl.revoke_user",
                    who.clone(),
                    json!({
                        "target_id": info.target_id,
                        "role": info.role.as_str(),
                        "source": source,
                        "chat_id": principal.chat_id,
                    }),
                );
                format!("✅ Revoked {who}.")
            }),
        PendingAction::BindUser {
            user_id,
            username_lc,
        } => hub
            .acl
            .confirm_binding(&cfg, user_id, &username_lc, by, now)
            .map(|role| {
                audit(
                    "tg.user_bound",
                    user_id.to_string(),
                    json!({ "user_id": user_id, "role": role.as_str() }),
                );
                format!("✅ User {user_id} bound as {}.", role.as_str())
            }),
        _ => return None,
    };
    Some(match result {
        Ok(text) => hub.safe_html(&text),
        Err(err) => format!("❌ {}", hub.safe_html(&err)),
    })
}

/// `[Deny]` on a binding card removes the claimed entry.
pub(crate) fn reject_binding(
    hub: &TelegramHub,
    principal: &TgPrincipal,
    user_id: i64,
    username_lc: &str,
) {
    if !require_admin(hub, principal, "bind-reject", Scope::DmOnly) {
        return;
    }
    match hub
        .acl
        .reject_binding(user_id, username_lc, principal.user_id, now_unix())
    {
        Ok(()) => hub.core.audit.ok(
            "tg.user_revoked",
            principal.audit_actor(),
            Some(user_id.to_string()),
            json!({ "reason": "binding_rejected" }),
        ),
        Err(err) => eprintln!("[telegram] could not drop a rejected binding: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::admin::agent::AdminAgentConfig;
    use crate::fleet::audit::AuditQuery;
    use crate::fleet::proto::FleetServerConfig;
    use crate::fleet::server::FleetState;
    use crate::telegram::TelegramRuntimePatch;
    use crate::telegram::config::{ChatRole, TelegramChatRule, TelegramUserRule};
    use crate::telegram::types::Update;

    const ADMIN: i64 = 1111;
    const GROUP: i64 = -100_500;
    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    /// Loopback Bot API stand-in.
    async fn mock() -> (String, Calls) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls: Calls = Arc::default();
        let recorded = Arc::clone(&calls);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let request = loop {
                    let Ok(n) = stream.read(&mut chunk).await else {
                        break None;
                    };
                    if n == 0 {
                        break None;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                    let length = head
                        .lines()
                        .filter_map(|l| l.split_once(':'))
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() < end + 4 + length {
                        continue;
                    }
                    let method = head
                        .split_whitespace()
                        .nth(1)
                        .and_then(|t| t.rsplit('/').next())
                        .unwrap_or("")
                        .to_string();
                    let body = serde_json::from_slice(&buf[end + 4..end + 4 + length])
                        .unwrap_or(Value::Null);
                    break Some((method, body));
                };
                let Some((method, body)) = request else {
                    continue;
                };
                let result = if method == "sendMessage" {
                    json!({ "message_id": 900, "chat": { "id": body["chat_id"], "type": "private" } })
                } else {
                    json!(true)
                };
                recorded.lock().unwrap().push((method, body));
                let payload = json!({ "ok": true, "result": result }).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (base, calls)
    }

    async fn hub(dir: &std::path::Path) -> (Arc<TelegramHub>, Calls) {
        let (base, calls) = mock().await;
        let cfg = TelegramConfig {
            enabled: false, // no getMe/poller tasks
            bot_token: Some("123456789:AAAclCommandTestToken0123456789".to_string()),
            api_base: base,
            data_dir: Some(dir.to_path_buf()),
            users: vec![TelegramUserRule {
                id: ADMIN,
                name: "alice".to_string(),
            }],
            chats: vec![TelegramChatRule {
                id: ADMIN,
                thread_id: None,
                role: ChatRole::Admin,
                users: vec![],
                events: vec![],
                approvals: true,
            }],
            ..TelegramConfig::default()
        };
        let core = Arc::new(FleetState::new(FleetServerConfig::default(), None)).admin_core();
        let hub = TelegramHub::spawn(cfg, core, AdminAgentConfig::default(), None).unwrap();
        hub.update_runtime_config(TelegramRuntimePatch {
            enabled: Some(true),
            ..TelegramRuntimePatch::default()
        })
        .unwrap();
        hub.set_bot_identity(999, Some("mh_bot".to_string()));
        (hub, calls)
    }

    fn update(chat: i64, from: i64, username: &str, text: &str) -> Update {
        let kind = if chat > 0 { "private" } else { "supergroup" };
        serde_json::from_value(json!({
            "update_id": 1,
            "message": {
                "message_id": 5,
                "chat": { "id": chat, "type": kind, "title": "ops" },
                "from": { "id": from, "is_bot": false, "first_name": "n", "username": username },
                "text": text,
            }
        }))
        .unwrap()
    }

    fn methods(calls: &Calls) -> Vec<String> {
        calls.lock().unwrap().iter().map(|c| c.0.clone()).collect()
    }

    fn audited(hub: &TelegramHub, action: &str) -> usize {
        hub.core
            .audit
            .recent(&AuditQuery {
                limit: 100,
                action_prefix: Some(action.to_string()),
                ..Default::default()
            })
            .len()
    }

    fn admin_dm() -> TgPrincipal {
        TgPrincipal {
            user_id: ADMIN,
            user_name: "alice".to_string(),
            chat_id: ADMIN,
            thread_id: None,
            level: AdminLevel::Admin,
            toolset: harness_core::tools::Toolset::Admin,
            static_admin: true,
        }
    }

    fn token_from(html: &str) -> String {
        let start = html.find(CHANNEL_TOKEN_PREFIX).unwrap();
        html[start..start + 36].to_string()
    }

    #[tokio::test]
    async fn auth_registers_once_deletes_message_and_never_audits_token() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        let html = execute_acl_action(
            &hub,
            &admin_dm(),
            PendingAction::ChannelToken {
                cap: ChatCap::Operator,
            },
        )
        .await
        .unwrap();
        let token = token_from(&html);

        // Forwarded copies are ignored and do not burn the token.
        let mut forwarded = update(GROUP, ADMIN, "alice", &format!("/auth {token}"));
        if let Some(msg) = forwarded.message.as_mut() {
            msg.forward_origin = Some(json!({}));
        }
        hub.process_inbound_update(forwarded).await;
        assert!(methods(&calls).is_empty());

        hub.process_inbound_update(update(
            GROUP,
            ADMIN,
            "alice",
            &format!("/auth@mh_bot {token}"),
        ))
        .await;
        let cfg = hub.config();
        assert_eq!(
            hub.acl.dynamic_chat_cap(&cfg, GROUP),
            Some(ChatCap::Operator)
        );
        assert!(methods(&calls).contains(&"deleteMessage".to_string()));
        assert_eq!(audited(&hub, "tg.chat_registered"), 1);

        // Second use fails.
        hub.process_inbound_update(update(-777, ADMIN, "alice", &format!("/auth {token}")))
            .await;
        assert_eq!(hub.acl.dynamic_chat_cap(&cfg, -777), None);
        assert_eq!(audited(&hub, "tg.auth_fail"), 1);

        let all = hub.core.audit.recent(&AuditQuery {
            limit: 100,
            ..Default::default()
        });
        assert!(!format!("{all:?}").contains(&token));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn stranger_burns_token_and_admin_is_warned() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        let token = hub
            .acl
            .tokens
            .issue(ChatCap::Admin, ADMIN, Instant::now())
            .unwrap();
        hub.process_inbound_update(update(GROUP, 4242, "eve", &format!("/auth {token}")))
            .await;
        hub.process_inbound_update(update(GROUP, ADMIN, "alice", &format!("/auth {token}")))
            .await;
        let cfg = hub.config();
        assert_eq!(hub.acl.dynamic_chat_cap(&cfg, GROUP), None);
        let warned = calls
            .lock()
            .unwrap()
            .iter()
            .any(|(m, b)| m == "sendMessage" && b["chat_id"] == json!(ADMIN));
        assert!(warned);
        assert!(audited(&hub, "tg.auth_fail") >= 1);
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn unregistered_and_unaddressed_group_messages_are_silent() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        hub.process_inbound_update(update(GROUP, 4242, "eve", "/status"))
            .await;
        hub.acl
            .register_chat(&hub.config(), GROUP, "ops", ChatCap::Operator, ADMIN, 1)
            .unwrap();
        hub.process_inbound_update(update(GROUP, 4242, "eve", "just chatting"))
            .await;
        assert!(methods(&calls).is_empty());
        assert_eq!(audited(&hub, "tg.denied"), 0);
        // Addressed messages go through authorization.
        hub.process_inbound_update(update(GROUP, 4242, "eve", "@mh_bot hi"))
            .await;
        assert_eq!(audited(&hub, "tg.denied"), 1);
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn operator_chat_caps_admin_and_refuses_dm_only_and_dynamic_admin_commands() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        hub.acl
            .register_chat(&hub.config(), GROUP, "ops", ChatCap::Operator, ADMIN, 1)
            .unwrap();
        // Dynamic admin in Operator group gets static_admin = false and level = Operator.
        hub.acl
            .allow_user(
                &hub.config(),
                &UserTarget::Id(50),
                UserRole::Admin,
                ADMIN,
                1,
            )
            .unwrap();

        for text in [
            "/mode main auto-all",
            "/channel-token",
            "/yolo main",
            "/accounts add w claude",
        ] {
            hub.process_inbound_update(update(GROUP, ADMIN, "alice", text))
                .await;
        }
        // Dynamic user cannot run group ACL or accounts commands either.
        for text in ["/allow-user 6", "/users", "/accounts list"] {
            hub.process_inbound_update(update(GROUP, 50, "dynadmin", text))
                .await;
        }
        assert!(methods(&calls).is_empty());
        assert!(audited(&hub, "tg.denied") >= 1);
        assert!(hub.interactions.is_empty());
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn static_admin_group_allow_revoke_users_direct_and_audits_without_display_name() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        hub.acl
            .register_chat(&hub.config(), GROUP, "ops", ChatCap::Operator, ADMIN, 1)
            .unwrap();

        // 1. Reply-based /allow_user grants operator directly (no step-up interaction).
        let reply_allow: Update = serde_json::from_value(json!({
            "update_id": 10,
            "message": {
                "message_id": 11,
                "chat": { "id": GROUP, "type": "supergroup", "title": "ops" },
                "from": { "id": ADMIN, "is_bot": false, "first_name": "Alice" },
                "text": "/allow_user",
                "reply_to_message": {
                    "message_id": 9,
                    "chat": { "id": GROUP, "type": "supergroup", "title": "ops" },
                    "from": { "id": 777, "is_bot": false, "first_name": "No<User>", "last_name": "Ops\u{202E}" }
                }
            }
        }))
        .unwrap();
        hub.process_inbound_update(reply_allow).await;
        assert!(hub.interactions.is_empty());
        assert_eq!(
            hub.acl.user_role(&hub.config(), 777),
            Some(UserRole::Operator)
        );

        // 2. Granting `admin` in a group is refused with a clear reply.
        hub.process_inbound_update(update(GROUP, ADMIN, "alice", "/allow_user 778 admin"))
            .await;
        assert_eq!(hub.acl.user_role(&hub.config(), 778), None);

        // 3. `/users` renders HTML-escaped tg://user?id= link.
        hub.process_inbound_update(update(GROUP, ADMIN, "alice", "/users"))
            .await;
        let users_msg = calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(m, b)| {
                m == "sendMessage"
                    && b["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("tg://user?id=777"))
            })
            .map(|(_, b)| b["text"].as_str().unwrap().to_string())
            .expect("users output with tg://user link");
        assert!(users_msg.contains("<a href=\"tg://user?id=777\">No&lt;User&gt; Ops</a>"));

        // 4. Self-revoke and static admin revoke are cleanly rejected.
        hub.process_inbound_update(update(
            GROUP,
            ADMIN,
            "alice",
            &format!("/revoke_user {ADMIN}"),
        ))
        .await;
        assert_eq!(
            hub.acl.user_role(&hub.config(), ADMIN),
            Some(UserRole::Admin)
        );

        // 5. Direct /revoke_user removes 777 and emits tg.acl.revoke_user without raw display name.
        hub.process_inbound_update(update(GROUP, ADMIN, "alice", "/revoke_user 777"))
            .await;
        assert_eq!(hub.acl.user_role(&hub.config(), 777), None);

        let allow_audits = hub.core.audit.recent(&AuditQuery {
            limit: 10,
            action_prefix: Some("tg.acl.allow_user".to_string()),
            ..Default::default()
        });
        assert_eq!(allow_audits.len(), 1);
        assert_eq!(allow_audits[0].detail["target_id"], json!(777));
        assert_eq!(allow_audits[0].detail["role"], json!("operator"));
        assert_eq!(allow_audits[0].detail["source"], json!("reply"));
        assert_eq!(allow_audits[0].detail["chat_id"], json!(GROUP));
        assert!(!format!("{:?}", allow_audits[0]).contains("No<User>"));

        let revoke_audits = hub.core.audit.recent(&AuditQuery {
            limit: 10,
            action_prefix: Some("tg.acl.revoke_user".to_string()),
            ..Default::default()
        });
        assert_eq!(revoke_audits.len(), 1);
        assert_eq!(revoke_audits[0].detail["target_id"], json!(777));
        assert_eq!(revoke_audits[0].detail["role"], json!("operator"));
        assert_eq!(revoke_audits[0].detail["source"], json!("id"));
        assert_eq!(revoke_audits[0].detail["chat_id"], json!(GROUP));

        hub.shutdown().await;
    }

    #[tokio::test]
    async fn private_start_claims_and_confirm_binds() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        hub.acl
            .allow_user(
                &hub.config(),
                &UserTarget::Username("bob".to_string()),
                UserRole::Operator,
                ADMIN,
                now_unix(),
            )
            .unwrap();
        // Writing in a group does not claim.
        hub.process_inbound_update(update(GROUP, 50, "Bob", "/start"))
            .await;
        assert!(hub.interactions.is_empty());

        hub.process_inbound_update(update(50, 50, "Bob", "/start"))
            .await;
        assert_eq!(hub.interactions.len(), 1);
        assert_eq!(hub.acl.user_role(&hub.config(), 50), None);
        assert!(methods(&calls).contains(&"sendMessage".to_string()));

        let action = PendingAction::BindUser {
            user_id: 50,
            username_lc: "bob".to_string(),
        };
        execute_acl_action(&hub, &admin_dm(), action).await.unwrap();
        assert_eq!(
            hub.acl.user_role(&hub.config(), 50),
            Some(UserRole::Operator)
        );
        assert_eq!(audited(&hub, "tg.user_bound"), 1);
        hub.shutdown().await;
    }

    fn parse_allow_args(args: &str) -> Result<(UserTarget, UserRole), String> {
        let msg: Message = serde_json::from_value(json!({
            "message_id": 1,
            "chat": { "id": ADMIN, "type": "private" },
            "text": format!("/allow_user {args}"),
        }))
        .unwrap();
        let parsed = acl_target::parse_acl_target(&msg, args, None).map_err(|e| e.to_string())?;
        let role = parsed.role.unwrap_or(UserRole::Operator);
        if matches!(parsed.target, UserTarget::Username(_)) && role == UserRole::Admin {
            return Err(
                "A @username can be at most operator; use the numeric id for admin.".to_string(),
            );
        }
        Ok((parsed.target, role))
    }

    #[test]
    fn allow_args_and_auth_parsing() {
        assert!(parse_allow_args("@x admin").is_err());
        assert!(parse_allow_args("-100123").is_err());
        assert!(parse_allow_args("@a-b").is_err());
        assert_eq!(
            parse_allow_args("@X"),
            Ok((UserTarget::Username("x".to_string()), UserRole::Operator))
        );
        assert_eq!(
            parse_allow_args("7 admin"),
            Ok((UserTarget::Id(7), UserRole::Admin))
        );
        let auth = |text: &str| {
            let upd = update(GROUP, 1, "u", text);
            let msg = upd.message.unwrap();
            parse_auth_command(&msg, Some("mh_bot")).map(str::to_string)
        };
        assert_eq!(auth("/auth mhc_1").as_deref(), Some("mhc_1"));
        assert_eq!(auth("/auth@MH_BOT mhc_1").as_deref(), Some("mhc_1"));
        assert_eq!(auth("/auth@other_bot mhc_1"), None);
        assert_eq!(auth("/authx mhc_1"), None);
    }
}
