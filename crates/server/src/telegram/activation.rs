//! What a not yet authorized person may say in private: `/start` and `/activate <token>`.
//!
//! Security contract (`AGENTS.md` §3):
//! - Only those two inputs from a human in a private chat get a reply; everything else stays on
//!   the silent `tg.denied` path. Over a limit the bot is silent too.
//! - A message that is an `/activate` command or carries a user token never reaches an agent,
//!   whoever sent it and wherever. The token is never audited, logged or echoed.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::fleet::audit::AuditActor;
use crate::fleet::store_util::now_unix;
use crate::telegram::TelegramHub;
use crate::telegram::acl::{ActivateError, TelegramAcl, USER_TOKEN_PREFIX};
use crate::telegram::acl_target::sanitize_display_name;
use crate::telegram::auth::{InboundRateLimiter, audit_denied_action, resolve_principal_with_acl};
use crate::telegram::config::TelegramConfig;
use crate::telegram::strangers;
use crate::telegram::types::{Message, Update, User};

const ATTEMPTS_PER_USER: usize = 5;
const ATTEMPTS_GLOBAL: usize = 100;
const ATTEMPT_WINDOW: Duration = Duration::from_secs(15 * 60);
const STARTS_PER_USER: usize = 3;
const STARTS_GLOBAL: usize = 60;
const START_WINDOW: Duration = Duration::from_secs(60 * 60);
/// Hex digits after the prefix (128 bits).
const TOKEN_HEX_LEN: usize = 32;

const START_REPLY: &str = "👋 Bu botu kullanmak için davet gerekiyor. Yöneticiden aldığınız tokeni şöyle gönderin:\n<code>/activate &lt;token&gt;</code>";
const WELCOME_REPLY: &str =
    "✅ Erişiminiz açıldı. Artık mesaj yazabilir ve dosya gönderebilirsiniz.";
const FAILED_REPLY: &str = "❌ Token geçersiz, süresi dolmuş veya daha önce kullanılmış.";
const ACTIVE_REPLY: &str = "ℹ️ Erişiminiz zaten açık.";

/// Sliding-window limits with bounded memory (see [`InboundRateLimiter`]).
pub(super) struct ActivationLimits {
    attempts: InboundRateLimiter,
    all_attempts: InboundRateLimiter,
    starts: InboundRateLimiter,
    all_starts: InboundRateLimiter,
}

impl Default for ActivationLimits {
    fn default() -> Self {
        Self {
            attempts: InboundRateLimiter::new(ATTEMPTS_PER_USER, ATTEMPT_WINDOW),
            all_attempts: InboundRateLimiter::new(ATTEMPTS_GLOBAL, ATTEMPT_WINDOW),
            starts: InboundRateLimiter::new(STARTS_PER_USER, START_WINDOW),
            all_starts: InboundRateLimiter::new(STARTS_GLOBAL, START_WINDOW),
        }
    }
}

impl ActivationLimits {
    // Per user first, so one sender cannot use up the global allowance.
    fn attempt(&self, user_id: i64, now: Instant) -> bool {
        self.attempts.check_and_record_at(user_id, now)
            && self.all_attempts.check_and_record_at(0, now)
    }

    fn start(&self, user_id: i64, now: Instant) -> bool {
        self.starts.check_and_record_at(user_id, now) && self.all_starts.check_and_record_at(0, now)
    }
}

/// `(command, @target, argument)` of a slash command.
fn split_command(text: &str) -> Option<(&str, Option<&str>, &str)> {
    let rest = text.trim().strip_prefix('/')?;
    let (head, arg) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let (cmd, target) = match head.split_once('@') {
        Some((cmd, target)) => (cmd, Some(target)),
        None => (head, None),
    };
    Some((cmd, target, arg.trim()))
}

fn contains_token(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.match_indices(USER_TOKEN_PREFIX).any(|(at, prefix)| {
        lower[at + prefix.len()..]
            .bytes()
            .take_while(u8::is_ascii_hexdigit)
            .count()
            >= TOKEN_HEX_LEN
    })
}

/// Whether `msg` is an `/activate` command or carries a user token, in its text or caption.
pub(super) fn is_secret_message(msg: &Message) -> bool {
    [msg.text.as_deref(), msg.caption.as_deref()]
        .into_iter()
        .flatten()
        .any(|text| {
            contains_token(text)
                || split_command(text)
                    .is_some_and(|(cmd, _, _)| cmd.eq_ignore_ascii_case("activate"))
        })
}

/// The human who wrote `msg` themselves in their own private chat.
pub(super) fn private_sender<'a>(hub: &TelegramHub, msg: &'a Message) -> Option<&'a User> {
    if msg.sender_chat.is_some()
        || msg.via_bot.is_some()
        || msg.forward_origin.is_some()
        || msg.forward_from.is_some()
        || msg.forward_from_chat.is_some()
        || msg.chat.kind != "private"
    {
        return None;
    }
    msg.from
        .as_ref()
        .filter(|u| !u.is_bot && u.id == msg.chat.id && hub.bot_id() != Some(u.id))
}

pub(super) fn is_known(hub: &TelegramHub, cfg: &TelegramConfig, user_id: i64) -> bool {
    cfg.find_user(user_id).is_some() || hub.acl.dynamic_user(cfg, user_id).is_some()
}

/// Whether `text`'s `@target`, if any, names this bot.
fn for_this_bot(hub: &TelegramHub, target: Option<&str>) -> bool {
    target.is_none_or(|t| {
        hub.bot_username()
            .is_some_and(|bn| bn.eq_ignore_ascii_case(t))
    })
}

fn deny(hub: &TelegramHub, msg: &Message, update_id: i64, reason: &str) {
    hub.metrics.updates_denied.fetch_add(1, Ordering::Relaxed);
    audit_denied_action(
        &hub.core.audit,
        "tg.denied",
        Some(msg.chat.id),
        msg.from.as_ref().map(|u| u.id),
        update_id,
        reason,
    );
}

async fn say(hub: &TelegramHub, msg: &Message, html: &str) {
    let _ = hub
        .send_html(
            msg.chat.id,
            msg.message_thread_id,
            None,
            html.to_string(),
            None,
        )
        .await;
}

async fn delete(hub: &TelegramHub, msg: &Message) {
    if let Some(client) = hub.client()
        && client
            .delete_message(msg.chat.id, msg.message_id)
            .await
            .is_err()
    {
        eprintln!("[telegram] could not delete an /activate message");
    }
}

/// A private message for which [`is_secret_message`] holds. Returns `true` when it does, so the
/// caller never dispatches it.
pub(super) async fn handle_secret(
    hub: &Arc<TelegramHub>,
    cfg: &TelegramConfig,
    update: &Update,
    msg: &Message,
) -> bool {
    if !is_secret_message(msg) {
        return false;
    }
    let Some(from) = private_sender(hub, msg) else {
        deny(hub, msg, update.update_id, "activation_source_rejected");
        return true;
    };

    if is_known(hub, cfg, from.id) {
        // The usual gate (audit, rate limit) decides whether they get an answer.
        let principal = resolve_principal_with_acl(
            update,
            hub.bot_id(),
            cfg,
            Some(&hub.acl),
            &hub.core.audit,
            &hub.inbound_limiter,
        );
        if principal.is_some() {
            delete(hub, msg).await;
            say(hub, msg, ACTIVE_REPLY).await;
        }
        return true;
    }

    let token = msg
        .text
        .as_deref()
        .and_then(split_command)
        .filter(|(cmd, target, _)| {
            cmd.eq_ignore_ascii_case("activate") && for_this_bot(hub, *target)
        })
        .map(|(_, _, arg)| arg);
    let Some(token) = token else {
        deny(hub, msg, update.update_id, "user_not_allowlisted");
        return true;
    };
    if TelegramAcl::is_static_chat(cfg, msg.chat.id) {
        deny(hub, msg, update.update_id, "chat_not_allowlisted");
        return true;
    }
    if !hub.activation_limits.attempt(from.id, Instant::now()) {
        deny(hub, msg, update.update_id, "activation_rate_limited");
        return true;
    }

    let name = sanitize_display_name(&from.first_name, from.last_name.as_deref());
    // Consumed before any network call.
    let outcome = hub.acl.activate_user(
        cfg,
        token,
        from.id,
        name.as_deref(),
        from.username.as_deref(),
        now_unix(),
    );
    delete(hub, msg).await;
    let actor = AuditActor::new("telegram")
        .token(format!("tg:{}", from.id), format!("tg:{}", from.id))
        .peer_str(format!("tg:chat:{}", msg.chat.id));
    let reply = match outcome {
        Ok(done) => {
            hub.core.audit.ok(
                "tg.user.activate",
                actor,
                Some(from.id.to_string()),
                json!({
                    "user_id": from.id,
                    "token_id": done.token_id,
                    "label": done.label,
                    "issued_by": done.issued_by,
                }),
            );
            WELCOME_REPLY
        }
        Err(ActivateError::AlreadyActive) => ACTIVE_REPLY,
        Err(ActivateError::Invalid) => {
            deny(hub, msg, update.update_id, "activation_token_invalid");
            FAILED_REPLY
        }
        Err(ActivateError::Persist(err)) => {
            hub.core.audit.error(
                "tg.user.activate",
                actor,
                Some(from.id.to_string()),
                json!({ "user_id": from.id }),
                err,
            );
            FAILED_REPLY
        }
    };
    say(hub, msg, reply).await;
    true
}

/// `/start` from someone unknown. Returns `true` when consumed.
pub(super) async fn handle_start(
    hub: &Arc<TelegramHub>,
    cfg: &TelegramConfig,
    update_id: i64,
    msg: &Message,
) -> bool {
    let is_start = msg
        .text
        .as_deref()
        .and_then(split_command)
        .is_some_and(|(cmd, target, _)| {
            cmd.eq_ignore_ascii_case("start") && for_this_bot(hub, target)
        });
    if !is_start {
        return false;
    }
    let Some(from) = private_sender(hub, msg) else {
        return false;
    };
    if is_known(hub, cfg, from.id) || TelegramAcl::is_static_chat(cfg, msg.chat.id) {
        return false;
    }
    if !hub.activation_limits.start(from.id, Instant::now()) {
        deny(hub, msg, update_id, "start_rate_limited");
        return true;
    }
    deny(hub, msg, update_id, "activation_required");
    strangers::record(hub, cfg, msg).await;
    say(hub, msg, START_REPLY).await;
    true
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Barrier, Mutex};

    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::admin::agent::AdminAgentConfig;
    use crate::fleet::audit::{AuditQuery, AuditRecord};
    use crate::fleet::proto::FleetServerConfig;
    use crate::fleet::server::FleetState;
    use crate::fleet::tokens::AdminLevel;
    use crate::telegram::TelegramRuntimePatch;
    use crate::telegram::acl::{
        ACL_DIR, ACL_FILE_NAME, MAX_USER_TOKENS_PER_ADMIN, USER_TOKEN_TTL_SECS, UserRole,
        UserTarget,
    };
    use crate::telegram::acl_cmd::handle_user_token;
    use crate::telegram::auth::TgPrincipal;
    use crate::telegram::config::{ChatRole, TelegramChatRule, TelegramUserRule};

    const ADMIN: i64 = 1111;
    const NOW: u64 = 1_700_000_000;
    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    fn cfg() -> TelegramConfig {
        TelegramConfig {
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
        }
    }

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

    async fn hub(dir: &Path) -> (Arc<TelegramHub>, Calls) {
        let (base, calls) = mock().await;
        let cfg = TelegramConfig {
            enabled: false, // no getMe/poller tasks
            bot_token: Some("123456789:AAAactivationTestToken012345678".to_string()),
            api_base: base,
            data_dir: Some(dir.to_path_buf()),
            ..cfg()
        };
        let core = Arc::new(FleetState::new(FleetServerConfig::default(), None)).admin_core();
        let hub = TelegramHub::spawn(cfg, core, AdminAgentConfig::default(), None).unwrap();
        hub.update_runtime_config(TelegramRuntimePatch {
            enabled: Some(true),
            ..TelegramRuntimePatch::default()
        })
        .unwrap();
        hub.set_bot_identity(999, Some("mh_bot".to_string()));
        hub.core
            .audit
            .set_denial_coalescing(1000, Duration::from_secs(60));
        (hub, calls)
    }

    fn update(chat: i64, from: i64, text: &str) -> Update {
        let kind = if chat > 0 { "private" } else { "supergroup" };
        serde_json::from_value(json!({
            "update_id": 1,
            "message": {
                "message_id": 5,
                "chat": { "id": chat, "type": kind },
                "from": { "id": from, "is_bot": false, "first_name": "Veli", "username": format!("u{from}") },
                "text": text,
            }
        }))
        .unwrap()
    }

    async fn dm(hub: &Arc<TelegramHub>, from: i64, text: &str) {
        hub.process_inbound_update(update(from, from, text)).await;
    }

    fn issue(hub: &TelegramHub, label: Option<&str>) -> String {
        hub.acl
            .issue_user_token(&hub.config(), label, ADMIN, now_unix())
            .unwrap()
            .token
    }

    fn texts(calls: &Calls, chat: i64) -> Vec<String> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, b)| m == "sendMessage" && b["chat_id"] == json!(chat))
            .filter_map(|(_, b)| b["text"].as_str().map(str::to_string))
            .collect()
    }

    fn records(hub: &TelegramHub) -> Vec<AuditRecord> {
        hub.core.audit.recent(&AuditQuery {
            limit: 100,
            ..Default::default()
        })
    }

    fn denied_for(hub: &TelegramHub, reason: &str) -> usize {
        records(hub)
            .iter()
            .filter(|r| r.action == "tg.denied" && r.error.as_deref() == Some(reason))
            .count()
    }

    fn role(hub: &TelegramHub, user: i64) -> Option<UserRole> {
        hub.acl.user_role(&hub.config(), user)
    }

    #[tokio::test]
    async fn start_then_activate_binds_a_viewer_and_keeps_the_token_out_of_audit() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        let token = issue(&hub, Some("Ayşe"));
        assert!(token.starts_with("mhu_") && token.len() == 36);

        dm(&hub, 50, "/start").await;
        assert!(texts(&calls, 50)[0].contains("/activate"));
        dm(&hub, 50, &format!("/activate@MH_BOT {token}")).await;

        assert_eq!(role(&hub, 50), Some(UserRole::Viewer));
        assert_eq!(texts(&calls, 50)[1], WELCOME_REPLY);
        assert!(calls.lock().unwrap().iter().any(|c| c.0 == "deleteMessage"));
        let entry = hub.acl.snapshot(now_unix()).users.remove(0);
        assert_eq!(entry.display_name.as_deref(), Some("Ayşe"));
        assert_eq!(entry.added_by, ADMIN);
        let activated: Vec<AuditRecord> = records(&hub)
            .into_iter()
            .filter(|r| r.action == "tg.user.activate")
            .collect();
        assert_eq!(activated.len(), 1);
        assert_eq!(activated[0].detail["user_id"], json!(50));
        assert_eq!(activated[0].detail["label"], json!("Ayşe"));

        let update = update(50, 50, "hi");
        let principal = resolve_principal_with_acl(
            &update,
            Some(999),
            &hub.config(),
            Some(&hub.acl),
            &hub.core.audit,
            &InboundRateLimiter::default(),
        )
        .unwrap();
        assert_eq!(principal.level, AdminLevel::Viewer);
        assert_eq!(principal.toolset, harness_core::tools::Toolset::ReadOnly);
        assert!(!principal.static_admin);
        assert!(!format!("{:?}", records(&hub)).contains(&token));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn used_and_wrong_tokens_get_the_same_generic_reply() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        let token = issue(&hub, None);
        dm(&hub, 50, &format!("/activate {token}")).await;
        dm(&hub, 51, &format!("/activate {token}")).await;
        dm(&hub, 52, "/activate mhu_00000000000000000000000000000000").await;
        dm(&hub, 53, "/activate").await;

        assert_eq!(role(&hub, 50), Some(UserRole::Viewer));
        for user in [51, 52, 53] {
            assert_eq!(role(&hub, user), None);
            assert_eq!(texts(&calls, user), vec![FAILED_REPLY.to_string()]);
        }
        assert_eq!(denied_for(&hub, "activation_token_invalid"), 3);
        // Without a label the sanitized Telegram name is used.
        let entry = hub.acl.snapshot(now_unix()).users.remove(0);
        assert_eq!(entry.display_name.as_deref(), Some("Veli"));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn only_start_from_unknown_users_is_answered() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        dm(&hub, 50, "merhaba").await;
        dm(&hub, 50, "/status").await;
        dm(&hub, 50, "/start@other_bot").await;
        dm(&hub, ADMIN, "/start").await;
        let mut forwarded = update(51, 51, "/start");
        if let Some(msg) = forwarded.message.as_mut() {
            msg.forward_origin = Some(json!({}));
        }
        hub.process_inbound_update(forwarded).await;
        assert!(calls.lock().unwrap().is_empty());
        assert_eq!(denied_for(&hub, "chat_not_allowlisted"), 3);

        for _ in 0..=STARTS_PER_USER {
            dm(&hub, 52, "/start").await;
        }
        assert_eq!(texts(&calls, 52).len(), STARTS_PER_USER);
        assert_eq!(denied_for(&hub, "start_rate_limited"), 1);
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn attempts_over_the_limit_are_silent_and_burn_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        let token = issue(&hub, None);
        for _ in 0..ATTEMPTS_PER_USER {
            dm(&hub, 50, "/activate nope").await;
        }
        dm(&hub, 50, &format!("/activate {token}")).await;
        assert_eq!(role(&hub, 50), None);
        assert_eq!(texts(&calls, 50).len(), ATTEMPTS_PER_USER);
        assert_eq!(denied_for(&hub, "activation_rate_limited"), 1);
        dm(&hub, 51, &format!("/activate {token}")).await;
        assert_eq!(role(&hub, 51), Some(UserRole::Viewer));
        hub.shutdown().await;
    }

    fn stored(dir: &Path) -> Vec<(i64, String)> {
        let now = i64::try_from(now_unix()).unwrap();
        strangers::load(&strangers::inbox_path(dir), now)
            .into_iter()
            .map(|m| (m.chat_id, m.text))
            .collect()
    }

    #[tokio::test]
    async fn refused_messages_of_strangers_are_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        dm(&hub, 50, "merhaba").await;
        assert!(calls.lock().unwrap().is_empty(), "no reply to a stranger");
        dm(&hub, 51, "/start").await;

        assert_eq!(
            stored(dir.path()),
            vec![(50, "merhaba".to_string()), (51, "/start".to_string())]
        );
        assert_eq!(denied_for(&hub, "chat_not_allowlisted"), 1);
        assert_eq!(denied_for(&hub, "activation_required"), 1);
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn tokens_groups_bots_and_known_users_are_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, _calls) = hub(dir.path()).await;
        let token = issue(&hub, None);
        dm(&hub, 50, &token).await;
        dm(&hub, 50, "/activate nope").await;
        dm(&hub, ADMIN, "/help").await;
        hub.process_inbound_update(update(-100, 50, "grup")).await;
        let mut bot = update(52, 52, "beep");
        if let Some(from) = bot.message.as_mut().and_then(|m| m.from.as_mut()) {
            from.is_bot = true;
        }
        hub.process_inbound_update(bot).await;
        let mut forwarded = update(53, 53, "fwd");
        if let Some(msg) = forwarded.message.as_mut() {
            msg.forward_origin = Some(json!({}));
        }
        hub.process_inbound_update(forwarded).await;
        let mut edited = update(54, 54, "edit");
        edited.message = None;
        edited.edited_message = Some(json!({}));
        hub.process_inbound_update(edited).await;
        // A newly activated user is known from then on.
        dm(&hub, 55, &format!("/activate {token}")).await;
        dm(&hub, 55, "/help").await;

        assert!(stored(dir.path()).is_empty(), "{:?}", stored(dir.path()));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn token_messages_never_go_further() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        let token = issue(&hub, None);

        // Group: no reply, not consumed.
        hub.process_inbound_update(update(-100, ADMIN, &format!("/activate {token}")))
            .await;
        assert!(calls.lock().unwrap().is_empty());
        assert_eq!(hub.acl.user_tokens(now_unix()).len(), 1);

        // Authorized users are told they are active; the token stays unused.
        dm(&hub, ADMIN, &format!("/activate {token}")).await;
        dm(&hub, ADMIN, &format!("/ask {token}")).await;
        assert_eq!(texts(&calls, ADMIN), vec![ACTIVE_REPLY.to_string(); 2]);
        assert_eq!(hub.acl.user_tokens(now_unix()).len(), 1);

        // A bare token from a stranger is not an accepted input.
        dm(&hub, 50, &token).await;
        assert!(texts(&calls, 50).is_empty());
        assert_eq!(role(&hub, 50), None);
        assert_eq!(denied_for(&hub, "user_not_allowlisted"), 1);
        assert!(!format!("{:?}", records(&hub)).contains(&token));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn user_token_command_issues_lists_and_revokes() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        let admin = TgPrincipal {
            user_id: ADMIN,
            user_name: "alice".to_string(),
            chat_id: ADMIN,
            thread_id: None,
            level: AdminLevel::Admin,
            toolset: harness_core::tools::Toolset::Admin,
            static_admin: true,
        };
        let in_group = TgPrincipal {
            chat_id: -100,
            ..admin.clone()
        };
        let viewer = TgPrincipal {
            level: AdminLevel::Viewer,
            ..admin.clone()
        };
        handle_user_token(&hub, &in_group, 5, "x").await;
        handle_user_token(&hub, &viewer, 5, "x").await;
        assert!(calls.lock().unwrap().is_empty());
        assert!(hub.acl.user_tokens(now_unix()).is_empty());
        assert_eq!(denied_for_command(&hub), 2);

        handle_user_token(&hub, &admin, 5, "Ayşe").await;
        let issued = texts(&calls, ADMIN).remove(0);
        let at = issued.find("mhu_").unwrap();
        let token = issued[at..at + 36].to_string();
        let id = hub.acl.user_tokens(now_unix())[0].id.clone();

        handle_user_token(&hub, &admin, 5, "list").await;
        let listed = texts(&calls, ADMIN).remove(1);
        assert!(listed.contains(&id) && listed.contains("Ayşe"));
        assert!(!listed.contains("mhu_"));

        handle_user_token(&hub, &admin, 5, &format!("revoke {id}")).await;
        assert!(hub.acl.user_tokens(now_unix()).is_empty());
        dm(&hub, 50, &format!("/activate {token}")).await;
        assert_eq!(role(&hub, 50), None);
        let all = format!("{:?}", records(&hub));
        assert!(all.contains("tg.user_token.issue") && all.contains("tg.user_token.revoke"));
        assert!(!all.contains(&token));
        hub.shutdown().await;
    }

    fn denied_for_command(hub: &TelegramHub) -> usize {
        records(hub)
            .iter()
            .filter(|r| r.action == "tg.denied" && r.detail["command"] == json!("user_token"))
            .count()
    }

    #[tokio::test]
    async fn revoked_user_needs_a_new_token() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, calls) = hub(dir.path()).await;
        let token = issue(&hub, None);
        dm(&hub, 50, &format!("/activate {token}")).await;
        hub.acl
            .revoke_user(&hub.config(), &UserTarget::Id(50), ADMIN, now_unix())
            .unwrap();
        assert_eq!(role(&hub, 50), None);
        dm(&hub, 50, "hello").await;
        assert_eq!(denied_for(&hub, "chat_not_allowlisted"), 1);
        dm(&hub, 50, &format!("/activate {token}")).await;
        assert_eq!(role(&hub, 50), None);
        assert_eq!(texts(&calls, 50).last().unwrap(), FAILED_REPLY);
        let fresh = issue(&hub, None);
        dm(&hub, 50, &format!("/activate {fresh}")).await;
        assert_eq!(role(&hub, 50), Some(UserRole::Viewer));
        hub.shutdown().await;
    }

    #[test]
    fn tokens_expire_and_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let acl = TelegramAcl::load(Some(dir.path()));
        let cfg = cfg();
        assert!(acl.issue_user_token(&cfg, None, 50, NOW).is_err());
        let issued = acl.issue_user_token(&cfg, None, ADMIN, NOW).unwrap();
        assert_eq!(issued.expires_at, NOW + USER_TOKEN_TTL_SECS);
        assert_eq!(
            acl.activate_user(&cfg, &issued.token, 50, None, None, issued.expires_at),
            Err(ActivateError::Invalid)
        );
        for _ in 0..MAX_USER_TOKENS_PER_ADMIN {
            acl.issue_user_token(&cfg, None, ADMIN, issued.expires_at)
                .unwrap();
        }
        assert!(
            acl.issue_user_token(&cfg, None, ADMIN, issued.expires_at)
                .is_err()
        );
    }

    #[test]
    fn a_token_from_a_removed_admin_is_dead() {
        let dir = tempfile::tempdir().unwrap();
        let acl = TelegramAcl::load(Some(dir.path()));
        let cfg = cfg();
        acl.allow_user(&cfg, &UserTarget::Id(70), UserRole::Admin, ADMIN, NOW)
            .unwrap();
        let issued = acl.issue_user_token(&cfg, None, 70, NOW).unwrap();
        acl.revoke_user(&cfg, &UserTarget::Id(70), ADMIN, NOW)
            .unwrap();
        assert_eq!(
            acl.activate_user(&cfg, &issued.token, 50, None, None, NOW),
            Err(ActivateError::Invalid)
        );
    }

    #[cfg(unix)]
    #[test]
    fn only_the_hash_is_stored_and_tokens_survive_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg();
        let issued = TelegramAcl::load(Some(dir.path()))
            .issue_user_token(&cfg, Some("Ali"), ADMIN, NOW)
            .unwrap();
        let path = dir.path().join(ACL_DIR).join(ACL_FILE_NAME);
        let stored = std::fs::read_to_string(path).unwrap();
        assert!(!stored.contains(&issued.token));
        assert!(!stored.contains(&issued.token[USER_TOKEN_PREFIX.len()..]));
        assert!(stored.contains("token_sha256"));

        let acl = TelegramAcl::load(Some(dir.path()));
        assert!(acl.load_error().is_none(), "{:?}", acl.load_error());
        let done = acl
            .activate_user(&cfg, &issued.token, 50, None, None, NOW)
            .unwrap();
        assert_eq!(done.label.as_deref(), Some("Ali"));
        assert_eq!(done.issued_by, ADMIN);
        let acl = TelegramAcl::load(Some(dir.path()));
        assert_eq!(acl.user_role(&cfg, 50), Some(UserRole::Viewer));
        assert!(acl.user_tokens(NOW).is_empty());
    }

    #[test]
    fn tokens_round_trip_through_the_database() {
        let cfg = cfg();
        let db = Arc::new(crate::db::ServerDb::open_in_memory().unwrap());
        let issued = TelegramAcl::load_with_db(None, Arc::clone(&db))
            .issue_user_token(&cfg, None, ADMIN, NOW)
            .unwrap();
        let acl = TelegramAcl::load_with_db(None, db);
        assert!(acl.load_error().is_none(), "{:?}", acl.load_error());
        assert!(
            acl.activate_user(&cfg, &issued.token, 50, None, None, NOW)
                .is_ok()
        );
    }

    #[test]
    fn two_racing_consumers_get_one_winner() {
        let dir = tempfile::tempdir().unwrap();
        let acl = TelegramAcl::load(Some(dir.path()));
        let cfg = cfg();
        let token = acl.issue_user_token(&cfg, None, ADMIN, NOW).unwrap().token;
        let barrier = Barrier::new(2);
        let results: Vec<_> = std::thread::scope(|scope| {
            [50, 51]
                .map(|user| {
                    let (acl, cfg, token, barrier) = (&acl, &cfg, &token, &barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        acl.activate_user(cfg, token, user, None, None, NOW)
                    })
                })
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(results.contains(&Err(ActivateError::Invalid)));
        let bound = [50, 51]
            .iter()
            .filter(|id| acl.user_role(&cfg, **id).is_some())
            .count();
        assert_eq!(bound, 1);
    }

    #[test]
    fn a_failed_save_grants_nothing_and_keeps_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let acl = TelegramAcl::load(Some(dir.path()));
        let cfg = cfg();
        let token = acl.issue_user_token(&cfg, None, ADMIN, NOW).unwrap().token;
        let acl_dir = dir.path().join(ACL_DIR);
        std::fs::remove_dir_all(&acl_dir).unwrap();
        std::fs::write(&acl_dir, "not a directory").unwrap();

        let failed = acl.activate_user(&cfg, &token, 50, None, None, NOW);
        assert!(
            matches!(&failed, Err(ActivateError::Persist(e)) if !e.contains(&token)),
            "{failed:?}"
        );
        assert_eq!(acl.user_role(&cfg, 50), None);
        assert_eq!(acl.user_tokens(NOW).len(), 1);

        std::fs::remove_file(&acl_dir).unwrap();
        assert!(acl.activate_user(&cfg, &token, 50, None, None, NOW).is_ok());
    }
}
