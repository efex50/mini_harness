use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::admin::agent::{AdminAgent, AdminAgentConfig};
use crate::admin::tools::{AdminMcpOptions, admin_tool_schemas_with_opts, is_telegram_read_action};
use crate::config::BackendPreset;
use crate::fleet::audit::{AuditLog, AuditQuery};
use crate::fleet::events::FleetEvent;
use crate::fleet::proto::FleetServerConfig;
use crate::fleet::server::FleetState;
use crate::fleet::tokens::AdminLevel;
use crate::serve_config::ServeConfig;
use crate::telegram::TelegramHub;
use crate::telegram::auth::{InboundRateLimiter, resolve_principal};
use crate::telegram::client::{BotToken, TelegramClient, TelegramError, sanitize_filename};
use crate::telegram::config::{
    ChatRole, TelegramChatRule, TelegramConfig, TelegramMode, TelegramUserRule,
    read_private_secret_file,
};
use crate::telegram::dispatch::{ParsedCommand, parse_message_command};
use crate::telegram::interact::{
    ExternalTarget, InteractionKind, InteractionStore, PendingAction, PendingInteraction,
    TakeOutcome,
};
use crate::telegram::notify::{
    AlertCoalescer, CoalesceKey, chat_allows_approval_buttons, format_fleet_event_html,
};
use crate::telegram::ratelimit::OutboundRateLimiter;
use crate::telegram::render::{
    MAX_CHUNK_CHARS, RenderedOutput, escape_html, render_text, split_html_preserving_pre,
};
use crate::telegram::state::{PollerLock, UpdateStateStore};
use crate::telegram::types::{BotCommand, CallbackQuery, Chat, Message, Update, User};

fn sample_config() -> TelegramConfig {
    TelegramConfig {
        route: Default::default(),
        media_reader: Default::default(),
        enabled: true,
        mode: TelegramMode::Poll,
        bot_token: Some("123456789:AAFakeTestTokenForUnitTests0123456789".to_string()),
        users: vec![
            TelegramUserRule {
                id: 1111,
                name: "alice".to_string(),
            },
            TelegramUserRule {
                id: 2222,
                name: "bob".to_string(),
            },
        ],
        chats: vec![
            TelegramChatRule {
                id: 1111,
                thread_id: None,
                role: ChatRole::Admin,
                users: vec![],
                events: vec![],
                approvals: true,
            },
            TelegramChatRule {
                id: -10012345,
                thread_id: Some(42),
                role: ChatRole::Admin,
                users: vec![1111],
                events: vec!["worker.offline".to_string()],
                approvals: true,
            },
            TelegramChatRule {
                id: -10099999,
                thread_id: None,
                role: ChatRole::Notify,
                users: vec![],
                events: vec![],
                approvals: true, // must be forced false by validation
            },
        ],
        ..TelegramConfig::default()
    }
}

fn make_user(id: i64, is_bot: bool) -> User {
    User {
        id,
        is_bot,
        first_name: format!("u{id}"),
        username: Some(format!("user{id}")),
    }
}

fn make_message(chat_id: i64, chat_kind: &str, from: Option<User>, text: &str) -> Message {
    Message {
        message_id: 100,
        message_thread_id: None,
        from,
        sender_chat: None,
        chat: Chat {
            id: chat_id,
            kind: chat_kind.to_string(),
            title: None,
            username: None,
        },
        date: Some(1_700_000_000),
        text: Some(text.to_string()),
        caption: None,
        reply_to_message: None,
        forward_origin: None,
        forward_from: None,
        forward_from_chat: None,
        via_bot: None,
        photo: Vec::new(),
        voice: None,
        audio: None,
        document: None,
        video_note: None,
        animation: None,
        video: None,
    }
}

#[tokio::test]
async fn bot_token_never_leaks_in_debug_display_or_errors() {
    let secret = "987654321:AASuperSecretBotTokenXYZ987654321000";
    let tok = BotToken::new(secret).unwrap();
    assert_eq!(format!("{tok}"), "bot***");
    assert_eq!(format!("{tok:?}"), "bot***");
    assert!(!format!("{tok:?}").contains(secret));

    // 1. DNS failure error must not contain token.
    let dns_cli = TelegramClient::new(
        tok.clone(),
        Some("https://nonexistent.invalid.example".to_string()),
    )
    .unwrap();
    let dns_err = dns_cli.get_me().await.unwrap_err();
    assert!(!dns_err.to_string().contains(secret), "{dns_err}");
    assert!(!format!("{dns_err:?}").contains(secret));

    // 2. TCP connect refused error must not contain token.
    let unused_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unused_addr = unused_listener.local_addr().unwrap();
    drop(unused_listener);
    let conn_cli = TelegramClient::new(tok.clone(), Some(format!("http://{unused_addr}"))).unwrap();
    let conn_err = conn_cli.get_me().await.unwrap_err();
    assert!(!conn_err.to_string().contains(secret), "{conn_err}");

    // 3. HTTP error echoing the token back in description must still be scrubbed.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let secret_clone = secret.to_string();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf).await;
            let body = json!({
                "ok": false,
                "error_code": 401,
                "description": format!("Unauthorized for /bot{secret_clone}/getMe token={secret_clone}")
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });
    let http_cli = TelegramClient::new(tok, Some(format!("http://{addr}"))).unwrap();
    let http_err = http_cli.get_me().await.unwrap_err();
    assert!(!http_err.to_string().contains(secret), "{http_err}");
    assert!(!format!("{http_err:?}").contains(secret));
    assert!(matches!(http_err, TelegramError::Api { status: 401, .. }));

    // 4. Rendered output must scrub bot token and mht_ tokens.
    let rendered = render_text(
        &format!("err https://api.telegram.org/bot{secret}/sendMessage and mht_secretvalue123456"),
        Some(secret),
        false,
        "out.txt",
    );
    let RenderedOutput::Chunks(chunks) = rendered else {
        panic!("expected chunks");
    };
    assert!(!chunks[0].contains(secret));
    assert!(!chunks[0].contains("mht_secretvalue123456"));
}

#[test]
fn config_validation_enforces_group_users_notify_approvals_and_private_files() {
    let mut cfg = sample_config();
    cfg.validate_and_normalize().unwrap();
    // Notify chat must have approvals forced false!
    let notify = cfg.find_chat(-10099999, None).unwrap();
    assert_eq!(notify.role, ChatRole::Notify);
    assert!(!notify.approvals);
    assert!(!chat_allows_approval_buttons(notify));

    // Admin group with empty users must be rejected.
    let mut bad = sample_config();
    bad.chats.push(TelegramChatRule {
        id: -10077777,
        thread_id: None,
        role: ChatRole::Admin,
        users: vec![],
        events: vec![],
        approvals: true,
    });
    assert!(bad.validate_and_normalize().is_err());

    // Symlink & world-readable secret files must be rejected.
    let dir = tempfile::tempdir().unwrap();
    let token_path = dir.path().join("tg.token");
    std::fs::write(&token_path, "12345:AAValidToken\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_private_secret_file(&token_path).is_err());

        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_private_secret_file(&token_path).unwrap(),
            "12345:AAValidToken"
        );

        let symlink_path = dir.path().join("tg_link.token");
        std::os::unix::fs::symlink(&token_path, &symlink_path).unwrap();
        assert!(read_private_secret_file(&symlink_path).is_err());
    }
}

#[test]
fn serve_toml_parses_telegram_tables_and_relative_paths() {
    let dir = tempfile::tempdir().unwrap();
    let toml_path = dir.path().join("serve.toml");
    std::fs::write(
        &toml_path,
        r#"
[server]
profile = "lan"

[telegram]
enabled = true
mode = "poll"
bot_token_file = "tg_token"
webhook_secret_file = "tg_wh"
max_sessions = 3
approval_ttl_secs = 90

[[telegram.users]]
id = 11111111
name = "efe"

[[telegram.chats]]
id = 11111111
role = "admin"
approvals = true

[[telegram.chats]]
id = -1001234567890
role = "admin"
users = [11111111, 22222222]
thread_id = 42
approvals = true

[[telegram.chats]]
id = -1009876543210
role = "notify"
events = ["worker.offline", "task.failed"]
approvals = true
"#,
    )
    .unwrap();
    let cfg = ServeConfig::load(&toml_path).unwrap();
    assert_eq!(cfg.telegram.enabled, Some(true));
    assert_eq!(cfg.telegram.mode, Some(TelegramMode::Poll));
    assert_eq!(
        cfg.telegram.bot_token_file.unwrap(),
        dir.path().join("tg_token")
    );
    assert_eq!(
        cfg.telegram.webhook_secret_file.unwrap(),
        dir.path().join("tg_wh")
    );
    assert_eq!(cfg.telegram.max_sessions, Some(3));
    assert_eq!(cfg.telegram.approval_ttl_secs, Some(90));
    assert_eq!(cfg.telegram.users.len(), 1);
    assert_eq!(cfg.telegram.chats.len(), 3);
    assert_eq!(cfg.telegram.chats[1].users, vec![11111111, 22222222]);
    assert_eq!(cfg.telegram.chats[1].thread_id, Some(42));
    // Notify chat forced approvals = false.
    assert!(!cfg.telegram.chats[2].approvals);
}

#[test]
fn auth_is_strictly_fail_closed_and_audits_tg_denied() {
    let mut cfg = sample_config();
    cfg.validate_and_normalize().unwrap();
    let audit = AuditLog::memory();
    let limiter = InboundRateLimiter::new(10, Duration::from_secs(60));
    let bot_id = Some(999_999);

    let denied_cases: Vec<(&str, Update)> = vec![
        // Unknown user in DM
        (
            "unknown user",
            Update {
                update_id: 1,
                message: Some(make_message(
                    9999,
                    "private",
                    Some(make_user(9999, false)),
                    "/status",
                )),
                edited_message: None,
                channel_post: None,
                edited_channel_post: None,
                callback_query: None,
            },
        ),
        // Notify chat inbound
        (
            "notify chat",
            Update {
                update_id: 2,
                message: Some(make_message(
                    -10099999,
                    "supergroup",
                    Some(make_user(1111, false)),
                    "/status",
                )),
                edited_message: None,
                channel_post: None,
                edited_channel_post: None,
                callback_query: None,
            },
        ),
        // Group user not in chat.users (bob is global admin 2222, but group only lists 1111)
        (
            "group user not listed",
            Update {
                update_id: 3,
                message: Some(Message {
                    message_thread_id: Some(42),
                    ..make_message(
                        -10012345,
                        "supergroup",
                        Some(make_user(2222, false)),
                        "/status",
                    )
                }),
                edited_message: None,
                channel_post: None,
                edited_channel_post: None,
                callback_query: None,
            },
        ),
        // DM chat.id != from.id
        (
            "dm mismatch",
            Update {
                update_id: 4,
                message: Some(make_message(
                    1111,
                    "private",
                    Some(make_user(2222, false)),
                    "/status",
                )),
                edited_message: None,
                channel_post: None,
                edited_channel_post: None,
                callback_query: None,
            },
        ),
        // sender_chat set (anonymous group admin)
        (
            "sender_chat",
            Update {
                update_id: 5,
                message: Some(Message {
                    sender_chat: Some(Chat {
                        id: -10012345,
                        kind: "supergroup".to_string(),
                        title: None,
                        username: None,
                    }),
                    ..make_message(1111, "private", Some(make_user(1111, false)), "/status")
                }),
                edited_message: None,
                channel_post: None,
                edited_channel_post: None,
                callback_query: None,
            },
        ),
        // is_bot = true
        (
            "is_bot",
            Update {
                update_id: 6,
                message: Some(make_message(
                    1111,
                    "private",
                    Some(make_user(1111, true)),
                    "/status",
                )),
                edited_message: None,
                channel_post: None,
                edited_channel_post: None,
                callback_query: None,
            },
        ),
        // forward_origin set
        (
            "forward_origin",
            Update {
                update_id: 7,
                message: Some(Message {
                    forward_origin: Some(json!({ "type": "user" })),
                    ..make_message(1111, "private", Some(make_user(1111, false)), "/status")
                }),
                edited_message: None,
                channel_post: None,
                edited_channel_post: None,
                callback_query: None,
            },
        ),
        // via_bot set
        (
            "via_bot",
            Update {
                update_id: 8,
                message: Some(Message {
                    via_bot: Some(make_user(888, true)),
                    ..make_message(1111, "private", Some(make_user(1111, false)), "/status")
                }),
                edited_message: None,
                channel_post: None,
                edited_channel_post: None,
                callback_query: None,
            },
        ),
        // edited_message
        (
            "edited_message",
            Update {
                update_id: 9,
                message: None,
                edited_message: Some(json!({ "message_id": 1 })),
                channel_post: None,
                edited_channel_post: None,
                callback_query: None,
            },
        ),
        // channel_post
        (
            "channel_post",
            Update {
                update_id: 10,
                message: None,
                edited_message: None,
                channel_post: Some(json!({ "message_id": 2 })),
                edited_channel_post: None,
                callback_query: None,
            },
        ),
        // Missing from
        (
            "missing_from",
            Update {
                update_id: 11,
                message: Some(make_message(1111, "private", None, "/status")),
                edited_message: None,
                channel_post: None,
                edited_channel_post: None,
                callback_query: None,
            },
        ),
    ];

    for (label, upd) in denied_cases {
        assert!(
            resolve_principal(&upd, bot_id, &cfg, &audit, &limiter).is_none(),
            "case `{label}` must be denied"
        );
    }

    let records = audit.recent(&AuditQuery {
        limit: 100,
        action_prefix: Some("tg.denied".to_string()),
        ..Default::default()
    });
    assert!(records.len() >= 11, "expected tg.denied audit entries");
    assert!(
        records
            .iter()
            .all(|r| r.actor.role.as_deref() == Some("telegram"))
    );

    // Authorized DM succeeds and sets expected AuditActor fields.
    let ok_dm = Update {
        update_id: 20,
        message: Some(make_message(
            1111,
            "private",
            Some(make_user(1111, false)),
            "/status",
        )),
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: None,
    };
    let p = resolve_principal(&ok_dm, bot_id, &cfg, &audit, &limiter).expect("dm authorized");
    assert_eq!(p.user_id, 1111);
    assert_eq!(p.user_name, "alice");
    let actor = p.audit_actor();
    assert_eq!(actor.role.as_deref(), Some("telegram"));
    assert_eq!(actor.token_id.as_deref(), Some("tg:1111"));
    assert_eq!(actor.token_name.as_deref(), Some("alice"));
    assert_eq!(actor.peer.as_deref(), Some("tg:chat:1111"));
    assert_eq!(actor.admin_level.as_deref(), Some("admin"));

    // Authorized group topic succeeds for 1111; rate limiter kicks in after 10 total calls.
    let ok_group = Update {
        update_id: 21,
        message: Some(Message {
            message_thread_id: Some(42),
            ..make_message(
                -10012345,
                "supergroup",
                Some(make_user(1111, false)),
                "/status",
            )
        }),
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: None,
    };
    for _ in 0..9 {
        assert!(resolve_principal(&ok_group, bot_id, &cfg, &audit, &limiter).is_some());
    }
    // 11th request in same minute is rate-limited.
    assert!(resolve_principal(&ok_group, bot_id, &cfg, &audit, &limiter).is_none());

    // Callback query on a bot-authored message succeeds for authorized user.
    let ok_cb = Update {
        update_id: 30,
        message: None,
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: Some(CallbackQuery {
            id: "cb1".to_string(),
            from: make_user(1111, false),
            message: Some(Message {
                message_thread_id: Some(42),
                ..make_message(
                    -10012345,
                    "supergroup",
                    Some(make_user(999_999, true)),
                    "approve?",
                )
            }),
            data: Some("tg_abc:1".to_string()),
        }),
    };
    let fresh_limiter = InboundRateLimiter::default();
    assert!(resolve_principal(&ok_cb, bot_id, &cfg, &audit, &fresh_limiter).is_some());
}

#[test]
fn interact_prevents_button_hijack_replay_mismatch_and_sweeps_expiry() {
    let store = InteractionStore::new();
    let nonce = InteractionStore::generate_nonce();
    assert!(nonce.starts_with("tg_"));
    let data = InteractionStore::callback_data(&nonce, 1);
    assert!(
        data.len() <= 64,
        "callback_data exceeded 64 bytes: {}",
        data.len()
    );

    let now = Instant::now();
    store.insert(PendingInteraction {
        nonce: nonce.clone(),
        kind: InteractionKind::Confirm {
            action: PendingAction::ExecCmd {
                worker_id: "w1".to_string(),
                command: "uptime".to_string(),
            },
            summary: "exec".to_string(),
        },
        chat_id: -10012345,
        message_id: 500,
        allowed_users: vec![1111],
        min_level: AdminLevel::Admin,
        expires_at: now + Duration::from_secs(60),
        base_html: "Confirm?".to_string(),
    });

    // 1. Unauthorized user tap MUST NOT consume the nonce!
    assert!(matches!(
        store.try_take(&data, -10012345, 500, 2222, AdminLevel::Admin, now),
        TakeOutcome::Unauthorized
    ));
    assert_eq!(store.len(), 1);

    // 2. Mismatched message_id MUST NOT consume the nonce!
    assert!(matches!(
        store.try_take(&data, -10012345, 501, 1111, AdminLevel::Admin, now),
        TakeOutcome::MessageMismatch
    ));
    assert_eq!(store.len(), 1);

    // 3. Valid tap consumes atomically; second tap gets AlreadyHandled.
    assert!(matches!(
        store.try_take(&data, -10012345, 500, 1111, AdminLevel::Admin, now),
        TakeOutcome::Taken {
            choice_index: 1,
            ..
        }
    ));
    assert_eq!(store.len(), 0);
    assert!(matches!(
        store.try_take(&data, -10012345, 500, 1111, AdminLevel::Admin, now),
        TakeOutcome::AlreadyHandled
    ));

    // 4. Expiry sweeper removes expired entries.
    let exp_nonce = InteractionStore::generate_nonce();
    store.insert(PendingInteraction {
        nonce: exp_nonce,
        kind: InteractionKind::Enrollment {
            worker_id: "w-exp".to_string(),
        },
        chat_id: 1111,
        message_id: 600,
        allowed_users: vec![1111],
        min_level: AdminLevel::Admin,
        expires_at: now + Duration::from_secs(5),
        base_html: "Enroll?".to_string(),
    });
    assert!(store.sweep_expired(now + Duration::from_secs(1)).is_empty());
    let swept = store.sweep_expired(now + Duration::from_secs(10));
    assert_eq!(swept.len(), 1);
    assert_eq!(swept[0].1, 600);
    assert!(store.is_empty());

    // 5. External resolution removal matches WorkerApproval / Enrollment / AgentApproval.
    let w_nonce = InteractionStore::generate_nonce();
    store.insert(PendingInteraction {
        nonce: w_nonce,
        kind: InteractionKind::WorkerApproval {
            approval_id: "ap-xyz".to_string(),
            worker_id: "w1".to_string(),
            title: "run".to_string(),
        },
        chat_id: 1111,
        message_id: 700,
        allowed_users: vec![1111],
        min_level: AdminLevel::Admin,
        expires_at: now + Duration::from_secs(60),
        base_html: "Approve?".to_string(),
    });
    let removed = store.remove_by_external(ExternalTarget::WorkerApproval("ap-xyz"));
    assert_eq!(removed.len(), 1);
    assert!(store.is_empty());
}

#[test]
fn render_escapes_html_respects_utf8_balances_pre_and_falls_back_to_document() {
    // 1. HTML escaping of untrusted characters.
    assert_eq!(
        escape_html("<script>a & b</script>"),
        "&lt;script&gt;a &amp; b&lt;/script&gt;"
    );

    // 2. Multi-byte UTF-8 / emoji stress test never panics and respects <= 3900 char limit.
    let emoji_block = "🚀🔥✅ worker <prod>&1 日本語テスト\n".repeat(400);
    match render_text(&emoji_block, None, true, "emoji.txt") {
        RenderedOutput::Chunks(chunks) => {
            assert!(!chunks.is_empty() && chunks.len() <= 5);
            for ch in &chunks {
                assert!(ch.chars().count() <= MAX_CHUNK_CHARS);
                assert!(ch.starts_with("<pre>") && ch.ends_with("</pre>"));
                assert!(!ch.contains("<prod>"));
            }
        }
        RenderedOutput::Document { .. } => panic!("should fit in <= 5 chunks"),
    }

    // 3. >5 chunks produces Document with sanitized filename.
    let huge = "line with <xml> & mh_secretkey1234567890\n".repeat(1200);
    match render_text(&huge, None, false, "../../evil name;rm.txt") {
        RenderedOutput::Document {
            caption,
            filename,
            bytes,
        } => {
            assert!(
                filename
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            );
            assert!(!filename.contains('/'));
            assert!(caption.contains(&filename));
            let text = std::str::from_utf8(&bytes).unwrap();
            assert!(!text.contains("mh_secretkey1234567890"));
        }
        RenderedOutput::Chunks(c) => panic!("expected Document, got {} chunks", c.len()),
    }

    // 4. split_html_preserving_pre closes and reopens <pre><code> cleanly.
    let html = format!("<pre><code>{}</code></pre>", "x&amp;y".repeat(300));
    let chunks = split_html_preserving_pre(&html, 120);
    assert!(chunks.len() > 2);
    for ch in &chunks {
        assert!(
            ch.chars().count() <= 120,
            "chunk too long: {}",
            ch.chars().count()
        );
        assert_eq!(ch.matches("<pre>").count(), ch.matches("</pre>").count());
        assert_eq!(ch.matches("<code>").count(), ch.matches("</code>").count());
        assert!(!ch.ends_with("&amp"));
    }

    // 5. Filename sanitizer.
    assert_eq!(sanitize_filename("../a b/c.log"), "_a_b_c.log");
    assert_eq!(sanitize_filename("..."), "output.txt");
}

#[test]
fn types_ignore_unknown_fields_and_handle_malformed_json() {
    let payload = json!({
        "update_id": 42,
        "brand_new_future_field": { "nested": [1, 2, 3] },
        "message": {
            "message_id": 7,
            "chat": { "id": 1111, "type": "private", "extra": true },
            "from": { "id": 1111, "is_bot": false, "first_name": "Efe", "is_premium": true },
            "text": "/status",
            "entities": [{ "type": "bot_command", "offset": 0, "length": 7 }]
        }
    });
    let upd: Update = serde_json::from_value(payload).unwrap();
    assert_eq!(upd.update_id, 42);
    assert_eq!(upd.message.unwrap().text.as_deref(), Some("/status"));

    for bad in ["", "{", "null", "[]", "{\"update_id\": \"not_an_int\"}"] {
        assert!(serde_json::from_str::<Update>(bad).is_err());
    }
}

#[test]
fn command_parser_handles_dm_and_group_privacy_rules() {
    let dm = make_message(1111, "private", Some(make_user(1111, false)), "hello agent");
    assert_eq!(
        parse_message_command(&dm, Some("mh_bot"), Some(999)),
        ParsedCommand::Ask {
            prompt: "hello agent".to_string()
        }
    );

    let grp_plain = make_message(-100, "supergroup", Some(make_user(1111, false)), "chatter");
    assert_eq!(
        parse_message_command(&grp_plain, Some("mh_bot"), Some(999)),
        ParsedCommand::Ignore
    );

    let grp_mention = make_message(
        -100,
        "supergroup",
        Some(make_user(1111, false)),
        "@mh_bot check disk",
    );
    assert_eq!(
        parse_message_command(&grp_mention, Some("mh_bot"), Some(999)),
        ParsedCommand::Ask {
            prompt: "check disk".to_string()
        }
    );

    let grp_cmd_other = make_message(
        -100,
        "supergroup",
        Some(make_user(1111, false)),
        "/status@other_bot",
    );
    assert_eq!(
        parse_message_command(&grp_cmd_other, Some("mh_bot"), Some(999)),
        ParsedCommand::Ignore
    );

    let grp_cmd_me = make_message(
        -100,
        "supergroup",
        Some(make_user(1111, false)),
        "/workers@mh_bot prod",
    );
    assert_eq!(
        parse_message_command(&grp_cmd_me, Some("mh_bot"), Some(999)),
        ParsedCommand::Workers {
            group: Some("prod".to_string())
        }
    );
}

#[test]
fn accounts_command_keeps_its_arguments_and_respects_bot_targeting() {
    let dm = make_message(
        1111,
        "private",
        Some(make_user(1111, false)),
        "/accounts add work claude alpha",
    );
    assert_eq!(
        parse_message_command(&dm, Some("mh_bot"), Some(999)),
        ParsedCommand::Accounts {
            args: "add work claude alpha".to_string()
        }
    );

    let grp = make_message(
        -100,
        "supergroup",
        Some(make_user(1111, false)),
        "/accounts@mh_bot check",
    );
    assert_eq!(
        parse_message_command(&grp, Some("mh_bot"), Some(999)),
        ParsedCommand::Accounts {
            args: "check".to_string()
        }
    );

    let other = make_message(
        -100,
        "supergroup",
        Some(make_user(1111, false)),
        "/accounts@other_bot list",
    );
    assert_eq!(
        parse_message_command(&other, Some("mh_bot"), Some(999)),
        ParsedCommand::Ignore
    );
}

#[test]
fn state_persists_offset_dedups_and_enforces_flock_singleton() {
    let dir = tempfile::tempdir().unwrap();
    let lock1 = PollerLock::acquire(dir.path()).unwrap();
    #[cfg(unix)]
    {
        // Second non-blocking lock acquisition must fail while first is held.
        assert!(PollerLock::acquire(dir.path()).is_err());
    }
    drop(lock1);
    let _lock2 = PollerLock::acquire(dir.path()).unwrap();

    let mut store = UpdateStateStore::open(Some(dir.path())).unwrap();
    assert_eq!(store.next_offset(), None);
    assert!(store.accept_update(10));
    assert!(!store.accept_update(10)); // in-memory dedup
    store.commit_update_id(10).unwrap();

    // Reload simulates process restart after crash: update_id <= 10 must be rejected.
    let mut reopened = UpdateStateStore::open(Some(dir.path())).unwrap();
    assert_eq!(reopened.next_offset(), Some(11));
    assert!(!reopened.accept_update(9));
    assert!(!reopened.accept_update(10));
    assert!(reopened.accept_update(11));
}

#[test]
fn ratelimiter_and_coalescer_enforce_windows() {
    let lim = OutboundRateLimiter::new();
    let t0 = Instant::now();
    // Private chat burst = 2, then must wait.
    assert!(lim.try_acquire_at(1111, t0).is_zero());
    assert!(lim.try_acquire_at(1111, t0).is_zero());
    assert!(!lim.try_acquire_at(1111, t0).is_zero());
    // Pausing chat blocks it for the pause duration.
    lim.pause_chat_at(2222, Duration::from_secs(5), t0);
    assert!(lim.try_acquire_at(2222, t0) >= Duration::from_secs(4));

    let coal = AlertCoalescer::new(Duration::from_secs(60));
    let k = CoalesceKey::EnrollmentPending {
        worker_id: "w-new".to_string(),
    };
    assert_eq!(coal.should_emit_at(k.clone(), t0), Some(0));
    assert_eq!(
        coal.should_emit_at(k.clone(), t0 + Duration::from_secs(10)),
        None
    );
    assert_eq!(
        coal.should_emit_at(k.clone(), t0 + Duration::from_secs(30)),
        None
    );
    assert_eq!(
        coal.should_emit_at(k, t0 + Duration::from_secs(61)),
        Some(2)
    );

    let html = format_fleet_event_html(
        &FleetEvent::RmmAlert {
            event: "worker.offline".to_string(),
            data: json!({ "worker": "<w1>" }),
            ts_ms: 1,
        },
        None,
        2,
    );
    assert!(html.contains("&lt;w1&gt;"));
    assert!(html.contains("+2 similar alerts"));
}

#[tokio::test]
async fn telegram_never_subscribes_to_admin_events_tx_and_blocks_token_create() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let agent_cfg = AdminAgentConfig {
        default_backend: BackendPreset::Custom,
        custom_cmd: Some("cat".to_string()),
        fleet_addr: "127.0.0.1:1".to_string(),
        fleet_tls: None,
        autoapprove: false,
        ..AdminAgentConfig::default()
    };
    let web_agent = AdminAgent::new(core.clone(), agent_cfg.clone());
    assert_eq!(web_agent.admin_events_receiver_count(), 0);

    let mut cfg = sample_config();
    cfg.enabled = false; // don't dial api.telegram.org in unit test
    let hub = TelegramHub::spawn(
        cfg,
        core.clone(),
        agent_cfg.clone(),
        Some(Arc::clone(&web_agent)),
    )
    .unwrap();

    // Critical security invariant D4: TelegramHub NEVER subscribes to admin_events_tx!
    assert_eq!(web_agent.admin_events_receiver_count(), 0);

    // Acquiring a Telegram session also NEVER subscribes to admin_events_tx, and never mutates settings.
    let tg_agent = hub.sessions.acquire_for_turn((1111, None)).await.unwrap();
    assert_eq!(tg_agent.admin_events_receiver_count(), 0);
    assert_eq!(web_agent.admin_events_receiver_count(), 0);
    assert!(!state.settings.get().admin_agent_autoapprove);

    // Verify telegram-safe MCP schemas omit create/rotate and include ask_human.
    let schemas = admin_tool_schemas_with_opts(AdminMcpOptions {
        telegram_safe: true,
        with_ask_human: true,
    });
    let names: Vec<&str> = schemas
        .iter()
        .filter_map(|s| s.get("name").and_then(|v| v.as_str()))
        .collect();
    assert!(names.contains(&"ask_human"));
    let actions = schemas[0]["inputSchema"]["properties"]["action"]["enum"]
        .as_array()
        .unwrap();
    assert!(!actions.iter().any(|a| a == "create" || a == "rotate"));

    hub.shutdown().await;
}

#[test]
fn force_sync_commands_needs_approval_and_is_not_a_read_action() {
    assert!(!is_telegram_read_action(
        &json!({"action": "force_sync_commands"})
    ));
    assert!(is_telegram_read_action(&json!({"action": "status"})));
}

type RecordedCalls = Arc<Mutex<Vec<(String, Value)>>>;

/// Reads one HTTP request and returns `(Bot API method, JSON body)`.
async fn read_bot_request(stream: &mut TcpStream) -> Option<(String, Value)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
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
        let target = head.split_whitespace().nth(1)?;
        let method = target.split('?').next()?.rsplit('/').next()?.to_string();
        let body = serde_json::from_slice(&buf[end + 4..end + 4 + length]).unwrap_or(Value::Null);
        return Some((method, body));
    }
}

/// Localhost Bot API stand-in: records every `(method, body)` and answers `{"ok":true,"result":true}`.
async fn start_recording_mock() -> (String, RecordedCalls) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let calls: RecordedCalls = Arc::default();
    let recorded = Arc::clone(&calls);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let Some((method, body)) = read_bot_request(&mut stream).await else {
                continue;
            };
            recorded.lock().unwrap().push((method, body));
            let payload = json!({ "ok": true, "result": true }).to_string();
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

#[tokio::test]
async fn scoped_command_and_menu_button_bodies_omit_unset_fields() {
    let (base, calls) = start_recording_mock().await;
    let token = BotToken::new("123456789:AAMockScopedCommandsToken0123").unwrap();
    let client = TelegramClient::new(token, Some(base)).unwrap();
    let commands = vec![BotCommand::new("status", "Fleet status")];
    let group_scope = json!({ "type": "all_group_chats" });
    let chat_scope = json!({ "type": "chat", "chat_id": -100 });

    client
        .delete_my_commands_in_scope(None, None)
        .await
        .unwrap();
    client
        .delete_my_commands_in_scope(Some(group_scope.clone()), Some("tr"))
        .await
        .unwrap();
    client
        .set_my_commands_in_scope(&commands, None)
        .await
        .unwrap();
    client
        .set_my_commands_in_scope(&commands, Some(chat_scope.clone()))
        .await
        .unwrap();
    client.set_chat_menu_button(None, "commands").await.unwrap();
    client
        .set_chat_menu_button(Some(-100), "commands")
        .await
        .unwrap();

    let menu = json!({ "type": "commands" });
    let expected_commands = json!([{ "command": "status", "description": "Fleet status" }]);
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            ("deleteMyCommands".to_string(), json!({})),
            (
                "deleteMyCommands".to_string(),
                json!({ "scope": group_scope, "language_code": "tr" }),
            ),
            (
                "setMyCommands".to_string(),
                json!({ "commands": expected_commands.clone() }),
            ),
            (
                "setMyCommands".to_string(),
                json!({ "commands": expected_commands, "scope": chat_scope }),
            ),
            (
                "setChatMenuButton".to_string(),
                json!({ "menu_button": menu.clone() }),
            ),
            (
                "setChatMenuButton".to_string(),
                json!({ "menu_button": menu, "chat_id": -100 }),
            ),
        ]
    );
}

#[tokio::test]
async fn force_sync_commands_clears_then_sets_every_scope_and_menu_button() {
    let (base, calls) = start_recording_mock().await;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let mut cfg = sample_config();
    cfg.enabled = false; // no background getMe/poller traffic
    cfg.api_base = base;
    let hub = TelegramHub::spawn(cfg, core, AdminAgentConfig::default(), None).unwrap();

    let result = hub.force_sync_commands(None).await.unwrap();
    assert_eq!(result["ok"], json!(true), "{result}");
    assert!(result.get("errors").is_none(), "{result}");
    assert_eq!(result["menu_button"], json!("commands"));
    // sample_config has 3 chat rules with 3 distinct chat ids.
    assert_eq!(result["scopes_cleared"], json!((4 + 3) * 3));
    assert_eq!(result["scopes_set"], json!(2 + 3));

    let recorded = calls.lock().unwrap().clone();
    let count = |method: &str| recorded.iter().filter(|(m, _)| m == method).count();
    assert_eq!(count("deleteMyCommands"), (4 + 3) * 3);
    assert_eq!(count("setMyCommands"), 2 + 3);
    assert_eq!(count("setChatMenuButton"), 1 + 3);

    hub.shutdown().await;
}
