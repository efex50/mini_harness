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
    TakeOutcome, TakeTextOutcome,
};
use crate::telegram::notify::{
    AlertCoalescer, CoalesceKey, chat_allows_approval_buttons, format_fleet_event_html,
};
use crate::telegram::ratelimit::OutboundRateLimiter;
use crate::telegram::relay::format_relay_html;
use crate::telegram::render::{
    MAX_CHUNK_CHARS, RenderedOutput, escape_html, markdown_to_telegram_html, render_progress_html,
    render_text, split_html_preserving_pre,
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
        last_name: None,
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
        media_group_id: None,
        entities: Vec::new(),
        caption_entities: Vec::new(),
        forum_topic_created: None,
        is_topic_message: None,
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

fn mock_file_content(file_id: &str) -> String {
    if file_id.starts_with("dl-pdf") {
        format!("%PDF-1.4 {file_id}")
    } else if file_id.starts_with("dl-big") {
        format!("{file_id} {}", "x".repeat(20_000))
    } else {
        format!("content of {file_id}")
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
            let reply_result = if method == "sendMessage" {
                let chat_id = body.get("chat_id").and_then(Value::as_i64).unwrap_or(1);
                json!({
                    "message_id": 1,
                    "chat": { "id": chat_id, "type": if chat_id > 0 { "private" } else { "supergroup" } }
                })
            } else if method == "getFile" {
                let id = body.get("file_id").and_then(Value::as_str).unwrap_or("");
                json!({ "file_id": id, "file_unique_id": id, "file_path": format!("files/{id}") })
            } else {
                json!(true)
            };
            // File downloads: test file ids start with `dl-`; `dl-fail` ones are missing.
            if method.starts_with("dl-") {
                let (status, content) = if method.starts_with("dl-fail") {
                    ("404 Not Found", String::new())
                } else {
                    ("200 OK", mock_file_content(&method))
                };
                recorded.lock().unwrap().push((method, body));
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{content}",
                    content.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
                continue;
            }
            recorded.lock().unwrap().push((method, body));
            let payload = json!({ "ok": true, "result": reply_result }).to_string();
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

#[tokio::test]
async fn sync_commands_menu_publishes_menu_and_clears_per_chat_overrides() {
    let (base, calls) = start_recording_mock().await;
    let token = BotToken::new("123456789:AAMockStartupSyncToken012345").unwrap();
    let client = TelegramClient::new(token, Some(base)).unwrap();
    let mut cfg = sample_config();
    // Duplicate a chat_id to ensure distinct_chat_ids deduplicates scopes.
    let dup = cfg.chats[0].clone();
    cfg.chats.push(dup);

    super::sync_commands_menu(&client, &cfg).await;

    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1 + 3);
    assert_eq!(recorded[0].0, "setMyCommands");
    assert_eq!(
        recorded[0].1,
        json!({ "commands": super::commands::menu_commands() })
    );
    for (idx, call) in recorded[1..].iter().enumerate() {
        assert_eq!(call.0, "deleteMyCommands", "entry {idx}");
        assert_eq!(
            call.1["scope"]["type"],
            json!("chat"),
            "entry {idx}: {}",
            call.1
        );
        assert!(call.1.get("language_code").is_none());
    }
}

#[tokio::test]
async fn wave3_relay_redacts_escapes_no_markup_and_rejects_forged_or_wrong_worker_refs() {
    use harness_core::fleet::proto::{
        OriginRef, TG_SEND, TgSendError, TgSendOutcome, TgSendParams, TgSendResult, WorkerCaps,
        WorkerHello,
    };

    let (base, calls) = start_recording_mock().await;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let mut cfg = sample_config();
    cfg.enabled = false;
    cfg.api_base = base;
    let web_agent = AdminAgent::new(core.clone(), AdminAgentConfig::default());
    let hub = TelegramHub::spawn(
        cfg,
        core.clone(),
        AdminAgentConfig::default(),
        Some(Arc::clone(&web_agent)),
    )
    .unwrap();
    // D4 invariant still holds with relay consumer running.
    assert_eq!(web_agent.admin_events_receiver_count(), 0);

    // Connect two in-memory workers (`w-1` and `w-2`) over duplex streams.
    let spawn_worker = |id: &str| {
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (sr, sw) = tokio::io::split(server_io);
        let (cr, cw) = tokio::io::split(client_io);
        let st = Arc::clone(&state);
        let hello = WorkerHello {
            msg_type: "worker_hello".into(),
            proto: harness_core::fleet::proto::FLEET_PROTO_VERSION,
            token: None,
            id: id.into(),
            nonce: format!("nonce-{id}"),
            version: "0.1.0".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            hostname: "host".into(),
            cwd: "/srv/work".into(),
            tags: vec![],
            permission: "ask".into(),
            allow_outside_workspace: false,
            caps: WorkerCaps {
                prompt: true,
                subdir: true,
                tg_relay: true,
                probe_subdir: true,
                ..WorkerCaps::default()
            },
            auth_mode: None,
            pubkey: None,
            new_pubkey: None,
            worker_name: None,
        };
        let srv_task = tokio::spawn(async move {
            let _ = crate::fleet::server::handle_worker(
                sr,
                sw,
                "127.0.0.1:40000".parse().unwrap(),
                st,
                hello,
            )
            .await;
        });
        (cr, cw, srv_task)
    };

    let (cr1, cw1, srv1) = spawn_worker("w-1");
    let (cr2, cw2, srv2) = spawn_worker("w-2");

    // Read Welcome line on both workers before creating RpcClient.
    let mut br1 = tokio::io::BufReader::new(cr1);
    let mut br2 = tokio::io::BufReader::new(cr2);
    let mut line = String::new();
    tokio::io::AsyncBufReadExt::read_line(&mut br1, &mut line)
        .await
        .unwrap();
    line.clear();
    tokio::io::AsyncBufReadExt::read_line(&mut br2, &mut line)
        .await
        .unwrap();

    let (rpc1, _req1, _n1) = crate::rpc::RpcClient::spawn(br1, cw1);
    let (rpc2, _req2, _n2) = crate::rpc::RpcClient::spawn(br2, cw2);

    // Mint an OriginRef bound to w-1 / proj-a / chat 1111.
    let origin = state
        .origins
        .mint(1111, None, "proj-a".into(), "w-1".into(), "turn-1".into())
        .unwrap();

    // 1. Forged ref -> Forbidden.
    let forged = OriginRef::generate().unwrap();
    let res: TgSendResult = serde_json::from_value(
        rpc1.request(
            TG_SEND,
            serde_json::to_value(TgSendParams {
                req_id: 1,
                origin: forged,
                text: "forged".into(),
            })
            .unwrap(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        res.outcome,
        TgSendOutcome::Denied {
            reason: TgSendError::Forbidden
        }
    );

    // 2. Valid ref sent from wrong worker (w-2) -> Forbidden.
    let res: TgSendResult = serde_json::from_value(
        rpc2.request(
            TG_SEND,
            serde_json::to_value(TgSendParams {
                req_id: 2,
                origin: origin.clone(),
                text: "stolen".into(),
            })
            .unwrap(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        res.outcome,
        TgSendOutcome::Denied {
            reason: TgSendError::Forbidden
        }
    );

    // 3. Valid ref sent from w-1 with secret + HTML tags -> Sent, redacted, escaped, no reply_markup, preview off.
    let secret = format!("mht_{}", "ab".repeat(32));
    let res: TgSendResult = serde_json::from_value(
        rpc1.request(
            TG_SEND,
            serde_json::to_value(TgSendParams {
                req_id: 3,
                origin: origin.clone(),
                text: format!("<b>hello</b> {secret}"),
            })
            .unwrap(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res.outcome, TgSendOutcome::Sent);

    let sent = calls.lock().unwrap().clone();
    let msg_call = sent
        .iter()
        .find(|(m, _)| m == "sendMessage")
        .expect("sendMessage recorded");
    let body = &msg_call.1;
    assert_eq!(body["chat_id"], json!(1111));
    assert_eq!(body["link_preview_options"], json!({ "is_disabled": true }));
    assert!(body.get("disable_web_page_preview").is_none());
    assert!(body.get("reply_markup").is_none());
    let text = body["text"].as_str().unwrap();
    assert!(text.starts_with("📁 <b>proj-a</b>\n"));
    assert!(text.contains("&lt;b&gt;hello&lt;/b&gt;"));
    assert!(!text.contains(&secret));

    // Audit record must exist and never contain raw text or the OriginRef.
    let audits = state.audit.recent(&AuditQuery {
        action_prefix: Some("tg.mm_send".into()),
        limit: 10,
        ..Default::default()
    });
    assert_eq!(audits.len(), 1);
    let audit_str = serde_json::to_string(&audits[0]).unwrap();
    assert!(!audit_str.contains("hello"));
    assert!(!audit_str.contains(origin.as_str()));

    srv1.abort();
    srv2.abort();
    hub.shutdown().await;
}

#[tokio::test]
async fn wave3_projects_use_isolation_thread_override_and_group_operator_denied() {
    use crate::projects::ProjectSpec;
    use crate::telegram::auth::TgPrincipal;
    use crate::telegram::targets::ChatTarget;

    let (base, _calls) = start_recording_mock().await;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    state
        .projects
        .create(
            ProjectSpec {
                id: "mini_harness".into(),
                name: "mini_harness".into(),
                worker_id: "w-1".into(),
                subdir: "mini_harness".into(),
                ..ProjectSpec::default()
            },
            "test",
        )
        .unwrap();
    let core = state.admin_core();
    let mut cfg = sample_config();
    cfg.enabled = false;
    cfg.api_base = base;
    let hub = TelegramHub::spawn(cfg, core, AdminAgentConfig::default(), None).unwrap();

    let dm_op = TgPrincipal {
        user_id: 1111,
        user_name: "alice".into(),
        chat_id: 1111,
        thread_id: None,
        level: AdminLevel::Operator,
        toolset: harness_core::tools::Toolset::All,
        static_admin: false,
    };
    let group_op = TgPrincipal {
        user_id: 2222,
        user_name: "bob".into(),
        chat_id: -10012345,
        thread_id: None,
        level: AdminLevel::Operator,
        toolset: harness_core::tools::Toolset::All,
        static_admin: false,
    };
    let group_admin = TgPrincipal {
        user_id: 1111,
        user_name: "alice".into(),
        chat_id: -10012345,
        thread_id: None,
        level: AdminLevel::Admin,
        toolset: harness_core::tools::Toolset::All,
        static_admin: true,
    };
    let group_thread_admin = TgPrincipal {
        thread_id: Some(42),
        ..group_admin.clone()
    };

    // DM Operator switches DM target -> group remains on Main.
    super::projects_cmd::handle_projects(&hub, &dm_op, 1, "use mini_harness").await;
    assert_eq!(
        hub.targets.resolve(1111, None),
        ChatTarget::Project {
            project_id: "mini_harness".into()
        }
    );
    assert_eq!(hub.targets.resolve(-10012345, None), ChatTarget::Main);

    // Group Operator is denied `/projects use`.
    super::projects_cmd::handle_projects(&hub, &group_op, 2, "use mini_harness").await;
    assert_eq!(hub.targets.resolve(-10012345, None), ChatTarget::Main);
    let denied = state.audit.recent(&AuditQuery {
        action_prefix: Some("tg.denied".into()),
        limit: 10,
        ..Default::default()
    });
    assert!(!denied.is_empty());

    // Group Admin binds chat-wide target, then overrides thread 42 back to Main.
    super::projects_cmd::handle_projects(&hub, &group_admin, 3, "use mini_harness").await;
    assert_eq!(
        hub.targets.resolve(-10012345, None),
        ChatTarget::Project {
            project_id: "mini_harness".into()
        }
    );
    assert_eq!(
        hub.targets.resolve(-10012345, Some(42)),
        ChatTarget::Project {
            project_id: "mini_harness".into()
        }
    );
    super::projects_cmd::handle_projects(&hub, &group_thread_admin, 4, "main").await;
    assert_eq!(hub.targets.resolve(-10012345, Some(42)), ChatTarget::Main);
    assert_eq!(
        hub.targets.resolve(-10012345, Some(99)),
        ChatTarget::Project {
            project_id: "mini_harness".into()
        }
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn wave3_projects_add_collision_and_remove_purges_targets_and_origins() {
    use crate::projects::ProjectStatus;
    use crate::telegram::auth::TgPrincipal;
    use crate::telegram::targets::ChatTarget;

    let (base, calls) = start_recording_mock().await;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let mut cfg = sample_config();
    cfg.enabled = false;
    cfg.api_base = base;
    let hub = TelegramHub::spawn(cfg, core, AdminAgentConfig::default(), None).unwrap();

    let admin_dm = TgPrincipal {
        user_id: 1111,
        user_name: "alice".into(),
        chat_id: 1111,
        thread_id: None,
        level: AdminLevel::Admin,
        toolset: harness_core::tools::Toolset::All,
        static_admin: true,
    };

    // Confirm first add succeeds.
    let ok = super::projects_cmd::execute_project_add(
        &hub,
        &admin_dm,
        "mini_harness".into(),
        "mini_harness".into(),
        "w-1".into(),
        "projeler/mini_harness".into(),
    )
    .unwrap();
    assert!(ok.contains("✅"), "{ok}");

    // Second add with same id (TOCTOU collision) is rejected with suggestion.
    let dup = super::projects_cmd::execute_project_add(
        &hub,
        &admin_dm,
        "mini_harness".into(),
        "mini_harness".into(),
        "w-1".into(),
        "projeler/mini_harness".into(),
    )
    .unwrap();
    assert!(dup.contains("mini_harness-w-1"), "{dup}");

    // Bind DM to project and mint an OriginRef.
    hub.targets
        .set(
            1111,
            None,
            ChatTarget::Project {
                project_id: "mini_harness".into(),
            },
            1111,
        )
        .unwrap();
    let origin = state
        .origins
        .mint(
            1111,
            None,
            "mini_harness".into(),
            "w-1".into(),
            "t-1".into(),
        )
        .unwrap();

    // Remove (archive) purges targets, notifies bound chat, and revokes origin.
    let res = super::projects_cmd::execute_project_remove(&hub, &admin_dm, "mini_harness")
        .await
        .unwrap();
    assert!(res.contains("✅"), "{res}");
    assert_eq!(
        state.projects.get("mini_harness").unwrap().status,
        ProjectStatus::Archived
    );
    assert_eq!(hub.targets.resolve(1111, None), ChatTarget::Main);
    assert_eq!(
        state.origins.authorize(&origin, "w-1", Instant::now()),
        Err(harness_core::fleet::proto::TgSendError::Forbidden)
    );
    assert!(calls.lock().unwrap().iter().any(|(m, v)| {
        m == "sendMessage"
            && v["chat_id"] == json!(1111)
            && v["text"].as_str().is_some_and(|t| t.contains("MainAgent"))
    }));

    hub.shutdown().await;
}

#[tokio::test]
async fn direct_admin_dm_projects_add_remove_and_project_policy_skip_step_up() {
    use harness_core::fleet::proto::{
        PROBE_SUBDIR, ProbeOutcome, ProbeSubdirParams, ProbeSubdirResult, WorkerCaps, WorkerHello,
    };
    use harness_core::net_policy::{GitPolicy, NetPolicy, PodmanPolicy};

    use crate::projects::ProjectStatus;
    use crate::telegram::auth::TgPrincipal;
    use crate::telegram::targets::ChatTarget;

    let (base, calls) = start_recording_mock().await;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let mut cfg = sample_config();
    cfg.enabled = false;
    cfg.api_base = base;
    let hub = TelegramHub::spawn(cfg, core, AdminAgentConfig::default(), None).unwrap();

    // Connect an in-memory worker (`w-1`) with `probe_subdir: true` and capture ProbeSubdirParams.
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server_io);
    let (cr, cw) = tokio::io::split(client_io);
    let st = Arc::clone(&state);
    let hello = WorkerHello {
        msg_type: "worker_hello".into(),
        proto: harness_core::fleet::proto::FLEET_PROTO_VERSION,
        token: None,
        id: "w-1".into(),
        nonce: "nonce-w-1".into(),
        version: "0.1.0".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        hostname: "host".into(),
        cwd: "/srv/work".into(),
        tags: vec![],
        permission: "ask".into(),
        allow_outside_workspace: false,
        caps: WorkerCaps {
            prompt: true,
            subdir: true,
            probe_subdir: true,
            ..WorkerCaps::default()
        },
        auth_mode: None,
        pubkey: None,
        new_pubkey: None,
        worker_name: None,
    };
    let srv_task = tokio::spawn(async move {
        let _ = crate::fleet::server::handle_worker(
            sr,
            sw,
            "127.0.0.1:40001".parse().unwrap(),
            st,
            hello,
        )
        .await;
    });

    let mut br = tokio::io::BufReader::new(cr);
    let mut line = String::new();
    tokio::io::AsyncBufReadExt::read_line(&mut br, &mut line)
        .await
        .unwrap();
    let (_rpc, mut req_rx, _notif_rx) = crate::rpc::RpcClient::spawn(br, cw);

    let probed_params: Arc<Mutex<Vec<ProbeSubdirParams>>> = Arc::new(Mutex::new(Vec::new()));
    let probed_params_bg = Arc::clone(&probed_params);
    let worker_task = tokio::spawn(async move {
        while let Some(req) = req_rx.recv().await {
            if req.method == PROBE_SUBDIR {
                let p: ProbeSubdirParams = serde_json::from_value(req.params).unwrap();
                let outcome = match p.subdir.as_str() {
                    "projeler/new_app" => ProbeOutcome::Ok { is_dir: true },
                    "existing_file" => ProbeOutcome::Ok { is_dir: false },
                    _ => ProbeOutcome::OutsideRoot,
                };
                let req_id = p.req_id;
                probed_params_bg.lock().unwrap().push(p);
                let _ = req
                    .responder
                    .ok(serde_json::to_value(ProbeSubdirResult { req_id, outcome }).unwrap())
                    .await;
            }
        }
    });

    let admin_dm = TgPrincipal {
        user_id: 1111,
        user_name: "alice".into(),
        chat_id: 1111,
        thread_id: None,
        level: AdminLevel::Admin,
        toolset: harness_core::tools::Toolset::All,
        static_admin: true,
    };
    let group_admin = TgPrincipal {
        chat_id: -10012345,
        ..admin_dm.clone()
    };
    let dm_operator = TgPrincipal {
        user_id: 2222,
        user_name: "bob".into(),
        chat_id: 2222,
        thread_id: None,
        level: AdminLevel::Operator,
        toolset: harness_core::tools::Toolset::All,
        static_admin: false,
    };

    // Group Admin & DM Operator are silently denied for add/policy/remove (audit recorded).
    super::projects_cmd::handle_projects(&hub, &group_admin, 1, "add w-1 projeler/new_app").await;
    super::projects_cmd::handle_projects(&hub, &dm_operator, 2, "add w-1 projeler/new_app").await;
    assert!(state.projects.get("new_app").is_none());
    assert!(probed_params.lock().unwrap().is_empty());

    // Admin DM `/projects add` sends ProbeSubdirParams { create: true } and creates immediately.
    super::projects_cmd::handle_projects(&hub, &admin_dm, 3, "add w-1 projeler/new_app").await;
    assert!(
        hub.interactions.is_empty(),
        "step-up confirmation must not be queued"
    );
    let p = state.projects.get("new_app").expect("project created");
    assert_eq!(p.worker_id, "w-1");
    assert_eq!(p.subdir, "projeler/new_app");
    {
        let recorded = probed_params.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].subdir, "projeler/new_app");
        assert!(recorded[0].create, "ensure_subdir must set create = true");
    }
    assert!(calls.lock().unwrap().iter().any(|(m, v)| {
        m == "sendMessage"
            && v["chat_id"] == json!(1111)
            && v["text"]
                .as_str()
                .is_some_and(|t| t.contains("✅ Proje oluşturuldu: <code>new_app</code>"))
    }));

    // Existing non-dir path fails cleanly without creating a project.
    super::projects_cmd::handle_projects(&hub, &admin_dm, 4, "add w-1 existing_file").await;
    assert!(state.projects.get("existing_file").is_none());
    assert!(calls.lock().unwrap().iter().any(|(m, v)| {
        m == "sendMessage"
            && v["chat_id"] == json!(1111)
            && v["text"]
                .as_str()
                .is_some_and(|t| t.contains("dizin değil"))
    }));

    // Group Admin & DM Operator cannot change `/project net|podman|git`.
    super::project_cmd::handle_project(&hub, &group_admin, 5, "net new_app on").await;
    super::project_cmd::handle_project(&hub, &dm_operator, 6, "podman new_app on").await;
    super::project_cmd::handle_project(&hub, &dm_operator, 6, "git new_app on").await;
    assert_eq!(
        state.projects.get("new_app").unwrap().escape.net_policy,
        NetPolicy::Off
    );
    assert_eq!(
        state.projects.get("new_app").unwrap().escape.podman_policy,
        PodmanPolicy::Off
    );
    assert_eq!(
        state.projects.get("new_app").unwrap().escape.git_policy,
        GitPolicy::Off
    );

    // Admin DM `/project net|git` and `/projects podman|git` apply directly without step-up.
    super::project_cmd::handle_project(&hub, &admin_dm, 7, "net new_app on").await;
    super::projects_cmd::handle_projects(&hub, &admin_dm, 8, "podman new_app ask").await;
    super::projects_cmd::handle_projects(&hub, &admin_dm, 8, "git new_app on").await;
    assert!(hub.interactions.is_empty());
    let updated = state.projects.get("new_app").unwrap();
    assert_eq!(updated.escape.net_policy, NetPolicy::On);
    assert_eq!(updated.escape.podman_policy, PodmanPolicy::Ask);
    assert_eq!(updated.escape.git_policy, GitPolicy::On);
    assert!(calls.lock().unwrap().iter().any(|(m, v)| {
        m == "sendMessage"
            && v["chat_id"] == json!(1111)
            && v["text"].as_str().is_some_and(|t| {
                t.contains("✅ <code>new_app</code> net politikası: <code>on</code>")
            })
    }));
    assert!(calls.lock().unwrap().iter().any(|(m, v)| {
        m == "sendMessage"
            && v["chat_id"] == json!(1111)
            && v["text"].as_str().is_some_and(|t| {
                t.contains("✅ <code>new_app</code> podman politikası: <code>ask</code>")
            })
    }));
    assert!(calls.lock().unwrap().iter().any(|(m, v)| {
        m == "sendMessage"
            && v["chat_id"] == json!(1111)
            && v["text"].as_str().is_some_and(|t| {
                t.contains("✅ <code>new_app</code> git politikası: <code>on</code>")
            })
    }));

    // Admin DM `/projects info <id>` displays net, podman, and git policies.
    super::projects_cmd::handle_projects(&hub, &admin_dm, 8, "info new_app").await;
    assert!(calls.lock().unwrap().iter().any(|(m, v)| {
        m == "sendMessage"
            && v["chat_id"] == json!(1111)
            && v["text"].as_str().is_some_and(|t| {
                t.contains("net=<code>on</code>")
                    && t.contains("podman=<code>ask</code>")
                    && t.contains("git=<code>on</code>")
            })
    }));

    // Bind chat target + origin, then test direct `/projects remove`.
    hub.targets
        .set(
            1111,
            None,
            ChatTarget::Project {
                project_id: "new_app".into(),
            },
            1111,
        )
        .unwrap();
    let origin = state
        .origins
        .mint(1111, None, "new_app".into(), "w-1".into(), "t-9".into())
        .unwrap();

    // Non-DM / non-admin cannot remove.
    super::projects_cmd::handle_projects(&hub, &group_admin, 9, "remove new_app").await;
    assert_eq!(
        state.projects.get("new_app").unwrap().status,
        ProjectStatus::Active
    );

    // Admin DM `/projects remove` executes directly without step-up.
    super::projects_cmd::handle_projects(&hub, &admin_dm, 10, "remove new_app").await;
    assert!(hub.interactions.is_empty());
    assert_eq!(
        state.projects.get("new_app").unwrap().status,
        ProjectStatus::Archived
    );
    assert_eq!(hub.targets.resolve(1111, None), ChatTarget::Main);
    assert_eq!(
        state.origins.authorize(&origin, "w-1", Instant::now()),
        Err(harness_core::fleet::proto::TgSendError::Forbidden)
    );

    // Audit trail contains add, policy, remove, and denied records.
    for action in [
        "tg.project.add",
        "tg.project.policy",
        "tg.project.remove",
        "tg.denied",
    ] {
        let recs = state.audit.recent(&AuditQuery {
            action_prefix: Some(action.into()),
            limit: 10,
            ..Default::default()
        });
        assert!(!recs.is_empty(), "expected audit action `{action}`");
    }

    worker_task.abort();
    srv_task.abort();
    hub.shutdown().await;
}

#[test]
fn static_admin_flag_follows_static_user_and_non_notify_cap() {
    use crate::fleet::store_util::now_unix;
    use crate::telegram::acl::{ChatCap, TelegramAcl, UserRole, UserTarget};
    use crate::telegram::auth::resolve_principal_with_acl;

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = sample_config();
    cfg.validate_and_normalize().unwrap();
    let acl = TelegramAcl::load(Some(dir.path()));
    let audit = AuditLog::memory();
    let limiter = InboundRateLimiter::new(50, Duration::from_secs(60));
    let bot_id = Some(999_999);

    // Register dynamic Operator group (-100500), Notify group (-100501), and Admin group (-100502).
    acl.register_chat(&cfg, -100500, "ops", ChatCap::Operator, 1111, now_unix())
        .unwrap();
    acl.register_chat(&cfg, -100501, "alerts", ChatCap::Notify, 1111, now_unix())
        .unwrap();
    acl.register_chat(&cfg, -100502, "root", ChatCap::Admin, 1111, now_unix())
        .unwrap();

    // Add dynamic Admin (id=5001) and dynamic Operator (id=5002).
    acl.allow_user(
        &cfg,
        &UserTarget::Id(5001),
        UserRole::Admin,
        1111,
        now_unix(),
    )
    .unwrap();
    acl.allow_user(
        &cfg,
        &UserTarget::Id(5002),
        UserRole::Operator,
        1111,
        now_unix(),
    )
    .unwrap();

    let upd = |chat_id: i64, user_id: i64| Update {
        update_id: 1,
        message: Some(make_message(
            chat_id,
            if chat_id > 0 { "private" } else { "supergroup" },
            Some(make_user(user_id, false)),
            "/status",
        )),
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: None,
    };

    // Static admin in Operator group: level = Operator, static_admin = true.
    let p_static_op = resolve_principal_with_acl(
        &upd(-100500, 1111),
        bot_id,
        &cfg,
        Some(&acl),
        &audit,
        &limiter,
    )
    .expect("static admin in operator group");
    assert_eq!(p_static_op.level, AdminLevel::Operator);
    assert!(p_static_op.static_admin);

    // Static admin in Admin group and DM: level = Admin, static_admin = true.
    let p_static_dm =
        resolve_principal_with_acl(&upd(1111, 1111), bot_id, &cfg, Some(&acl), &audit, &limiter)
            .expect("static admin in DM");
    assert_eq!(p_static_dm.level, AdminLevel::Admin);
    assert!(p_static_dm.static_admin);

    // Static admin in Notify group: rejected (None).
    assert!(
        resolve_principal_with_acl(
            &upd(-100501, 1111),
            bot_id,
            &cfg,
            Some(&acl),
            &audit,
            &limiter
        )
        .is_none()
    );

    // Dynamic Admin (even in Admin group or DM!) ALWAYS gets static_admin = false.
    let p_dyn_admin_grp = resolve_principal_with_acl(
        &upd(-100502, 5001),
        bot_id,
        &cfg,
        Some(&acl),
        &audit,
        &limiter,
    )
    .expect("dynamic admin in admin group");
    assert_eq!(p_dyn_admin_grp.level, AdminLevel::Admin);
    assert!(!p_dyn_admin_grp.static_admin);

    let p_dyn_admin_dm =
        resolve_principal_with_acl(&upd(5001, 5001), bot_id, &cfg, Some(&acl), &audit, &limiter)
            .expect("dynamic admin in DM");
    assert_eq!(p_dyn_admin_dm.level, AdminLevel::Admin);
    assert!(!p_dyn_admin_dm.static_admin);

    // Dynamic Operator in Operator group gets level = Operator, static_admin = false.
    let p_dyn_op = resolve_principal_with_acl(
        &upd(-100500, 5002),
        bot_id,
        &cfg,
        Some(&acl),
        &audit,
        &limiter,
    )
    .expect("dynamic operator in operator group");
    assert_eq!(p_dyn_op.level, AdminLevel::Operator);
    assert!(!p_dyn_op.static_admin);
}

#[test]
fn group_admin_commands_allow_reply_mention_users_accounts_usage_and_keep_dm_only_denied() {
    // Debug-build dispatch futures are large (`handle_message` alone is ~870 KiB of stack);
    // run on an 8 MiB thread like `bugs_command_acl_dispatch_and_autofix_handoff`.
    std::thread::Builder::new()
        .name("group-admin-cmd-test".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(group_admin_commands_allow_reply_mention_users_accounts_usage_and_keep_dm_only_denied_impl());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn group_admin_commands_allow_reply_mention_users_accounts_usage_and_keep_dm_only_denied_impl()
 {
    use crate::fleet::store_util::now_unix;
    use crate::projects::ProjectSpec;
    use crate::telegram::acl::{ChatCap, UserRole};
    use crate::telegram::targets::ChatTarget;

    let (base, calls) = start_recording_mock().await;
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    state
        .projects
        .create(
            ProjectSpec {
                id: "proj-g".into(),
                name: "proj-g".into(),
                worker_id: "w-1".into(),
                subdir: "proj-g".into(),
                ..ProjectSpec::default()
            },
            "test",
        )
        .unwrap();
    let core = state.admin_core();
    let mut cfg = sample_config();
    cfg.enabled = true;
    cfg.mode = TelegramMode::Webhook;
    cfg.webhook_secret = Some("test-webhook-secret-0123456789".to_string());
    cfg.webhook_path_id = Some("test-webhook-path-0123456789".to_string());
    cfg.api_base = base;
    cfg.data_dir = Some(dir.path().to_path_buf());
    let hub = TelegramHub::spawn(cfg, core, AdminAgentConfig::default(), None).unwrap();
    hub.set_bot_identity(999_999, Some("mh_bot".to_string()));

    let group_id = -100_888;
    hub.acl
        .register_chat(
            &hub.config(),
            group_id,
            "ops",
            ChatCap::Operator,
            1111,
            now_unix(),
        )
        .unwrap();

    // 1. Static Admin runs /allow_user via reply in an Operator group.
    let reply_allow: Update = serde_json::from_value(json!({
        "update_id": 100,
        "message": {
            "message_id": 10,
            "chat": { "id": group_id, "type": "supergroup", "title": "ops" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": "/allow_user",
            "reply_to_message": {
                "message_id": 9,
                "chat": { "id": group_id, "type": "supergroup", "title": "ops" },
                "from": { "id": 7001, "is_bot": false, "first_name": "ReplyUser", "last_name": "One" }
            }
        }
    }))
    .unwrap();
    hub.process_inbound_update(reply_allow).await;
    assert_eq!(
        hub.acl.user_role(&hub.config(), 7001),
        Some(UserRole::Operator)
    );

    // 2. Static Admin runs /allow_user via text_mention (with emoji UTF-16 offset) in the group.
    let mention_allow: Update = serde_json::from_value(json!({
        "update_id": 101,
        "message": {
            "message_id": 11,
            "chat": { "id": group_id, "type": "supergroup", "title": "ops" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": "/allow_user 🎉 Mentioned viewer",
            "entities": [
                { "type": "bot_command", "offset": 0, "length": 11 },
                {
                    "type": "text_mention",
                    "offset": 12,
                    "length": 12,
                    "user": { "id": 7002, "is_bot": false, "first_name": "🎉 Mentioned" }
                }
            ]
        }
    }))
    .unwrap();
    hub.process_inbound_update(mention_allow).await;
    assert_eq!(
        hub.acl.user_role(&hub.config(), 7002),
        Some(UserRole::Viewer)
    );

    // 3. Static Admin runs /users in the group and sees tg://user?id= links.
    let users_upd: Update = serde_json::from_value(json!({
        "update_id": 102,
        "message": {
            "message_id": 12,
            "chat": { "id": group_id, "type": "supergroup", "title": "ops" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": "/users"
        }
    }))
    .unwrap();
    hub.process_inbound_update(users_upd).await;
    assert!(calls.lock().unwrap().iter().any(|(m, b)| {
        m == "sendMessage"
            && b["chat_id"] == json!(group_id)
            && b["text"]
                .as_str()
                .is_some_and(|t| t.contains("tg://user?id=7001") && t.contains("tg://user?id=7002"))
    }));

    // 4. Static Admin runs `/accounts usage __missing_test__` and `/projects use proj-g` in the group.
    let denied_before = state
        .audit
        .recent(&AuditQuery {
            action_prefix: Some("tg.denied".into()),
            limit: 100,
            ..Default::default()
        })
        .len();
    let calls_before = calls.lock().unwrap().len();
    let usage_upd: Update = serde_json::from_value(json!({
        "update_id": 103,
        "message": {
            "message_id": 13,
            "chat": { "id": group_id, "type": "supergroup", "title": "ops" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": "/accounts usage __missing_test__"
        }
    }))
    .unwrap();
    hub.process_inbound_update(usage_upd).await;
    assert!(
        calls.lock().unwrap().len() > calls_before,
        "/accounts usage should send a response in group"
    );
    let proj_use_upd: Update = serde_json::from_value(json!({
        "update_id": 104,
        "message": {
            "message_id": 14,
            "chat": { "id": group_id, "type": "supergroup", "title": "ops" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": "/projects use proj-g"
        }
    }))
    .unwrap();
    hub.process_inbound_update(proj_use_upd).await;
    assert_eq!(
        hub.targets.resolve(group_id, None),
        ChatTarget::Project {
            project_id: "proj-g".into()
        }
    );
    let denied_after_allowed = state
        .audit
        .recent(&AuditQuery {
            action_prefix: Some("tg.denied".into()),
            limit: 100,
            ..Default::default()
        })
        .len();
    assert_eq!(denied_after_allowed, denied_before);

    // 5. DM-only commands (/yolo, /channel_token, /accounts add, /accounts check, /projects add) stay DENIED in groups!
    let calls_before_denied = calls.lock().unwrap().len();
    for (idx, cmd) in [
        "/yolo main",
        "/channel_token",
        "/accounts add work claude",
        "/accounts check",
        "/projects add w-1 proj-x",
    ]
    .iter()
    .enumerate()
    {
        let upd: Update = serde_json::from_value(json!({
            "update_id": 110 + idx as i64,
            "message": {
                "message_id": 20 + idx as i64,
                "chat": { "id": group_id, "type": "supergroup", "title": "ops" },
                "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
                "text": cmd
            }
        }))
        .unwrap();
        hub.process_inbound_update(upd).await;
    }
    assert_eq!(
        calls.lock().unwrap().len(),
        calls_before_denied,
        "denied group commands must stay silent"
    );
    let denied_after = state
        .audit
        .recent(&AuditQuery {
            action_prefix: Some("tg.denied".into()),
            limit: 100,
            ..Default::default()
        })
        .len();
    assert!(denied_after >= denied_before + 5);

    // 6. Newly onboarded dynamic Operator (7001) cannot run group ACL or accounts commands.
    for (idx, cmd) in ["/allow_user 7005", "/users", "/accounts usage"]
        .iter()
        .enumerate()
    {
        let upd: Update = serde_json::from_value(json!({
            "update_id": 120 + idx as i64,
            "message": {
                "message_id": 30 + idx as i64,
                "chat": { "id": group_id, "type": "supergroup", "title": "ops" },
                "from": { "id": 7001, "is_bot": false, "first_name": "ReplyUser" },
                "text": cmd
            }
        }))
        .unwrap();
        hub.process_inbound_update(upd).await;
    }
    assert_eq!(
        calls.lock().unwrap().len(),
        calls_before_denied,
        "dynamic user must remain silently denied"
    );
    assert_eq!(hub.acl.user_role(&hub.config(), 7005), None);

    hub.shutdown().await;
}

#[test]
fn bugs_command_acl_dispatch_and_autofix_handoff() {
    std::thread::Builder::new()
        .name("bugs-cmd-test".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(bugs_command_acl_dispatch_and_autofix_handoff_impl());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn bugs_command_acl_dispatch_and_autofix_handoff_impl() {
    use crate::fleet::store_util::now_unix;
    use crate::main_agent::{MainAgentHub, MainAgentOptions};
    use crate::projects::ProjectSpec;
    use crate::telegram::acl::{ChatCap, UserRole, UserTarget};

    let (base, calls) = start_recording_mock().await;
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();

    let agent_cfg = AdminAgentConfig {
        default_backend: BackendPreset::Custom,
        custom_cmd: Some("false".to_string()),
        fleet_addr: "127.0.0.1:1".to_string(),
        fleet_tls: None,
        ..Default::default()
    };
    let main = MainAgentHub::new(
        core.clone(),
        agent_cfg.clone(),
        MainAgentOptions {
            root: Some(dir.path().join("main_agent")),
            ..Default::default()
        },
    )
    .unwrap();
    state.set_main_hub(Arc::clone(&main));

    let reported_raw = main
        .call_tool(
            "bug_report",
            &json!({
                "action": "report",
                "title": "Render panic on emoji",
                "kind": "bug",
                "severity": "high",
                "component": "telegram/render",
                "repro": "send emoji with mht_secret1234567890",
                "error_excerpt": "byte index out of bounds"
            }),
            None,
        )
        .await
        .unwrap();
    let bug_id = serde_json::from_str::<Value>(&reported_raw).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut cfg = sample_config();
    cfg.enabled = true;
    cfg.mode = TelegramMode::Webhook;
    cfg.webhook_secret = Some("test-webhook-secret-0123456789".to_string());
    cfg.webhook_path_id = Some("test-webhook-path-0123456789".to_string());
    cfg.api_base = base;
    cfg.data_dir = Some(dir.path().to_path_buf());
    let hub = TelegramHub::spawn(cfg, core.clone(), agent_cfg, None).unwrap();
    hub.set_bot_identity(999_999, Some("mh_bot".to_string()));

    let group_id = -100_777;
    hub.acl
        .register_chat(
            &hub.config(),
            group_id,
            "ops",
            ChatCap::Operator,
            1111,
            now_unix(),
        )
        .unwrap();
    hub.acl
        .allow_user(
            &hub.config(),
            &UserTarget::Id(7010),
            UserRole::Operator,
            1111,
            now_unix(),
        )
        .unwrap();

    // 1. A dynamic Operator is a personal user: no bug command reaches the shared store.
    let before = calls.lock().unwrap().len();
    for (idx, text) in ["/bugs list".to_string(), format!("/bugs show {bug_id}")]
        .into_iter()
        .enumerate()
    {
        let upd: Update = serde_json::from_value(json!({
            "update_id": 200 + idx as i64,
            "message": {
                "message_id": 200 + idx as i64,
                "chat": { "id": 7010, "type": "private" },
                "from": { "id": 7010, "is_bot": false, "first_name": "Op" },
                "text": text
            }
        }))
        .unwrap();
        hub.process_inbound_update(upd).await;
    }
    let after_op_reads = calls.lock().unwrap().len();
    assert_eq!(after_op_reads, before);

    let fix_as_op: Update = serde_json::from_value(json!({
        "update_id": 205,
        "message": {
            "message_id": 205,
            "chat": { "id": 7010, "type": "private" },
            "from": { "id": 7010, "is_bot": false, "first_name": "Op" },
            "text": format!("/bugs fix {bug_id}")
        }
    }))
    .unwrap();
    hub.process_inbound_update(fix_as_op).await;
    assert_eq!(calls.lock().unwrap().len(), after_op_reads);

    // 2. Static Admin in Operator group can `/bugs list`, while `/bugs fix` in group stays silently denied.
    let group_list: Update = serde_json::from_value(json!({
        "update_id": 206,
        "message": {
            "message_id": 206,
            "chat": { "id": group_id, "type": "supergroup", "title": "ops" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": "/bugs list"
        }
    }))
    .unwrap();
    hub.process_inbound_update(group_list).await;
    let after_group_list = calls.lock().unwrap().len();
    assert!(after_group_list > after_op_reads);

    let group_fix: Update = serde_json::from_value(json!({
        "update_id": 207,
        "message": {
            "message_id": 207,
            "chat": { "id": group_id, "type": "supergroup", "title": "ops" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": format!("/bugs fix {bug_id}")
        }
    }))
    .unwrap();
    hub.process_inbound_update(group_fix).await;
    assert_eq!(calls.lock().unwrap().len(), after_group_list);

    // 3. Admin DM `/bugs fix` when `mini-harness` project is not registered replies clearly & reverts status.
    let dm_fix_unreg: Update = serde_json::from_value(json!({
        "update_id": 208,
        "message": {
            "message_id": 208,
            "chat": { "id": 1111, "type": "private" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": format!("/bugs fix {bug_id}")
        }
    }))
    .unwrap();
    hub.process_inbound_update(dm_fix_unreg).await;
    assert!(
        calls.lock().unwrap()[after_group_list..]
            .iter()
            .any(|(m, b)| {
                m == "sendMessage"
                    && b["chat_id"] == json!(1111)
                    && b["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("mini-harness") && t.contains("not registered"))
            })
    );
    assert!(!main.bug_autofix().is_busy());
    assert_eq!(
        main.bugs().unwrap().get(&bug_id).unwrap().unwrap().status,
        crate::bugs::BugStatus::Open
    );

    // 4. Register `mini-harness` project and run `/bugs fix` -> starts handoff on `mini-harness`.
    state
        .projects
        .create(
            ProjectSpec {
                id: "mini-harness".into(),
                name: "mini-harness".into(),
                worker_id: "w-offline".into(),
                subdir: "mini-harness".into(),
                ..ProjectSpec::default()
            },
            "test",
        )
        .unwrap();
    let before_handoff_fix = calls.lock().unwrap().len();
    let dm_fix_ok: Update = serde_json::from_value(json!({
        "update_id": 209,
        "message": {
            "message_id": 209,
            "chat": { "id": 1111, "type": "private" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": format!("/bugs fix {bug_id}")
        }
    }))
    .unwrap();
    hub.process_inbound_update(dm_fix_ok).await;
    assert!(
        calls.lock().unwrap()[before_handoff_fix..]
            .iter()
            .any(|(m, b)| {
                m == "sendMessage"
                    && b["chat_id"] == json!(1111)
                    && b["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("Fix handoff") && t.contains("mini-harness"))
            })
    );
    let handoffs = main.list_handoffs();
    assert_eq!(handoffs.len(), 1);
    assert_eq!(handoffs[0].project_id.as_deref(), Some("mini-harness"));
    assert_eq!(handoffs[0].workflow, "direct");
    assert_eq!(handoffs[0].reply_chat_id, Some(1111));
    assert!(handoffs[0].title.contains(&bug_id));
    assert_eq!(
        main.bugs()
            .unwrap()
            .get(&bug_id)
            .unwrap()
            .unwrap()
            .fix_handoff_id
            .as_deref(),
        Some(handoffs[0].id.as_str())
    );

    // Wait briefly for offline-worker handoff failure watcher to clear `busy`.
    tokio::time::timeout(Duration::from_secs(5), async {
        while main.bug_autofix().is_busy() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("autofix slot must release after handoff ends");

    // 5. Admin DM `/bugs auto on|off` and `/bugs close`.
    for (idx, text) in [
        "/bugs auto on".to_string(),
        "/bugs auto off".to_string(),
        format!("/bugs close {bug_id} duplicate"),
    ]
    .into_iter()
    .enumerate()
    {
        let upd: Update = serde_json::from_value(json!({
            "update_id": 210 + idx as i64,
            "message": {
                "message_id": 210 + idx as i64,
                "chat": { "id": 1111, "type": "private" },
                "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
                "text": text
            }
        }))
        .unwrap();
        hub.process_inbound_update(upd).await;
    }
    assert!(!main.bugs_config().read().unwrap().auto_fix);
    assert_eq!(
        main.bugs().unwrap().get(&bug_id).unwrap().unwrap().status,
        crate::bugs::BugStatus::Wontfix
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn deliver_turn_output_relocates_reply_below_approval_and_deletes_placeholder() {
    use std::sync::atomic::{AtomicI64, Ordering};

    // Mock Bot API that returns incrementing message IDs so we can assert exact message order.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let calls: RecordedCalls = Arc::default();
    let recorded = Arc::clone(&calls);
    let next_id = Arc::new(AtomicI64::new(100));
    let next_id_bg = Arc::clone(&next_id);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let Some((method, body)) = read_bot_request(&mut stream).await else {
                continue;
            };
            let reply_result = if method == "sendMessage" {
                let id = next_id_bg.fetch_add(1, Ordering::SeqCst);
                let chat_id = body.get("chat_id").and_then(Value::as_i64).unwrap_or(1);
                json!({
                    "message_id": id,
                    "chat": { "id": chat_id, "type": "private" }
                })
            } else {
                json!(true)
            };
            recorded.lock().unwrap().push((method, body));
            let payload = json!({ "ok": true, "result": reply_result }).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let mut cfg = sample_config();
    cfg.enabled = true;
    cfg.mode = TelegramMode::Webhook;
    cfg.webhook_secret = Some("test-webhook-secret-0123456789".to_string());
    cfg.webhook_path_id = Some("test-webhook-path-0123456789".to_string());
    cfg.api_base = base;
    cfg.data_dir = Some(dir.path().to_path_buf());
    let hub =
        TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();
    let principal = crate::telegram::auth::TgPrincipal {
        user_id: 1111,
        user_name: "Alice".into(),
        level: AdminLevel::Admin,
        toolset: harness_core::tools::Toolset::Admin,
        chat_id: 1111,
        thread_id: None,
        static_admin: true,
    };

    // 1. Simple turn without intermediate approval: edits placeholder in place (no deleteMessage).
    let turn_simple = crate::telegram::dispatch::post_placeholder(
        &hub,
        &principal,
        50,
        InteractionKind::MainCancel,
    )
    .await
    .unwrap();
    let simple_out = render_text("Simple final report", hub.token_str(), false, "reply.txt");
    crate::telegram::dispatch::deliver_turn_output(
        &hub,
        &principal,
        50,
        Some(&turn_simple),
        simple_out,
    )
    .await;
    {
        let log = calls.lock().unwrap();
        assert!(
            log.iter()
                .any(|(m, b)| m == "editMessageText"
                    && b["message_id"] == json!(turn_simple.message_id)),
            "simple turn must edit placeholder in place: {log:?}"
        );
        assert!(
            !log.iter().any(|(m, _)| m == "deleteMessage"),
            "simple turn must not delete placeholder: {log:?}"
        );
    }

    // 2. Turn with an approval message sent after the placeholder: deletes placeholder and posts
    //    the final reply as a NEW message at the bottom AFTER the approval card.
    let before = calls.lock().unwrap().len();
    let turn_with_approval = crate::telegram::dispatch::post_placeholder(
        &hub,
        &principal,
        51,
        InteractionKind::MainCancel,
    )
    .await
    .unwrap();
    let approval_sent = hub
        .send_html(
            1111,
            None,
            Some(51),
            "🤖 <b>Agent Approval Needed</b>\n<b>ID:</b> <code>apr_9</code>".to_string(),
            None,
        )
        .await
        .unwrap();
    assert!(approval_sent.message_id > turn_with_approval.message_id);

    let report_out = render_text(
        "Final report after approval",
        hub.token_str(),
        false,
        "reply.txt",
    );
    crate::telegram::dispatch::deliver_turn_output(
        &hub,
        &principal,
        51,
        Some(&turn_with_approval),
        report_out,
    )
    .await;

    let slice = calls.lock().unwrap()[before..].to_vec();
    let delete_pos = slice
        .iter()
        .position(|(m, b)| {
            m == "deleteMessage" && b["message_id"] == json!(turn_with_approval.message_id)
        })
        .expect("stale placeholder must be deleted when approval was posted after it");
    let final_send_pos = slice
        .iter()
        .position(|(m, b)| {
            m == "sendMessage"
                && b["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Final report after approval"))
        })
        .expect("final reply must be sent as a fresh bottom message");
    assert!(
        final_send_pos > delete_pos,
        "final reply must arrive after deleting the old placeholder"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn stale_and_duplicate_worker_approval_events_are_suppressed() {
    let (base, calls) = start_recording_mock().await;
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let mut cfg = sample_config();
    cfg.enabled = true;
    cfg.mode = TelegramMode::Webhook;
    cfg.webhook_secret = Some("test-webhook-secret-0123456789".to_string());
    cfg.webhook_path_id = Some("test-webhook-path-0123456789".to_string());
    cfg.api_base = base;
    cfg.data_dir = Some(dir.path().to_path_buf());
    let hub =
        TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();

    // 1. Stale WorkerApprovalRequested (not present in FleetState pending approvals) is suppressed.
    let stale_ev = FleetEvent::WorkerApprovalRequested {
        approval_id: "ap-already-resolved".into(),
        worker_id: "w-1".into(),
        task_id: Some("t-1".into()),
        owner: "admin".into(),
        title: "shell".into(),
        created_ms: 1,
    };
    hub.handle_fleet_event(stale_ev).await;
    assert!(
        calls.lock().unwrap().is_empty(),
        "stale approval must not emit any Telegram message"
    );

    // 2. InteractionStore dedup, recently_resolved, remove_by_nonces, and header softening.
    let store = InteractionStore::new();
    let now = Instant::now();
    let ext = ExternalTarget::AgentApproval("apr_77");
    assert!(!store.has_active_external(1111, ext, now));
    assert!(!store.was_recently_resolved(ext));
    store.insert(PendingInteraction {
        nonce: "tg_nonce_a".into(),
        kind: InteractionKind::AgentApproval {
            agent: crate::admin::agent::AdminAgent::new(
                state.admin_core(),
                AdminAgentConfig::default(),
            ),
            req_id: "apr_77".into(),
            summary: "fleet exec".into(),
        },
        chat_id: 1111,
        message_id: 42,
        allowed_users: vec![1111],
        min_level: AdminLevel::Admin,
        expires_at: now + Duration::from_secs(60),
        base_html: "🤖 <b>Agent Approval Needed</b>\n<b>ID:</b> <code>apr_77</code>".into(),
    });
    assert!(store.has_active_external(1111, ext, now));
    assert!(!store.has_active_external(2222, ext, now));
    let swept = store.remove_by_nonces(&["tg_nonce_a".into()]);
    assert_eq!(swept.len(), 1);
    assert!(!store.has_active_external(1111, ext, now));

    store.mark_resolved(ext);
    assert!(store.was_recently_resolved(ext));

    let formatted = crate::telegram::interact::format_resolved_card_html(
        "🤖 <b>Agent Approval Needed</b>\n<b>ID:</b> <code>apr_77</code>",
        "✅ Approved by Alice (telegram)",
    );
    assert!(!formatted.contains("Approval Needed"));
    assert!(formatted.contains("🤖 <b>Agent Approval</b>"));
    assert!(formatted.contains("✅ Approved by Alice (telegram)"));

    hub.shutdown().await;
}

fn assert_balanced_tags(html: &str) {
    for tag in ["b", "i", "s", "u", "code", "pre", "a", "blockquote"] {
        let open_exact = format!("<{tag}>");
        let open_attr = format!("<{tag} ");
        let close = format!("</{tag}>");
        let opens = html.matches(&open_exact).count() + html.matches(&open_attr).count();
        let closes = html.matches(&close).count();
        assert_eq!(opens, closes, "unbalanced <{tag}> in:\n{html}");
    }
}

#[test]
fn markdown_inline_and_block_rules_comprehensive() {
    // Bold, italic, strikethrough, and nested combinations.
    assert_eq!(markdown_to_telegram_html("**kalın**"), "<b>kalın</b>");
    assert_eq!(markdown_to_telegram_html("__çift alt__"), "<b>çift alt</b>");
    assert_eq!(markdown_to_telegram_html("*italik*"), "<i>italik</i>");
    assert_eq!(markdown_to_telegram_html("_alt çizgi_"), "<i>alt çizgi</i>");
    assert_eq!(markdown_to_telegram_html("~~çizili~~"), "<s>çizili</s>");
    assert_eq!(
        markdown_to_telegram_html("**kalın ve *italik* ile ~~çizili~~**"),
        "<b>kalın ve <i>italik</i> ile <s>çizili</s></b>"
    );
    assert_eq!(
        markdown_to_telegram_html("*italik içinde **kalın***"),
        "<i>italik içinde <b>kalın</b></i>"
    );
    assert_eq!(
        markdown_to_telegram_html("**kalın *italik***"),
        "<b>kalın <i>italik</i></b>"
    );
    assert_eq!(
        markdown_to_telegram_html("***ikisi***"),
        "<b><i>ikisi</i></b>"
    );

    // Underscores inside identifiers must not be converted.
    assert_eq!(
        markdown_to_telegram_html("snake_case_identifier foo_bar_baz mini_harness a__b__c"),
        "snake_case_identifier foo_bar_baz mini_harness a__b__c"
    );

    // Inline code must not process markdown and must escape HTML.
    assert_eq!(
        markdown_to_telegram_html("`**bold** <tag> & _x_`"),
        "<code>**bold** &lt;tag&gt; &amp; _x_</code>"
    );

    // Code fences: valid language, no language, invalid language, and HTML injection inside fence.
    let rust_fence = "```rust\nfn main() { let a = \"**x**\"; }\n```";
    assert_eq!(
        markdown_to_telegram_html(rust_fence),
        "<pre><code class=\"language-rust\">fn main() { let a = \"**x**\"; }</code></pre>"
    );

    let plain_fence = "```\nhello <world>\n```";
    assert_eq!(
        markdown_to_telegram_html(plain_fence),
        "<pre><code>hello &lt;world&gt;</code></pre>"
    );

    let bad_lang_quote = "```rust\" onclick=\"x\nlet a = 1;\n```";
    assert_eq!(
        markdown_to_telegram_html(bad_lang_quote),
        "<pre><code>let a = 1;</code></pre>"
    );

    let bad_lang_hash = "```c#\nvar x = 1;\n```";
    assert_eq!(
        markdown_to_telegram_html(bad_lang_hash),
        "<pre><code>var x = 1;</code></pre>"
    );

    let xss_fence = "```\n</pre></code><script>alert(1)</script>\n```";
    assert_eq!(
        markdown_to_telegram_html(xss_fence),
        "<pre><code>&lt;/pre&gt;&lt;/code&gt;&lt;script&gt;alert(1)&lt;/script&gt;</code></pre>"
    );

    // Headings #..###### vs #tag without space.
    for level in 1..=6 {
        let prefix = "#".repeat(level);
        assert_eq!(
            markdown_to_telegram_html(&format!("{prefix} Başlık {level}")),
            format!("<b>Başlık {level}</b>")
        );
    }
    assert_eq!(markdown_to_telegram_html("#tag"), "#tag");

    // Lists (-, *, +) with indentation and horizontal rules (---, ***).
    // Lists, blockquotes, fences and tables are always separated from neighbouring
    // blocks by exactly one blank line; consecutive rules stay on adjacent lines.
    let list_md = "- bir\n  * iki\n+ üç\n---\n***";
    assert_eq!(
        markdown_to_telegram_html(list_md),
        "• bir\n  ◦ iki\n• üç\n\n──────\n──────"
    );

    // Blockquote: consecutive `> ` lines merge into one <blockquote>, while `>5` is not a quote.
    let quote_md = "> satır 1\n> satır 2\n>5";
    assert_eq!(
        markdown_to_telegram_html(quote_md),
        "<blockquote>satır 1\nsatır 2</blockquote>\n\n&gt;5"
    );
}

#[test]
fn markdown_links_and_xss_rejection() {
    assert_eq!(
        markdown_to_telegram_html(
            "[site](http://example.com) and [sec](https://example.com/a?x=1&y=\"2\"<3>)"
        ),
        "<a href=\"http://example.com\">site</a> and <a href=\"https://example.com/a?x=1&amp;y=&quot;2&quot;&lt;3&gt;\">sec</a>"
    );

    // Wikipedia-style balanced parentheses in URL.
    assert_eq!(
        markdown_to_telegram_html("[Rust](https://en.wikipedia.org/wiki/Rust_(lang))"),
        "<a href=\"https://en.wikipedia.org/wiki/Rust_(lang)\">Rust</a>"
    );

    // Dangerous / non-http(s) schemes must be rejected (no <a tag).
    for bad in [
        "[x](javascript:alert(1))",
        "[x](JAVASCRIPT:alert(1))",
        "[x](data:text/html,<script>x</script>)",
        "[x](file:///etc/passwd)",
        "[x](vbscript:msgbox(1))",
        "[x](tg://user?id=1)",
        "[x](./secret.txt)",
    ] {
        let out = markdown_to_telegram_html(bad);
        assert!(!out.contains("<a"), "unexpected <a in {bad} -> {out}");
    }

    // Formatting inside link text is preserved without nested links.
    assert_eq!(
        markdown_to_telegram_html("[**kalın** ve `kod`](https://example.com)"),
        "<a href=\"https://example.com\"><b>kalın</b> ve <code>kod</code></a>"
    );
}

#[test]
fn markdown_unbalanced_and_partial_streaming_safe() {
    for partial in [
        "**yarım kalın",
        "__yarım",
        "*yarım",
        "_yarım",
        "~~yarım",
        "`yarım kod",
        "[yarım](https://example.com",
    ] {
        let out = markdown_to_telegram_html(partial);
        assert_balanced_tags(&out);
    }

    let unclosed_fence = "```python\nprint(\"<hi>\")";
    let fence_out = markdown_to_telegram_html(unclosed_fence);
    assert!(fence_out.starts_with("<pre><code class=\"language-python\">"));
    assert!(fence_out.contains("&lt;hi&gt;"));
    assert!(fence_out.ends_with("</code></pre>"));
    assert_balanced_tags(&fence_out);

    // Streaming progress preview: formats markdown, handles partial, truncates before conversion,
    // stays <= MAX_CHUNK_CHARS and keeps tags balanced.
    let long_stream = format!("**Başlık**\n\n{}", "a ".repeat(MAX_CHUNK_CHARS));
    let preview = render_progress_html(&long_stream, None);
    assert!(preview.chars().count() <= MAX_CHUNK_CHARS);
    assert_balanced_tags(&preview);
    assert!(preview.contains("<b>Başlık</b>"));

    let partial_preview = render_progress_html("```rust\nfn x() { let y = \"**z", None);
    assert!(partial_preview.chars().count() <= MAX_CHUNK_CHARS);
    assert_balanced_tags(&partial_preview);
}

#[test]
fn split_html_balances_all_tags_and_preserves_attributes() {
    let limit = 48;
    for (tag, open) in [
        ("b", "<b>"),
        ("i", "<i>"),
        ("s", "<s>"),
        ("u", "<u>"),
        ("code", "<code>"),
        ("pre", "<pre>"),
        ("blockquote", "<blockquote>"),
    ] {
        let html = format!("{open}{}</{tag}>", "kelime ".repeat(20));
        let chunks = split_html_preserving_pre(&html, limit);
        assert!(chunks.len() > 1, "expected multiple chunks for <{tag}>");
        for chunk in &chunks {
            assert!(chunk.chars().count() <= limit);
            assert_balanced_tags(chunk);
        }
        assert!(chunks[1].starts_with(open));
    }

    // <a href="..."> preserves attributes across split.
    let link_html = format!(
        "<a href=\"https://example.com/a?x=1&amp;y=2\">{}</a>",
        "uzun metin ".repeat(15)
    );
    let link_chunks = split_html_preserving_pre(&link_html, 80);
    assert!(link_chunks.len() > 1);
    for chunk in &link_chunks {
        assert!(chunk.chars().count() <= 80);
        assert_balanced_tags(chunk);
    }
    assert!(link_chunks[1].starts_with("<a href=\"https://example.com/a?x=1&amp;y=2\">"));

    // <pre><code class="language-rust">...</code></pre> preserves attributes across split.
    let code_html = format!(
        "<pre><code class=\"language-rust\">{}</code></pre>",
        "let x = 1 &amp; 2;\n".repeat(12)
    );
    let code_chunks = split_html_preserving_pre(&code_html, 90);
    assert!(code_chunks.len() > 1);
    for chunk in &code_chunks {
        assert!(chunk.chars().count() <= 90);
        assert_balanced_tags(chunk);
        assert!(!chunk.ends_with("&amp"));
        assert!(!chunk.ends_with("&lt"));
        assert!(!chunk.ends_with("&gt"));
        assert!(!chunk.ends_with("&quot"));
    }
    assert!(code_chunks[1].starts_with("<pre><code class=\"language-rust\">"));
}

#[test]
fn render_text_redacts_before_markdown_and_keeps_document_fallback() {
    let bot_tok = "987654321:AASuperSecretBotTokenXYZ987654321000";
    let mht_tok = "mht_secretvalue1234567890";
    let md_with_secrets = format!(
        "**{mht_tok}** [link](https://api.telegram.org/bot{bot_tok}/sendMessage) `{mht_tok}`\n```\n{mht_tok}\n```"
    );

    let RenderedOutput::Chunks(chunks) =
        render_text(&md_with_secrets, Some(bot_tok), false, "out.txt")
    else {
        panic!("expected chunks");
    };
    let joined = chunks.join("");
    assert!(!joined.contains(bot_tok));
    assert!(!joined.contains(mht_tok));
    assert!(joined.contains("<b>"), "missing <b> in `{joined}`");
    assert!(joined.contains("<code>"));
    assert!(joined.contains("<pre>"));

    // preformatted = true skips markdown conversion.
    let RenderedOutput::Chunks(pre_chunks) = render_text("**kalın**", None, true, "pre.txt")
    else {
        panic!("expected chunks");
    };
    assert_eq!(pre_chunks[0], "<pre>**kalın**</pre>");

    // > 5 chunks falls back to Document with raw redacted text (no HTML tags added).
    let long_md = format!("**{mht_tok}**\n{}", "uzun satır metni ".repeat(2000));
    let RenderedOutput::Document { bytes, .. } =
        render_text(&long_md, Some(bot_tok), false, "long.txt")
    else {
        panic!("expected document fallback");
    };
    let doc_text = String::from_utf8(bytes).unwrap();
    assert!(!doc_text.contains(mht_tok));
    assert!(!doc_text.contains("<b>"));
    assert!(doc_text.contains("**"));

    // format_relay_html redacts secrets, keeps project header, converts markdown, and escapes raw HTML.
    let relay = format_relay_html(
        "proj-alpha",
        &format!("**ok** {mht_tok} <script>alert(1)</script>"),
        Some(bot_tok),
    );
    assert!(relay.starts_with("📁 <b>proj-alpha</b>\n"));
    assert!(!relay.contains(mht_tok));
    assert!(relay.contains("<b>ok</b>"));
    assert!(relay.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
}

#[tokio::test]
async fn project_cmd_list_settings_usage_and_auth() {
    use harness_core::permission::PermissionMode;

    use crate::projects::ProjectSpec;
    use crate::telegram::auth::TgPrincipal;

    let (base, calls) = start_recording_mock().await;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let mut cfg = sample_config();
    cfg.enabled = false;
    cfg.api_base = base;
    let hub = TelegramHub::spawn(cfg, core, AdminAgentConfig::default(), None).unwrap();

    state
        .projects
        .create(
            ProjectSpec {
                id: "mini-harness".into(),
                name: "Mini Harness".into(),
                worker_id: "w-1".into(),
                subdir: "mini_harness".into(),
                ..ProjectSpec::default()
            },
            "admin",
        )
        .unwrap();
    state
        .projects
        .create(
            ProjectSpec {
                id: "web-app".into(),
                name: "Web App".into(),
                worker_id: "w-2".into(),
                subdir: "web_app".into(),
                ..ProjectSpec::default()
            },
            "admin",
        )
        .unwrap();

    let admin_dm = TgPrincipal {
        user_id: 1111,
        user_name: "alice".into(),
        chat_id: 1111,
        thread_id: None,
        level: AdminLevel::Admin,
        toolset: harness_core::tools::Toolset::All,
        static_admin: true,
    };
    let group_admin = TgPrincipal {
        chat_id: -10012345,
        ..admin_dm.clone()
    };
    let dm_operator = TgPrincipal {
        user_id: 2222,
        user_name: "bob".into(),
        chat_id: 2222,
        thread_id: None,
        level: AdminLevel::Operator,
        toolset: harness_core::tools::Toolset::All,
        static_admin: false,
    };

    // 1. `/project` (empty) and `/project list` from Admin DM.
    for args in ["", "list"] {
        calls.lock().unwrap().clear();
        super::project_cmd::handle_project(&hub, &admin_dm, 1, args).await;
        let sent: Vec<String> = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, v)| m == "sendMessage" && v["chat_id"] == json!(1111))
            .filter_map(|(_, v)| v["text"].as_str().map(str::to_string))
            .collect();
        assert_eq!(sent.len(), 1, "expected 1 list reply for args={args:?}");
        let html = &sent[0];
        assert_balanced_tags(html);
        for needle in [
            "mini-harness",
            "Mini Harness",
            "web-app",
            "Web App",
            "active",
            "w-1",
            "w-2",
            "mini_harness",
            "web_app",
            "mode=",
            "outside=<code>off</code>",
            "net=<code>off</code>",
            "podman=<code>off</code>",
            "git=<code>off</code>",
        ] {
            assert!(html.contains(needle), "missing `{needle}` in `{html}`");
        }
    }

    // 2. Unauthorized callers receive no reply, leave settings unchanged, and log `tg.denied`.
    calls.lock().unwrap().clear();
    for caller in [&group_admin, &dm_operator] {
        super::project_cmd::handle_project(&hub, caller, 2, "list").await;
        super::project_cmd::handle_project(
            &hub,
            caller,
            3,
            "allow-outside-workspace mini-harness on",
        )
        .await;
        super::project_cmd::handle_project(&hub, caller, 4, "allow-all mini-harness on").await;
    }
    assert!(
        !calls.lock().unwrap().iter().any(|(m, v)| {
            m == "sendMessage" && (v["chat_id"] == json!(-10012345) || v["chat_id"] == json!(2222))
        }),
        "unauthorized callers must not receive replies"
    );
    let unchanged = state.projects.get("mini-harness").unwrap();
    assert!(!unchanged.escape.allow_outside_workspace);
    assert_eq!(unchanged.permission.mode, PermissionMode::Ask);
    let denied_entries = state.audit.recent(&AuditQuery {
        action_prefix: Some("tg.denied".into()),
        limit: 20,
        ..Default::default()
    });
    assert!(
        denied_entries.len() >= 6,
        "expected >= 6 tg.denied audit entries, got {}",
        denied_entries.len()
    );

    // 3. `/project allow-outside-workspace mini-harness on` then `off` from Admin DM.
    super::project_cmd::handle_project(
        &hub,
        &admin_dm,
        5,
        "allow-outside-workspace mini-harness on",
    )
    .await;
    let p_on = state.projects.get("mini-harness").unwrap();
    assert!(p_on.escape.allow_outside_workspace);
    assert!(
        state
            .projects
            .effective_allow_outside_workspace("mini-harness")
    );

    super::project_cmd::handle_project(
        &hub,
        &admin_dm,
        6,
        "allow-outside-workspace mini-harness off",
    )
    .await;
    let p_off = state.projects.get("mini-harness").unwrap();
    assert!(!p_off.escape.allow_outside_workspace);
    assert!(
        !state
            .projects
            .effective_allow_outside_workspace("mini-harness")
    );
    let policy_entries = state.audit.recent(&AuditQuery {
        action_prefix: Some("tg.project.policy".into()),
        limit: 20,
        ..Default::default()
    });
    assert!(
        policy_entries.len() >= 2,
        "expected >= 2 tg.project.policy audit entries, got {}",
        policy_entries.len()
    );

    // 4. `/project allow-all mini-harness on 60` then `off` from Admin DM.
    calls.lock().unwrap().clear();
    super::project_cmd::handle_project(&hub, &admin_dm, 7, "allow-all mini-harness on 60").await;
    let p_auto = state.projects.get("mini-harness").unwrap();
    assert_eq!(p_auto.permission.mode, PermissionMode::AutoAll);
    assert!(p_auto.permission.unattended_until.is_some());
    assert!(calls.lock().unwrap().iter().any(|(m, v)| {
        m == "sendMessage"
            && v["chat_id"] == json!(1111)
            && v["text"]
                .as_str()
                .is_some_and(|t| t.contains("provision") && t.contains("accounts"))
    }));

    super::project_cmd::handle_project(&hub, &admin_dm, 8, "allow-all mini-harness off").await;
    let p_ask = state.projects.get("mini-harness").unwrap();
    assert_eq!(p_ask.permission.mode, PermissionMode::Ask);
    assert!(p_ask.permission.unattended_until.is_none());

    // 5. `/projects allow-all` and `/projects allow-outside-workspace` route cleanly via `projects_cmd`.
    super::projects_cmd::handle_projects(&hub, &admin_dm, 9, "allow-all mini-harness on").await;
    super::projects_cmd::handle_projects(
        &hub,
        &admin_dm,
        10,
        "allow-outside-workspace mini-harness on",
    )
    .await;
    let p_routed = state.projects.get("mini-harness").unwrap();
    assert_eq!(p_routed.permission.mode, PermissionMode::AutoAll);
    assert!(p_routed.escape.allow_outside_workspace);

    // 6. Invalid args and unknown project return helpful HTML with copy-pasteable commands.
    for bad in [
        "allow-all mini-harness maybe",
        "unknown-setting x y",
        "net nonexistent on",
    ] {
        calls.lock().unwrap().clear();
        super::project_cmd::handle_project(&hub, &admin_dm, 11, bad).await;
        let sent: Vec<String> = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, v)| m == "sendMessage" && v["chat_id"] == json!(1111))
            .filter_map(|(_, v)| v["text"].as_str().map(str::to_string))
            .collect();
        assert_eq!(sent.len(), 1, "expected 1 error reply for `{bad}`");
        let html = &sent[0];
        assert_balanced_tags(html);
        assert_ne!(html.trim(), "❌ Invalid arguments.");
        if bad == "net nonexistent on" {
            assert!(
                html.contains("mini-harness"),
                "missing mini-harness in `{html}`"
            );
            assert!(html.contains("web-app"), "missing web-app in `{html}`");
        } else {
            assert!(
                html.contains("<code>/project "),
                "missing copy-pasteable command in `{html}`"
            );
        }
    }

    hub.shutdown().await;
}

#[test]
fn approval_cards_layout_redaction_resolution_and_notify_button_invariant() {
    use harness_core::tools::ScopeAccess;

    use crate::fleet::server::ScopeApproval;
    use crate::telegram::interact::format_resolved_card_html;
    use crate::telegram::notify::{
        WorkerApprovalCardContext, format_agent_approval_card_html,
        format_worker_approval_card_html,
    };

    let secret = "mht_secret_token_value_12345";

    // a) Shell tool approval card.
    let shell_ctx = WorkerApprovalCardContext {
        project_id: Some("mini-harness".to_string()),
        kind: Some("shell".to_string()),
        summary: Some(format!("cargo test --token {secret}")),
        scope: None,
        recommendation: None,
    };
    let shell_html = format_worker_approval_card_html(
        "apr-1",
        "w-1",
        Some("t-1"),
        "alice",
        "shell: cargo test",
        Some(&shell_ctx),
        None,
    );
    assert_balanced_tags(&shell_html);
    for needle in [
        "Approval Required",
        "Project:",
        "mini-harness",
        "Worker:",
        "Tool:",
        "shell",
        "Why:",
        "Details:",
        "<pre>",
    ] {
        assert!(
            shell_html.contains(needle),
            "missing `{needle}` in `{shell_html}`"
        );
    }
    assert!(
        !shell_html.contains(secret),
        "secret leaked in `{shell_html}`"
    );

    // b) Scope escape L2 approval card.
    let scope_ctx = WorkerApprovalCardContext {
        project_id: Some("mini-harness".to_string()),
        kind: Some("scope".to_string()),
        summary: None,
        scope: Some(ScopeApproval {
            path_canon: "/srv/work/shared".to_string(),
            access: ScopeAccess::Write,
            level: "L2",
            ttl_secs: 300,
            reason: "need proto <tag>".to_string(),
            binding_hash: "deadbeef".to_string(),
            project_id: Some("mini-harness".to_string()),
        }),
        recommendation: None,
    };
    let scope_html = format_worker_approval_card_html(
        "apr-2",
        "w-1",
        None,
        "alice",
        "scope escape",
        Some(&scope_ctx),
        None,
    );
    assert_balanced_tags(&scope_html);
    for needle in [
        "Scope Escape (L2)",
        "write",
        "/srv/work/shared",
        "L2: inside worker root",
        "&lt;tag&gt;",
        "Reason (untrusted):",
        "Binding:",
    ] {
        assert!(
            scope_html.contains(needle),
            "missing `{needle}` in `{scope_html}`"
        );
    }

    // c) Agent approval card.
    let agent_html = format_agent_approval_card_html(
        "req-1",
        "admin-agent",
        "shell",
        &format!("run {secret}"),
        None,
        None,
    );
    assert_balanced_tags(&agent_html);
    for needle in ["Approval Required — Agent", "Agent:", "Tool:", "Why:"] {
        assert!(
            agent_html.contains(needle),
            "missing `{needle}` in `{agent_html}`"
        );
    }
    assert!(
        !agent_html.contains(secret),
        "secret leaked in `{agent_html}`"
    );

    // d) FleetEvent approval cards.
    for ev in [
        FleetEvent::ProvisionRequested {
            id: "prov-1".to_string(),
            name: "worker-a".to_string(),
            kind: crate::provision::ProvisionKind::Worker {
                profile: crate::provision::Profile::Restricted,
                tags: vec!["prod".to_string()],
            },
            origin: "main_agent".to_string(),
            note: "setup".to_string(),
            params_hash: "abcdef0123456789".to_string(),
            expires_at: 9_999_999_999,
        },
        FleetEvent::EnrollmentPending {
            worker_id: "w-2".to_string(),
            hostname: "host-2".to_string(),
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            peer: "10.0.0.2:5000".to_string(),
            tags: vec![],
            ts_ms: 1,
        },
        FleetEvent::PairingPending {
            pair_id: "pair-1".to_string(),
            pair_code: "ABCD-EFGH".to_string(),
            fingerprint: "fp-3".to_string(),
            worker_name: Some("worker-3".to_string()),
            hostname: "host-3".to_string(),
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            peer: "10.0.0.3:5000".to_string(),
            tags: vec![],
            expires_at: 9_999_999_999,
            ts_ms: 1,
        },
    ] {
        let html = format_fleet_event_html(&ev, None, 0);
        assert_balanced_tags(&html);
        assert!(
            html.contains("Approval Required"),
            "missing header in `{html}`"
        );
        assert!(html.contains("Why:"), "missing Why: in `{html}`");
    }

    // e) Resolved card softening.
    let resolved = format_resolved_card_html(
        "🛡️ <b>Approval Required</b>\n<i>ID: <code>apr-1</code></i>",
        "✅ Approved by alice",
    );
    assert!(!resolved.contains("Approval Required"));
    assert!(resolved.contains("🛡️ <b>Approval</b>"));
    assert!(resolved.ends_with("\n\n✅ Approved by alice"));

    // f) Notify chat never gets approval buttons even if `approvals = true`.
    let notify_rule = TelegramChatRule {
        id: -10099999,
        thread_id: None,
        role: ChatRole::Notify,
        users: vec![],
        events: vec![],
        approvals: true,
    };
    let admin_rule = TelegramChatRule {
        id: 1111,
        thread_id: None,
        role: ChatRole::Admin,
        users: vec![],
        events: vec![],
        approvals: true,
    };
    assert!(!chat_allows_approval_buttons(&notify_rule));
    assert!(chat_allows_approval_buttons(&admin_rule));
}

#[test]
fn parse_entities_error_detection_drives_plain_text_fallback() {
    // Positives: HTTP 400 or error_code 400 with "can't parse entities" (case-insensitive).
    let positives = [
        TelegramError::Api {
            status: 400,
            error_code: Some(400),
            description: "Bad Request: can't parse entities: Unsupported start tag".to_string(),
        },
        TelegramError::Api {
            status: 200,
            error_code: Some(400),
            description: "Can't Parse Entities".to_string(),
        },
    ];
    for err in &positives {
        assert!(
            err.is_parse_entities_error(),
            "expected parse error: {err:?}"
        );
    }

    // Negatives: wrong status/code, unrelated description, or non-Api variants.
    let negatives = [
        TelegramError::Api {
            status: 400,
            error_code: Some(400),
            description: "Bad Request: message is not modified".to_string(),
        },
        TelegramError::Api {
            status: 403,
            error_code: Some(403),
            description: "can't parse entities".to_string(),
        },
        TelegramError::RateLimited {
            retry_after_secs: 3,
            description: "Too Many Requests: retry after 3".to_string(),
        },
        TelegramError::Conflict {
            description: "Conflict: terminated by other getUpdates request".to_string(),
        },
        TelegramError::Transport("connection reset by peer".to_string()),
        TelegramError::InvalidInput("can't parse entities".to_string()),
    ];
    for err in &negatives {
        assert!(
            !err.is_parse_entities_error(),
            "unexpected parse error: {err:?}"
        );
    }
}

/// Bot API stand-in: rejects the FIRST `sendMessage` with a 400 "can't parse entities"
/// response and answers everything else with success. Records every `(method, body)`.
async fn start_parse_entities_mock() -> (String, RecordedCalls) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let calls: RecordedCalls = Arc::default();
    let recorded = Arc::clone(&calls);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let Some((method, body)) = read_bot_request(&mut stream).await else {
                continue;
            };
            let (reject, chat_id) = {
                let mut log = recorded.lock().unwrap();
                let reject =
                    method == "sendMessage" && !log.iter().any(|(m, _)| m == "sendMessage");
                let chat_id = body.get("chat_id").and_then(Value::as_i64).unwrap_or(1);
                log.push((method.clone(), body));
                (reject, chat_id)
            };
            let response = if reject {
                let payload = json!({
                    "ok": false,
                    "error_code": 400,
                    "description": "Bad Request: can't parse entities: Unsupported start tag \"q\" at byte offset 0"
                })
                .to_string();
                format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                )
            } else {
                let reply_result = if method == "sendMessage" {
                    json!({
                        "message_id": 1,
                        "chat": { "id": chat_id, "type": if chat_id > 0 { "private" } else { "supergroup" } }
                    })
                } else {
                    json!(true)
                };
                let payload = json!({ "ok": true, "result": reply_result }).to_string();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                )
            };
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    (base, calls)
}

#[tokio::test]
async fn send_html_falls_back_to_plain_text_on_parse_entities_error() {
    let (base, calls) = start_parse_entities_mock().await;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let mut cfg = sample_config();
    cfg.enabled = false; // no background getMe/poller traffic
    cfg.api_base = base;
    let hub = TelegramHub::spawn(cfg, core, AdminAgentConfig::default(), None).unwrap();

    let result = hub
        .send_html(
            1111,
            None,
            None,
            "<b>Merhaba</b> <q>dünya</q> &amp; ok".to_string(),
            None,
        )
        .await;
    assert!(
        result.is_ok(),
        "fallback should succeed: {:?}",
        result.as_ref().err()
    );

    let recorded = calls.lock().unwrap().clone();
    let sends: Vec<&Value> = recorded
        .iter()
        .filter(|(m, _)| m == "sendMessage")
        .map(|(_, b)| b)
        .collect();
    assert!(
        sends.len() >= 2,
        "expected HTML attempt + plain retry, got {}",
        sends.len()
    );

    let last_text = sends.last().unwrap()["text"]
        .as_str()
        .expect("sendMessage body must carry text");
    assert!(last_text.contains("Merhaba"), "{last_text}");
    assert!(last_text.contains("dünya"), "{last_text}");
    assert!(
        !last_text.contains('<') && !last_text.contains('>'),
        "plain-text fallback must not contain angle brackets: {last_text}"
    );
}

// ---------------------------------------------------------------------------
// BUG-005: Main Agent approval cards reach Telegram immediately (independent of any turn),
// invalid tool arguments never create an approval, and Notify chats never receive buttons.
// ---------------------------------------------------------------------------

use crate::admin::agent::ApproveOutcome;
use crate::admin::auth::AdminPrincipal;
use crate::main_agent::{MainAgentHub, MainAgentOptions};
use crate::telegram::agent_approvals::post_agent_approval_card;

const BUG005_TIMEOUT: Duration = Duration::from_secs(10);

struct Bug005Fixture {
    _dir: tempfile::TempDir,
    calls: RecordedCalls,
    main: Arc<MainAgentHub>,
    hub: Arc<TelegramHub>,
}

fn bug005_principal(level: AdminLevel, name: &str) -> AdminPrincipal {
    AdminPrincipal {
        level,
        token_id: format!("tk_{name}"),
        token_name: name.to_string(),
    }
}

/// Main hub (Ask mode, default) + spawned Telegram hub on the recording Bot API mock.
/// The forwarder is attached through `spawn` (main hub set first) and again explicitly,
/// which must be a no-op. The active principal is an Operator (no turn is started).
async fn bug005_fixture(chats: Option<Vec<TelegramChatRule>>) -> Bug005Fixture {
    let (base, calls) = start_recording_mock().await;
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main = MainAgentHub::new(
        state.admin_core(),
        AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: Some("false".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            ..Default::default()
        },
        MainAgentOptions {
            root: Some(dir.path().join("main_agent")),
            ..Default::default()
        },
    )
    .unwrap();
    state.set_main_hub(Arc::clone(&main));

    let hub = bug005_hub(state.admin_core(), &main, chats, base, dir.path());

    main.agent()
        .set_active_principal_for_test(bug005_principal(AdminLevel::Operator, "bug005-operator"));
    Bug005Fixture {
        _dir: dir,
        calls,
        main,
        hub,
    }
}

/// Spawns a webhook-mode Telegram hub on `api_base` and attaches it to `main`.
fn bug005_hub(
    core: crate::fleet::AdminCore,
    main: &Arc<MainAgentHub>,
    chats: Option<Vec<TelegramChatRule>>,
    api_base: String,
    data_dir: &std::path::Path,
) -> Arc<TelegramHub> {
    let mut cfg = sample_config();
    if let Some(chats) = chats {
        cfg.chats = chats;
    }
    cfg.enabled = true;
    cfg.mode = TelegramMode::Webhook;
    cfg.webhook_secret = Some("test-webhook-secret-0123456789".to_string());
    cfg.webhook_path_id = Some("test-webhook-path-0123456789".to_string());
    cfg.api_base = api_base;
    cfg.data_dir = Some(data_dir.to_path_buf());
    let hub = TelegramHub::spawn(cfg, core, AdminAgentConfig::default(), None).unwrap();
    hub.set_bot_identity(999_999, Some("mh_bot".to_string()));
    hub.attach_main_agent(Arc::clone(main));
    hub
}

#[tokio::test]
async fn telegram_ask_accepts_a_text_reply_without_buttons() {
    let fx = bug005_fixture(None).await;
    let hub = Arc::clone(&fx.hub);
    let asker = tokio::spawn(async move {
        hub.ask(
            super::Target::ApprovalAdmins,
            "Which release?",
            &[],
            BUG005_TIMEOUT,
        )
        .await
    });
    tokio::time::timeout(BUG005_TIMEOUT, async {
        while fx.hub.interactions.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("ask card must become pending");

    let token = fx.hub.token_str().unwrap();
    let mut msg = make_message(1111, "private", Some(make_user(1111, false)), "Release <2>");
    let mut card = make_message(
        1111,
        "private",
        Some(make_user(999_999, true)),
        "Which release?",
    );
    card.message_id = 1;
    msg.reply_to_message = Some(Box::new(card));
    msg.text = Some("/status".into());
    fx.hub
        .process_inbound_update(Update {
            update_id: 100,
            message: Some(msg.clone()),
            edited_message: None,
            channel_post: None,
            edited_channel_post: None,
            callback_query: None,
        })
        .await;
    assert_eq!(fx.hub.interactions.len(), 1);

    msg.text = Some(format!("Release <2> {token}"));
    fx.hub
        .process_inbound_update(Update {
            update_id: 101,
            message: Some(msg),
            edited_message: None,
            channel_post: None,
            edited_channel_post: None,
            callback_query: None,
        })
        .await;
    let answer = asker.await.unwrap().unwrap();
    let expected = super::render::redact_for_telegram(&format!("Release <2> {token}"), Some(token));
    assert_eq!(answer.choice_index, None);
    assert_eq!(answer.text.as_deref(), Some(expected.as_str()));
    assert!(fx.hub.interactions.is_empty());

    let calls = fx.calls.lock().unwrap();
    assert!(calls.iter().any(|(method, body)| {
        method == "sendMessage"
            && body["text"]
                .as_str()
                .is_some_and(|text| text.contains("metinle"))
            && body["reply_markup"].is_null()
    }));
    assert!(calls.iter().any(|(method, body)| {
        method == "editMessageText"
            && body["text"]
                .as_str()
                .is_some_and(|text| text.contains("Release &lt;2&gt;") && !text.contains(token))
    }));
    let audits = fx.hub.core.audit.recent(&AuditQuery {
        action_prefix: Some("tg.ask.answer".into()),
        limit: 5,
        ..Default::default()
    });
    assert_eq!(audits.len(), 1);
    assert!(!serde_json::to_string(&audits).unwrap().contains(token));
}

#[test]
fn telegram_ask_text_rejects_unauthorized_and_button_only_replies() {
    let store = InteractionStore::new();
    let now = Instant::now();
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let nonce = InteractionStore::generate_nonce();
    store.insert(PendingInteraction {
        nonce: nonce.clone(),
        kind: InteractionKind::Ask {
            question: "Choose an action".into(),
            options: vec!["Continue".into()],
            allow_text: false,
            reply: tx,
        },
        chat_id: 1111,
        message_id: 100,
        allowed_users: vec![1111],
        min_level: AdminLevel::Admin,
        expires_at: now + Duration::from_secs(60),
        base_html: "Question".into(),
    });
    for (chat_id, message_id, user_id, level) in [
        (1111, 100, 2222, AdminLevel::Admin),
        (1111, 100, 1111, AdminLevel::Operator),
        (2222, 100, 1111, AdminLevel::Admin),
        (1111, 101, 1111, AdminLevel::Admin),
    ] {
        assert!(matches!(
            store.try_take_text(chat_id, message_id, user_id, level, now),
            TakeTextOutcome::Ignored
        ));
        assert_eq!(store.len(), 1);
    }
    assert!(matches!(
        store.try_take_text(
            1111,
            100,
            1111,
            AdminLevel::Admin,
            now + Duration::from_secs(60)
        ),
        TakeTextOutcome::Ignored
    ));
    assert!(matches!(
        store.try_take_text(1111, 100, 1111, AdminLevel::Admin, now),
        TakeTextOutcome::ButtonsOnly
    ));
    assert!(matches!(
        store.try_take(
            &InteractionStore::callback_data(&nonce, 0),
            1111,
            100,
            1111,
            AdminLevel::Admin,
            now
        ),
        TakeOutcome::Taken { .. }
    ));
}

/// Starts a Main Agent `fleet` tool call in a task; the task stays blocked until resolved.
fn bug005_fleet_call(main: &Arc<MainAgentHub>, arguments: Value) -> tokio::task::JoinHandle<Value> {
    let agent = Arc::clone(main.agent());
    tokio::spawn(async move {
        agent
            .handle_admin_tool_call_for_test(&json!({ "name": "fleet", "arguments": arguments }))
            .await
            .unwrap()
    })
}

async fn bug005_wait_pending(main: &MainAgentHub) -> String {
    tokio::time::timeout(BUG005_TIMEOUT, async {
        loop {
            if let Some(view) = main.agent().status().pending_approvals.into_iter().next() {
                return view.req_id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("approval must become pending")
}

/// Recorded `sendMessage` bodies that are Agent Approval cards for `req_id`.
fn bug005_cards(calls: &RecordedCalls, req_id: &str) -> Vec<Value> {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, b)| {
            m == "sendMessage"
                && b["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Agent Approval Needed") && t.contains(req_id))
        })
        .map(|(_, b)| b.clone())
        .collect()
}

async fn bug005_wait_card(calls: &RecordedCalls, req_id: &str) -> Value {
    tokio::time::timeout(BUG005_TIMEOUT, async {
        loop {
            if let Some(card) = bug005_cards(calls, req_id).into_iter().next() {
                return card;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("approval card must be sent to Telegram")
}

#[tokio::test]
async fn main_agent_approval_card_is_sent_while_tool_call_blocks() {
    let fx = bug005_fixture(None).await;
    let admin = bug005_principal(AdminLevel::Admin, "bug005-admin");

    let task = bug005_fleet_call(
        &fx.main,
        json!({ "action": "prompt", "selector": "w1", "prompt": "status" }),
    );
    let req_id = bug005_wait_pending(&fx.main).await;

    // No turn is involved: the card must be forwarded while the tool call is still blocked.
    assert!(fx.main.telegram_reply_chat().is_none());
    let card = bug005_wait_card(&fx.calls, &req_id).await;
    assert!(
        !task.is_finished(),
        "the tool call must still be blocked on approval"
    );
    let text = card["text"].as_str().unwrap();
    assert!(text.contains("Agent Approval Needed"), "{text}");
    assert!(text.contains(&req_id), "{text}");
    let rows = card["reply_markup"]["inline_keyboard"]
        .as_array()
        .expect("card must carry an inline keyboard");
    assert!(
        !rows.is_empty(),
        "card must carry Approve/Deny buttons: {card}"
    );

    // Deny to unblock; the tool call must then finish.
    assert_eq!(
        fx.main.approve(&req_id, false, &admin, "test"),
        ApproveOutcome::Resolved
    );
    let out = tokio::time::timeout(BUG005_TIMEOUT, task)
        .await
        .expect("tool call must finish after the approval is resolved")
        .unwrap();
    assert_eq!(out["isError"], true, "{out}");

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn invalid_fleet_args_create_no_approval_and_no_card() {
    let fx = bug005_fixture(None).await;

    for (arguments, missing) in [
        (json!({ "action": "exec" }), "selector"),
        (json!({ "action": "exec", "selector": "w1" }), "command"),
    ] {
        let out = tokio::time::timeout(
            BUG005_TIMEOUT,
            fx.main.agent().handle_admin_tool_call_for_test(&json!({
                "name": "fleet",
                "arguments": arguments.clone(),
            })),
        )
        .await
        .expect("invalid fleet call must return promptly, not wait for approval")
        .unwrap();
        assert_eq!(out["isError"], true, "{arguments}: {out}");
        let output = out["output"].as_str().unwrap_or_default();
        assert!(output.contains(missing), "{arguments}: {out}");
        assert!(
            fx.main.agent().status().pending_approvals.is_empty(),
            "{arguments}: validation must run before any approval is created"
        );
    }

    // Barrier: a later valid approval reaching both admin chats proves the forwarder
    // has handled everything the invalid calls could have emitted before it.
    let task = bug005_fleet_call(
        &fx.main,
        json!({ "action": "prompt", "selector": "w1", "prompt": "status" }),
    );
    let req_id = bug005_wait_pending(&fx.main).await;
    tokio::time::timeout(BUG005_TIMEOUT, async {
        while bug005_cards(&fx.calls, &req_id).len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sentinel card must reach both admin chats");
    let stray: Vec<Value> = fx
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, b)| {
            m == "sendMessage"
                && b["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Agent Approval Needed") && !t.contains(&req_id))
        })
        .map(|(_, b)| b.clone())
        .collect();
    assert!(
        stray.is_empty(),
        "invalid args must never produce an approval card: {stray:?}"
    );

    assert_eq!(
        fx.main.approve(
            &req_id,
            false,
            &bug005_principal(AdminLevel::Admin, "bug005-admin"),
            "test"
        ),
        ApproveOutcome::Resolved
    );
    tokio::time::timeout(BUG005_TIMEOUT, task)
        .await
        .expect("tool call must finish after the approval is resolved")
        .unwrap();

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn forwarder_never_posts_buttons_to_notify_chats() {
    // Only a Notify chat is configured: it is never an approval target.
    let notify_chat_id = -10099999;
    let fx = bug005_fixture(Some(vec![TelegramChatRule {
        id: notify_chat_id,
        thread_id: None,
        role: ChatRole::Notify,
        users: vec![],
        events: vec![],
        approvals: true,
    }]))
    .await;
    // Witness hub with admin chats (and the same Notify chat) on the same event stream.
    let (witness_base, witness_calls) = start_recording_mock().await;
    let witness_dir = tempfile::tempdir().unwrap();
    let witness_state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let witness = bug005_hub(
        witness_state.admin_core(),
        &fx.main,
        None,
        witness_base,
        witness_dir.path(),
    );
    let admin = bug005_principal(AdminLevel::Admin, "bug005-admin");

    // The second approval is the sentinel: once its card is out, both forwarders have
    // handled the first one (posted while it was still pending).
    for _ in 0..2 {
        let task = bug005_fleet_call(
            &fx.main,
            json!({ "action": "prompt", "selector": "w1", "prompt": "status" }),
        );
        let req_id = bug005_wait_pending(&fx.main).await;
        bug005_wait_card(&witness_calls, &req_id).await;
        assert!(
            bug005_cards(&fx.calls, &req_id).is_empty(),
            "no approval-capable admin chat exists, so no card may be posted at all"
        );
        assert_eq!(
            fx.main.approve(&req_id, false, &admin, "test"),
            ApproveOutcome::Resolved
        );
        tokio::time::timeout(BUG005_TIMEOUT, task)
            .await
            .expect("tool call must finish after the approval is resolved")
            .unwrap();
    }

    for calls in [&fx.calls, &witness_calls] {
        let to_notify_with_buttons = calls.lock().unwrap().iter().any(|(m, b)| {
            m == "sendMessage"
                && b["chat_id"] == json!(notify_chat_id)
                && b.get("reply_markup").is_some()
        });
        assert!(
            !to_notify_with_buttons,
            "Notify chats must never receive inline approval buttons"
        );
    }
    assert!(
        !fx.calls.lock().unwrap().iter().any(|(m, b)| {
            m == "sendMessage"
                && b["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Agent Approval Needed"))
        }),
        "no card may be posted at all without an approval-capable admin chat"
    );

    witness.shutdown().await;
    fx.hub.shutdown().await;
}

#[tokio::test]
async fn forwarder_dedups_card_per_chat() {
    let fx = bug005_fixture(None).await;

    let task = bug005_fleet_call(
        &fx.main,
        json!({ "action": "prompt", "selector": "w1", "prompt": "status" }),
    );
    let req_id = bug005_wait_pending(&fx.main).await;
    let card = bug005_wait_card(&fx.calls, &req_id).await;
    let chat_id = card["chat_id"].as_i64().expect("card must name its chat");

    // The interaction is registered after sendMessage returns: wait until dedup can see it.
    let ext = ExternalTarget::AgentApproval(&req_id);
    tokio::time::timeout(BUG005_TIMEOUT, async {
        while !fx
            .hub
            .interactions
            .has_active_external(chat_id, ext, Instant::now())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first card must register a live interaction");

    let chat_cards = |calls: &RecordedCalls| {
        bug005_cards(calls, &req_id)
            .iter()
            .filter(|b| b["chat_id"] == json!(chat_id))
            .count()
    };
    let before = chat_cards(&fx.calls);
    assert_eq!(before, 1, "exactly one card per chat");

    let agent = Arc::clone(fx.main.agent());
    let again = post_agent_approval_card(
        &fx.hub,
        &agent,
        chat_id,
        None,
        None,
        vec![1111],
        &req_id,
        "fleet",
        "exec",
        AdminLevel::Operator,
    )
    .await;
    assert!(
        again.is_none(),
        "a second card for the same chat/req_id must be skipped"
    );

    // Barrier: a later approval's card in the same chat proves the forwarder is past the
    // first request (still pending), so a delayed duplicate would have been recorded.
    let sentinel = bug005_fleet_call(
        &fx.main,
        json!({ "action": "prompt", "selector": "w1", "prompt": "sentinel" }),
    );
    let sentinel_id = tokio::time::timeout(BUG005_TIMEOUT, async {
        loop {
            let pending = fx.main.agent().status().pending_approvals;
            if let Some(view) = pending.into_iter().find(|v| v.req_id != req_id) {
                return view.req_id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sentinel approval must become pending");
    tokio::time::timeout(BUG005_TIMEOUT, async {
        while !bug005_cards(&fx.calls, &sentinel_id)
            .iter()
            .any(|b| b["chat_id"] == json!(chat_id))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sentinel card must reach the same chat");
    assert_eq!(
        chat_cards(&fx.calls),
        before,
        "no duplicate card may be sent"
    );
    assert_eq!(
        fx.main.approve(
            &sentinel_id,
            false,
            &bug005_principal(AdminLevel::Admin, "bug005-admin"),
            "test"
        ),
        ApproveOutcome::Resolved
    );
    tokio::time::timeout(BUG005_TIMEOUT, sentinel)
        .await
        .expect("sentinel call must finish after the approval is resolved")
        .unwrap();

    assert_eq!(
        fx.main.approve(
            &req_id,
            false,
            &bug005_principal(AdminLevel::Admin, "bug005-admin"),
            "test"
        ),
        ApproveOutcome::Resolved
    );
    tokio::time::timeout(BUG005_TIMEOUT, task)
        .await
        .expect("tool call must finish after the approval is resolved")
        .unwrap();

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn attached_approval_forwarder_never_subscribes_to_admin_events() {
    let fx = bug005_fixture(None).await;
    // Invariant D4: the forwarder reads only the redacted `events_tx` stream.
    assert_eq!(fx.main.agent().admin_events_receiver_count(), 0);

    // Also holds across a full approval round-trip through the forwarder.
    let admin = bug005_principal(AdminLevel::Admin, "bug005-admin");
    let task = bug005_fleet_call(
        &fx.main,
        json!({ "action": "prompt", "selector": "w1", "prompt": "status" }),
    );
    let req_id = bug005_wait_pending(&fx.main).await;
    bug005_wait_card(&fx.calls, &req_id).await;
    assert_eq!(fx.main.agent().admin_events_receiver_count(), 0);

    assert_eq!(
        fx.main.approve(&req_id, false, &admin, "test"),
        ApproveOutcome::Resolved
    );
    tokio::time::timeout(BUG005_TIMEOUT, task)
        .await
        .expect("tool call must finish after the approval is resolved")
        .unwrap();
    assert_eq!(fx.main.agent().admin_events_receiver_count(), 0);

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn mode_main_full_auto_requires_private_admin_dm_step_up_and_ask_disables_immediately() {
    use crate::main_agent::MainApprovalMode;

    let fx = bug005_fixture(None).await;

    // 1. `/mode` usage advertises `full-auto`.
    let before_usage = fx.calls.lock().unwrap().len();
    let usage_upd: Update = serde_json::from_value(json!({
        "update_id": 9001,
        "message": {
            "message_id": 9001,
            "chat": { "id": 1111, "type": "private" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": "/mode"
        }
    }))
    .unwrap();
    fx.hub.process_inbound_update(usage_upd).await;
    assert!(
        fx.calls.lock().unwrap()[before_usage..]
            .iter()
            .any(|(m, b)| {
                m == "sendMessage"
                    && b["chat_id"] == json!(1111)
                    && b["text"].as_str().is_some_and(|t| t.contains("full-auto"))
            }),
        "MODE_USAGE reply must list full-auto"
    );

    // 2. `/mode main full-auto` in an Admin group chat (not private DM) is denied with `tg.denied`
    //    and never posts a confirm card.
    let before_group = fx.calls.lock().unwrap().len();
    let group_upd: Update = serde_json::from_value(json!({
        "update_id": 9002,
        "message": {
            "message_id": 9002,
            "message_thread_id": 42,
            "chat": { "id": -10012345, "type": "supergroup", "title": "ops" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": "/mode main full-auto"
        }
    }))
    .unwrap();
    fx.hub.process_inbound_update(group_upd).await;
    assert_eq!(fx.main.approval_mode(), MainApprovalMode::Ask);
    assert!(fx.hub.interactions.is_empty());
    assert!(
        fx.calls.lock().unwrap()[before_group..].is_empty(),
        "denied group /mode main full-auto must emit no Bot API calls"
    );
    let denied_cnt = fx
        .hub
        .core
        .audit
        .recent(&AuditQuery {
            limit: 50,
            action_prefix: Some("tg.denied".to_string()),
            ..Default::default()
        })
        .len();
    assert!(
        denied_cnt >= 1,
        "group /mode main full-auto must audit tg.denied"
    );

    // 3. `/mode main full-auto` in private Admin DM asks for step-up confirmation first.
    let before_dm = fx.calls.lock().unwrap().len();
    let dm_upd: Update = serde_json::from_value(json!({
        "update_id": 9003,
        "message": {
            "message_id": 9003,
            "chat": { "id": 1111, "type": "private" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": "/mode main full-auto"
        }
    }))
    .unwrap();
    fx.hub.process_inbound_update(dm_upd).await;
    assert_eq!(
        fx.main.approval_mode(),
        MainApprovalMode::Ask,
        "full-auto must NOT activate before step-up confirmation"
    );
    let confirm_cb = fx.calls.lock().unwrap()[before_dm..]
        .iter()
        .find_map(|(m, b)| {
            if m == "sendMessage" && b["chat_id"] == json!(1111) {
                b["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                    .as_str()
                    .map(str::to_string)
            } else {
                None
            }
        })
        .expect("step-up confirm card must be posted to private Admin DM");

    // 4. Pressing Confirm enables FullAuto and records principal + `tg.main.mode`.
    let cb_upd = Update {
        update_id: 9004,
        message: None,
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: Some(CallbackQuery {
            id: "cb-full-auto".to_string(),
            from: make_user(1111, false),
            message: Some(Message {
                message_id: 1,
                message_thread_id: None,
                ..make_message(1111, "private", Some(make_user(999_999, true)), "confirm?")
            }),
            data: Some(confirm_cb),
        }),
    };
    fx.hub.process_inbound_update(cb_upd).await;
    // The confirmed action runs on a spawned task.
    for _ in 0..100 {
        if fx.main.approval_mode() == MainApprovalMode::FullAuto {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(fx.main.approval_mode(), MainApprovalMode::FullAuto);
    assert_eq!(fx.main.full_auto_principal_name().as_deref(), Some("alice"));
    let mode_audits = fx.hub.core.audit.recent(&AuditQuery {
        limit: 50,
        action_prefix: Some("tg.main.mode".to_string()),
        ..Default::default()
    });
    assert!(
        mode_audits.iter().any(|r| r.detail["mode"] == "full-auto"),
        "tg.main.mode audit must record full-auto"
    );

    // 5. `/mode main ask` disables immediately without step-up.
    let ask_upd: Update = serde_json::from_value(json!({
        "update_id": 9005,
        "message": {
            "message_id": 9005,
            "chat": { "id": 1111, "type": "private" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": "/mode main ask"
        }
    }))
    .unwrap();
    fx.hub.process_inbound_update(ask_upd).await;
    assert_eq!(fx.main.approval_mode(), MainApprovalMode::Ask);
    assert!(fx.main.full_auto_principal_name().is_none());
    let mode_audits_after = fx.hub.core.audit.recent(&AuditQuery {
        limit: 50,
        action_prefix: Some("tg.main.mode".to_string()),
        ..Default::default()
    });
    assert!(mode_audits_after.iter().any(|r| r.detail["mode"] == "ask"));

    fx.hub.shutdown().await;
}

#[test]
fn approval_delete_after_secs_config_validation_and_serve_toml() {
    let default_cfg = TelegramConfig::default();
    assert_eq!(
        default_cfg.approval_delete_after_secs,
        crate::telegram::config::DEFAULT_APPROVAL_DELETE_AFTER_SECS
    );
    assert_eq!(default_cfg.approval_delete_after_secs, 10);

    // 0 disables auto-delete and is valid; > MAX is rejected.
    crate::telegram::config::validate_approval_delete_after(0).unwrap();
    crate::telegram::config::validate_approval_delete_after(10).unwrap();
    crate::telegram::config::validate_approval_delete_after(3600).unwrap();
    assert!(crate::telegram::config::validate_approval_delete_after(3601).is_err());

    let dir = tempfile::tempdir().unwrap();
    let toml_path = dir.path().join("serve.toml");
    std::fs::write(&toml_path, "[telegram]\napproval_delete_after_secs = 15\n").unwrap();
    let parsed = ServeConfig::load(&toml_path).unwrap();
    assert_eq!(parsed.telegram.approval_delete_after_secs, Some(15));
}

#[tokio::test]
async fn resolved_approval_cards_auto_delete_and_handle_errors_gracefully() {
    // 1. Auto-delete disabled (`approval_delete_after_secs = 0`): never calls `deleteMessage`.
    {
        let (base, calls) = start_recording_mock().await;
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let mut cfg = sample_config();
        cfg.enabled = false;
        cfg.api_base = base;
        cfg.approval_delete_after_secs = 0;
        let hub =
            TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();
        let agent = AdminAgent::new(state.admin_core(), AdminAgentConfig::default());
        hub.interactions.insert(PendingInteraction {
            nonce: "no-del-1".to_string(),
            kind: InteractionKind::AgentApproval {
                agent,
                req_id: "apr_nodel".to_string(),
                summary: "shell".to_string(),
            },
            chat_id: 1111,
            message_id: 501,
            allowed_users: vec![1111],
            min_level: AdminLevel::Admin,
            expires_at: Instant::now() + Duration::from_secs(60),
            base_html: "🤖 <b>Agent Approval Needed</b>".to_string(),
        });
        hub.sync_external_resolution(
            ExternalTarget::AgentApproval("apr_nodel"),
            true,
            "alice",
            "web",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        let log = calls.lock().unwrap().clone();
        assert!(log.iter().any(|(m, _)| m == "editMessageText"));
        assert!(
            !log.iter().any(|(m, _)| m == "deleteMessage"),
            "must not delete when approval_delete_after_secs == 0: {log:?}"
        );
        hub.shutdown().await;
    }

    // 2. Enabled (`approval_delete_after_secs = 1`): edits immediately and deletes after delay.
    {
        let (base, calls) = start_recording_mock().await;
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let mut cfg = sample_config();
        cfg.enabled = false;
        cfg.api_base = base;
        cfg.approval_delete_after_secs = 1;
        let hub =
            TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();
        let agent = AdminAgent::new(state.admin_core(), AdminAgentConfig::default());
        hub.interactions.insert(PendingInteraction {
            nonce: "auto-del-1".to_string(),
            kind: InteractionKind::AgentApproval {
                agent,
                req_id: "apr_del".to_string(),
                summary: "shell".to_string(),
            },
            chat_id: 1111,
            message_id: 777,
            allowed_users: vec![1111],
            min_level: AdminLevel::Admin,
            expires_at: Instant::now() + Duration::from_secs(60),
            base_html: "🤖 <b>Agent Approval Needed</b>".to_string(),
        });
        hub.sync_external_resolution(
            ExternalTarget::AgentApproval("apr_del"),
            false,
            "alice",
            "web",
        )
        .await;

        // Immediately after resolution: edited, not yet deleted.
        {
            let log = calls.lock().unwrap();
            assert!(log.iter().any(|(m, _)| m == "editMessageText"));
            assert!(!log.iter().any(|(m, _)| m == "deleteMessage"));
        }

        // Wait up to 2.5s for the 1s scheduled deleteMessage to arrive.
        let mut deleted = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let log = calls.lock().unwrap();
            if log.iter().any(|(m, body)| {
                m == "deleteMessage" && body["chat_id"] == 1111 && body["message_id"] == 777
            }) {
                deleted = true;
                break;
            }
        }
        assert!(deleted, "expected deleteMessage(1111, 777) after delay");
        hub.shutdown().await;
    }

    // 3. Delete error (e.g. missing bot delete permission) is logged and ignored gracefully.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen_bg = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = read_bot_request(&mut stream).await;
                seen_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let payload = json!({
                    "ok": false,
                    "error_code": 400,
                    "description": "Bad Request: message can't be deleted"
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let mut cfg = sample_config();
        cfg.enabled = false;
        cfg.api_base = base;
        let hub =
            TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();
        hub.schedule_approval_card_delete_after(1111, 888, Duration::from_millis(20));
        for _ in 0..30 {
            if seen.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(seen.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        hub.shutdown().await;
    }
}

#[tokio::test]
async fn telegram_steer_queue_and_notify_chat_write_rejection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let payload =
                r#"{"ok":true,"result":{"message_id":777,"chat":{"id":1111,"type":"private"}}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main = crate::main_agent::MainAgentHub::new(
        state.admin_core(),
        AdminAgentConfig::default(),
        crate::main_agent::MainAgentOptions::default(),
    )
    .unwrap();
    state.set_main_hub(Arc::clone(&main));
    main.agent().set_busy_for_test(true);

    let mut cfg = sample_config();
    cfg.enabled = true;
    cfg.mode = TelegramMode::Webhook;
    cfg.webhook_secret = Some("test-webhook-secret-1234567890".into());
    cfg.webhook_path_id = Some("testpath".into());
    cfg.api_base = base;
    cfg.route = crate::telegram::config::TelegramRoute::Main;
    let hub =
        TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();

    // 1. Notify-only chat (-10099999 in sample_config) MUST be blocked from enqueuing via
    //    plain text, /steer, or /queue.
    for (i, text) in ["hello from notify", "/steer hijack", "/queue clear"]
        .into_iter()
        .enumerate()
    {
        let upd: Update = serde_json::from_value(json!({
            "update_id": 500 + i as i64,
            "message": {
                "message_id": 500 + i as i64,
                "chat": { "id": -10099999, "type": "supergroup" },
                "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
                "text": text
            }
        }))
        .unwrap();
        hub.process_inbound_update(upd).await;
    }
    assert_eq!(
        main.status().queued,
        0,
        "Notify-only chat must never enqueue into MainAgent inbox"
    );

    // 2. Authorized Admin DM `/steer` enqueues a Steer item while MainAgent is busy.
    let steer_upd: Update = serde_json::from_value(json!({
        "update_id": 510,
        "message": {
            "message_id": 510,
            "chat": { "id": 1111, "type": "private" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": "/steer check tests now"
        }
    }))
    .unwrap();
    hub.process_inbound_update(steer_upd).await;
    let items = main.queue_list();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].kind, harness_core::inbox::InboxKind::Steer);
    assert_eq!(items[0].text, "check tests now");

    // 3. `/queue clear` clears the inbox cleanly.
    let clear_upd: Update = serde_json::from_value(json!({
        "update_id": 511,
        "message": {
            "message_id": 511,
            "chat": { "id": 1111, "type": "private" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": "/queue clear"
        }
    }))
    .unwrap();
    hub.process_inbound_update(clear_upd).await;
    assert_eq!(main.status().queued, 0);

    main.agent().set_busy_for_test(false);
    hub.shutdown().await;
}

#[tokio::test]
async fn telegram_empty_steer_main_agent_promotes_order_keeps_attachments_and_drains_once() {
    let (base, calls) = start_recording_mock().await;
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main = crate::main_agent::MainAgentHub::new(
        state.admin_core(),
        AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: Some("false".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            ..Default::default()
        },
        crate::main_agent::MainAgentOptions {
            root: Some(dir.path().join("main_agent")),
            ..Default::default()
        },
    )
    .unwrap();
    state.set_main_hub(Arc::clone(&main));
    main.agent().set_busy_for_test(true);

    let mut cfg = sample_config();
    cfg.enabled = true;
    cfg.mode = TelegramMode::Webhook;
    cfg.webhook_secret = Some("test-webhook-secret-1234567890".into());
    cfg.webhook_path_id = Some("testpath".into());
    cfg.api_base = base;
    cfg.route = crate::telegram::config::TelegramRoute::Main;
    let hub =
        TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();
    hub.set_bot_identity(999_999, Some("mh_bot".to_string()));

    // 1. Empty queue replies in Turkish and records no steer audit.
    hub.process_inbound_update(interrupt_test_update(
        520,
        json!({ "id": 1111, "type": "private" }),
        "/steer",
    ))
    .await;
    assert_eq!(album_sent(&calls, "Kuyrukta bekleyen mesaj yok."), 1);
    assert!(
        state
            .audit
            .recent(&AuditQuery {
                action_prefix: Some("tg.agent.steer".into()),
                limit: 10,
                ..Default::default()
            })
            .is_empty()
    );

    // 2. Notify chat is rejected without touching MainAgent inbox.
    hub.process_inbound_update(interrupt_test_update(
        521,
        json!({ "id": -10099999, "type": "supergroup" }),
        "/steer",
    ))
    .await;

    let alice_principal = crate::admin::auth::AdminPrincipal {
        level: AdminLevel::Admin,
        token_id: "tg:1111".into(),
        token_name: "alice".into(),
    };
    main.agent()
        .set_active_principal_for_test(alice_principal.clone());

    // 3. Queue text1, attachment message, text2, and an interrupt item.
    hub.process_inbound_update(interrupt_test_update(
        522,
        json!({ "id": 1111, "type": "private" }),
        "first queued",
    ))
    .await;
    tokio::time::timeout(BUG005_TIMEOUT, async {
        while main.queue_list().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    main.prompt_from_telegram(
        "with attachment",
        vec![json!({ "type": "image", "data": "abc", "mimeType": "image/png" })],
        alice_principal.clone(),
        1111,
    )
    .await
    .unwrap();
    hub.process_inbound_update(interrupt_test_update(
        523,
        json!({ "id": 1111, "type": "private" }),
        "second queued",
    ))
    .await;
    tokio::time::timeout(BUG005_TIMEOUT, async {
        while main.queue_list().len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    hub.process_inbound_update(interrupt_test_update(
        524,
        json!({ "id": 1111, "type": "private" }),
        "/steer! urgent front",
    ))
    .await;

    let before = main.queue_list();
    assert_eq!(before.len(), 4);
    let id_int = before[0].id;
    let id1 = before[1].id;
    let id_att = before[2].id;
    let id2 = before[3].id;

    // 4. Empty `/steer` promotes text items only, keeps order/ids/attachments/interrupts, audits.
    hub.process_inbound_update(interrupt_test_update(
        525,
        json!({ "id": 1111, "type": "private" }),
        "/steer@mh_bot   ",
    ))
    .await;
    assert_eq!(album_sent(&calls, "2 mesaj"), 1);
    assert_eq!(album_sent(&calls, "ekli 1 mesaj"), 1);

    let after = main.queue_list();
    assert_eq!(
        after
            .iter()
            .map(|m| (m.id, m.kind, m.from.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (
                id_int,
                harness_core::inbox::InboxKind::Queued,
                "telegram:alice"
            ),
            (id1, harness_core::inbox::InboxKind::Steer, "telegram:alice"),
            (
                id_att,
                harness_core::inbox::InboxKind::Queued,
                "telegram:alice"
            ),
            (id2, harness_core::inbox::InboxKind::Steer, "telegram:alice"),
        ]
    );
    let audits = state.audit.recent(&AuditQuery {
        action_prefix: Some("tg.agent.steer".into()),
        limit: 10,
        ..Default::default()
    });
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].detail["outcome"], "promoted");
    assert_eq!(audits[0].detail["count"], 2);

    // 5. Mid-turn drain consumes only promoted steers in order; attachment & interrupt stay.
    let mid = main.drain_turn_steers();
    assert_eq!(mid.iter().map(|m| m.id).collect::<Vec<_>>(), vec![id1, id2]);
    assert!(main.drain_turn_steers().is_empty());

    // 6. If the turn ends right after promotion, post-turn drain processes once (no double delivery).
    hub.process_inbound_update(interrupt_test_update(
        526,
        json!({ "id": 1111, "type": "private" }),
        "late queued",
    ))
    .await;
    tokio::time::timeout(BUG005_TIMEOUT, async {
        while main.queue_list().len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    hub.process_inbound_update(interrupt_test_update(
        527,
        json!({ "id": 1111, "type": "private" }),
        "/steer",
    ))
    .await;
    main.agent().set_busy_for_test(false);
    main.drain_inbox_after_turn().await;
    assert!(main.queue_list().is_empty());
    main.drain_inbox_after_turn().await;
    assert!(main.queue_list().is_empty());

    hub.shutdown().await;
}

#[tokio::test]
async fn telegram_empty_steer_per_chat_session_promotes_order_and_no_double_delivery() {
    let (base, calls) = start_recording_mock().await;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));

    let mut cfg = sample_config();
    cfg.enabled = true;
    cfg.mode = TelegramMode::Webhook;
    cfg.webhook_secret = Some("test-webhook-secret-1234567890".into());
    cfg.webhook_path_id = Some("testpath".into());
    cfg.api_base = base;
    cfg.route = crate::telegram::config::TelegramRoute::Admin;
    let hub =
        TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();

    // 1. No active session -> empty queue reply.
    hub.process_inbound_update(interrupt_test_update(
        540,
        json!({ "id": 1111, "type": "private" }),
        "/steer",
    ))
    .await;
    assert_eq!(album_sent(&calls, "Kuyrukta bekleyen mesaj yok."), 1);

    // 2. Acquire per-chat session and mark it busy.
    let agent = hub.sessions.acquire_for_turn((1111, None)).await.unwrap();
    agent.set_busy_for_test(true);

    // Empty inbox on active session -> empty queue reply.
    hub.process_inbound_update(interrupt_test_update(
        541,
        json!({ "id": 1111, "type": "private" }),
        "/steer",
    ))
    .await;
    assert_eq!(album_sent(&calls, "Kuyrukta bekleyen mesaj yok."), 2);

    // Enqueue q1, s1 (Steer), q2 in order.
    let (q1_id, _) = hub
        .sessions
        .enqueue_for_busy_chat(
            (1111, None),
            "telegram:alice",
            harness_core::inbox::InboxKind::Queued,
            "session first",
        )
        .unwrap();
    let (s1_id, _) = hub
        .sessions
        .enqueue_for_busy_chat(
            (1111, None),
            "telegram:alice",
            harness_core::inbox::InboxKind::Steer,
            "session existing steer",
        )
        .unwrap();
    let (q2_id, _) = hub
        .sessions
        .enqueue_for_busy_chat(
            (1111, None),
            "telegram:alice",
            harness_core::inbox::InboxKind::Queued,
            "session second",
        )
        .unwrap();

    hub.process_inbound_update(interrupt_test_update(
        542,
        json!({ "id": 1111, "type": "private" }),
        "/steer",
    ))
    .await;
    assert_eq!(album_sent(&calls, "2 mesaj"), 1);

    let peek = agent.inbox().peek();
    assert_eq!(
        peek.iter()
            .map(|m| (m.id, m.kind, m.from.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (
                q1_id,
                harness_core::inbox::InboxKind::Steer,
                "telegram:alice"
            ),
            (
                s1_id,
                harness_core::inbox::InboxKind::Steer,
                "telegram:alice"
            ),
            (
                q2_id,
                harness_core::inbox::InboxKind::Steer,
                "telegram:alice"
            ),
        ]
    );
    let audits = state.audit.recent(&AuditQuery {
        action_prefix: Some("tg.agent.steer".into()),
        limit: 10,
        ..Default::default()
    });
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].detail["route"], "session");
    assert_eq!(audits[0].detail["outcome"], "promoted");
    assert_eq!(audits[0].detail["count"], 2);

    // Mid-turn drain returns all steers in FIFO order; post-turn read_all finds nothing left.
    let mid = agent.inbox().drain_steers();
    assert_eq!(
        mid.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![q1_id, s1_id, q2_id]
    );
    assert!(agent.inbox().read_all().is_empty());

    // Turn ended meanwhile: promoted item is drained exactly once by post-turn read_all().
    let (q3_id, _) = hub
        .sessions
        .enqueue_for_busy_chat(
            (1111, None),
            "telegram:alice",
            harness_core::inbox::InboxKind::Queued,
            "session late",
        )
        .unwrap();
    hub.process_inbound_update(interrupt_test_update(
        543,
        json!({ "id": 1111, "type": "private" }),
        "/steer",
    ))
    .await;
    agent.set_busy_for_test(false);
    let post = agent.inbox().read_all();
    assert_eq!(post.len(), 1);
    assert_eq!(post[0].id, q3_id);
    assert_eq!(post[0].kind, harness_core::inbox::InboxKind::Steer);
    assert!(agent.inbox().read_all().is_empty());

    hub.shutdown().await;
}

fn interrupt_test_update(update_id: i64, chat: Value, text: &str) -> Update {
    serde_json::from_value(json!({
        "update_id": update_id,
        "message": {
            "message_id": update_id,
            "chat": chat,
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": text
        }
    }))
    .unwrap()
}

#[test]
fn steer_bang_and_interrupt_parse_to_interrupt_command() {
    for (text, expected) in [
        ("/steer! stop now", "stop now"),
        ("/STEER!stop now", "stop now"),
        ("/steer!   ", ""),
        ("/interrupt do this first", "do this first"),
    ] {
        let msg: Message = serde_json::from_value(json!({
            "message_id": 1,
            "chat": { "id": 1111, "type": "private" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": text
        }))
        .unwrap();
        match parse_message_command(&msg, None, None) {
            ParsedCommand::Interrupt { text } => assert_eq!(text, expected, "{msg:?}"),
            other => panic!("`{text}` parsed as {other:?}"),
        }
    }
}

#[tokio::test]
async fn telegram_interrupt_busy_cancels_and_delivers_first() {
    let (base, calls) = start_recording_mock().await;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main = crate::main_agent::MainAgentHub::new(
        state.admin_core(),
        AdminAgentConfig::default(),
        crate::main_agent::MainAgentOptions::default(),
    )
    .unwrap();
    state.set_main_hub(Arc::clone(&main));
    main.agent().set_busy_for_test(true);

    let mut cfg = sample_config();
    cfg.enabled = true;
    cfg.mode = TelegramMode::Webhook;
    cfg.webhook_secret = Some("test-webhook-secret-1234567890".into());
    cfg.webhook_path_id = Some("testpath".into());
    cfg.api_base = base;
    cfg.route = crate::telegram::config::TelegramRoute::Main;
    let hub =
        TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();

    // An older queued message must end up *behind* the interrupt.
    let earlier = main
        .prompt(
            "earlier queued",
            crate::admin::auth::AdminPrincipal {
                level: AdminLevel::Operator,
                token_id: "t".into(),
                token_name: "web".into(),
            },
            "web",
        )
        .await
        .unwrap();
    assert!(matches!(
        earlier,
        crate::main_agent::PromptOutcome::Queued { .. }
    ));

    for (i, text) in ["/steer! stop now", "/interrupt second urgent"]
        .into_iter()
        .enumerate()
    {
        hub.process_inbound_update(interrupt_test_update(
            600 + i as i64,
            json!({ "id": 1111, "type": "private" }),
            text,
        ))
        .await;
    }
    let items = main.queue_list();
    assert_eq!(items.len(), 3, "{items:?}");
    assert_eq!(items[0].text, "second urgent");
    assert_eq!(items[1].text, "stop now");
    assert_eq!(items[2].text, "earlier queued");
    assert!(
        calls.lock().unwrap().iter().any(|(m, body)| {
            m == "sendMessage"
                && body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("en öne alındı"))
        }),
        "expected the interrupt confirmation reply"
    );

    main.agent().set_busy_for_test(false);
    hub.shutdown().await;
}

#[tokio::test]
async fn telegram_interrupt_idle_starts_normal_turn_without_queueing() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main = crate::main_agent::MainAgentHub::new(
        state.admin_core(),
        AdminAgentConfig::default(),
        crate::main_agent::MainAgentOptions::default(),
    )
    .unwrap();
    let outcome = main
        .interrupt(
            "urgent but idle",
            crate::admin::auth::AdminPrincipal {
                level: AdminLevel::Operator,
                token_id: "t".into(),
                token_name: "tg".into(),
            },
            "telegram",
            None,
        )
        .await;
    assert!(
        matches!(outcome, Ok(crate::main_agent::PromptOutcome::Started)),
        "{outcome:?}"
    );
    assert!(main.queue_list().is_empty());
    let _ = main.cancel().await;
}

#[tokio::test]
async fn telegram_interrupt_from_notify_chat_is_denied() {
    let (base, calls) = start_recording_mock().await;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main = crate::main_agent::MainAgentHub::new(
        state.admin_core(),
        AdminAgentConfig::default(),
        crate::main_agent::MainAgentOptions::default(),
    )
    .unwrap();
    state.set_main_hub(Arc::clone(&main));
    main.agent().set_busy_for_test(true);

    let mut cfg = sample_config();
    cfg.enabled = true;
    cfg.mode = TelegramMode::Webhook;
    cfg.webhook_secret = Some("test-webhook-secret-1234567890".into());
    cfg.webhook_path_id = Some("testpath".into());
    cfg.api_base = base;
    cfg.route = crate::telegram::config::TelegramRoute::Main;
    let hub =
        TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();

    for (i, text) in ["/steer! hijack", "/interrupt hijack"]
        .into_iter()
        .enumerate()
    {
        hub.process_inbound_update(interrupt_test_update(
            700 + i as i64,
            json!({ "id": -10099999, "type": "supergroup" }),
            text,
        ))
        .await;
    }
    assert_eq!(main.status().queued, 0, "Notify chat must not interrupt");
    assert!(
        !calls.lock().unwrap().iter().any(|(_, body)| body["text"]
            .as_str()
            .is_some_and(|t| t.contains("durduruldu"))),
        "Notify chat must not get an interrupt confirmation"
    );

    main.agent().set_busy_for_test(false);
    hub.shutdown().await;
}

// ---------------------------------------------------------------------------
// BUG-012: albums and documents sent together become one turn.
// ---------------------------------------------------------------------------

const ALBUM_GROUP: i64 = -100_500;

struct AlbumFixture {
    _dir: tempfile::TempDir,
    calls: RecordedCalls,
    main: Arc<MainAgentHub>,
    hub: Arc<TelegramHub>,
}

/// Main-routed hub whose batches only flush on demand. A `busy` main queues every turn, so the
/// queue item is exactly the prompt the agent would get.
async fn album_fixture(busy: bool) -> AlbumFixture {
    let (base, calls) = start_recording_mock().await;
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main = MainAgentHub::new(
        state.admin_core(),
        AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: Some("false".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            ..Default::default()
        },
        MainAgentOptions {
            root: Some(dir.path().join("main_agent")),
            ..Default::default()
        },
    )
    .unwrap();
    state.set_main_hub(Arc::clone(&main));
    main.agent().set_busy_for_test(busy);

    let mut cfg = sample_config();
    cfg.chats.push(TelegramChatRule {
        id: ALBUM_GROUP,
        thread_id: None,
        role: ChatRole::Admin,
        users: vec![1111, 2222],
        events: vec![],
        approvals: true,
    });
    cfg.enabled = true;
    cfg.mode = TelegramMode::Webhook;
    cfg.webhook_secret = Some("test-webhook-secret-0123456789".to_string());
    cfg.webhook_path_id = Some("test-webhook-path-0123456789".to_string());
    cfg.api_base = base;
    cfg.data_dir = Some(dir.path().to_path_buf());
    cfg.route = crate::telegram::config::TelegramRoute::Main;
    let hub =
        TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();
    hub.set_bot_identity(999_999, Some("mh_bot".to_string()));
    hub.albums
        .set_timing_for_test(Duration::from_secs(600), Duration::from_secs(600));
    AlbumFixture {
        _dir: dir,
        calls,
        main,
        hub,
    }
}

/// A message update from `user` in `chat` (`chat == user` is a private chat).
fn album_update(id: i64, chat: i64, user: i64, extra: Value) -> Update {
    let kind = if chat > 0 { "private" } else { "supergroup" };
    let mut message = json!({
        "message_id": id,
        "chat": { "id": chat, "type": kind },
        "from": { "id": user, "is_bot": false, "first_name": "U" },
    });
    message
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    serde_json::from_value(json!({ "update_id": id, "message": message })).unwrap()
}

fn doc(file_id: &str, name: &str, group: Option<&str>, caption: Option<&str>) -> Value {
    let mut extra = json!({
        "document": { "file_id": file_id, "file_unique_id": file_id, "file_name": name },
    });
    if let Some(group) = group {
        extra["media_group_id"] = json!(group);
    }
    if let Some(caption) = caption {
        extra["caption"] = json!(caption);
    }
    extra
}

async fn album_send(fx: &AlbumFixture, id: i64, chat: i64, user: i64, extra: Value) {
    fx.hub
        .process_inbound_update(album_update(id, chat, user, extra))
        .await;
}

fn album_flush(fx: &AlbumFixture) -> usize {
    crate::telegram::album::flush_all_for_test(&fx.hub)
}

async fn album_wait_queue(
    main: &MainAgentHub,
    count: usize,
) -> Vec<harness_core::inbox::InboxMessage> {
    tokio::time::timeout(BUG005_TIMEOUT, async {
        loop {
            let items = main.queue_list();
            if items.len() >= count {
                return items;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the batch must be queued")
}

async fn album_done(fx: AlbumFixture) {
    fx.main.agent().set_busy_for_test(false);
    fx.hub.shutdown().await;
}

fn album_sent(calls: &RecordedCalls, needle: &str) -> usize {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, b)| {
            m == "sendMessage" && b["text"].as_str().is_some_and(|t| t.contains(needle))
        })
        .count()
}

fn assert_contains_all(text: &str, needles: &[&str]) {
    for needle in needles {
        assert!(text.contains(needle), "missing `{needle}` in: {text}");
    }
}

async fn album_of_three(fx: &AlbumFixture) {
    for (id, file, name, caption) in [
        (11, "dl-a", "a.txt", None),
        (12, "dl-b", "b.txt", None),
        (13, "dl-c", "c.txt", Some("how many files do you see?")),
    ] {
        album_send(fx, id, 1111, 1111, doc(file, name, Some("g1"), caption)).await;
    }
}

const ALBUM_OF_THREE: &[&str] = &[
    "how many files do you see?",
    "3 files were sent together",
    "a.txt",
    "b.txt",
    "c.txt",
    "content of dl-a",
    "content of dl-b",
    "content of dl-c",
];

#[tokio::test]
async fn album_with_caption_on_last_part_is_one_prompt() {
    let fx = album_fixture(false).await;
    album_of_three(&fx).await;
    assert_eq!(album_flush(&fx), 1);
    let prompts = tokio::time::timeout(BUG005_TIMEOUT, async {
        loop {
            let prompts: Vec<String> = fx
                .main
                .history(20)
                .into_iter()
                .filter_map(|e| match e {
                    harness_agent::history::HistoryEntry::Turn { role, text, .. }
                        if role == "user" =>
                    {
                        Some(text)
                    }
                    _ => None,
                })
                .collect();
            if !prompts.is_empty() {
                return prompts;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the batch must start a turn");
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert_contains_all(&prompts[0], ALBUM_OF_THREE);
    let _ = fx.main.cancel().await;
    fx.hub.shutdown().await;
}

#[tokio::test]
async fn album_while_busy_is_one_queue_item() {
    let fx = album_fixture(true).await;
    album_of_three(&fx).await;
    assert_eq!(album_flush(&fx), 1);
    let items = album_wait_queue(&fx.main, 1).await;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_contains_all(&items[0].text, ALBUM_OF_THREE);
    album_done(fx).await;
}

#[tokio::test]
async fn separate_documents_and_following_text_merge() {
    let fx = album_fixture(true).await;
    album_send(&fx, 21, 1111, 1111, doc("dl-a", "a.txt", None, None)).await;
    album_send(&fx, 22, 1111, 1111, doc("dl-b", "b.txt", None, None)).await;
    album_send(&fx, 23, 1111, 1111, json!({ "text": "compare them" })).await;
    assert_eq!(album_flush(&fx), 1);
    let items = album_wait_queue(&fx.main, 1).await;
    assert_contains_all(
        &items[0].text,
        &["compare them", "content of dl-a", "content of dl-b"],
    );
    album_done(fx).await;
}

#[tokio::test]
async fn command_runs_while_a_batch_is_pending() {
    let fx = album_fixture(true).await;
    album_send(&fx, 31, 1111, 1111, doc("dl-a", "a.txt", None, None)).await;
    album_send(&fx, 32, 1111, 1111, json!({ "text": "/status" })).await;
    assert_eq!(album_sent(&fx.calls, "Fleet Status"), 1);
    assert!(fx.main.queue_list().is_empty());
    assert_eq!(album_flush(&fx), 1);
    let items = album_wait_queue(&fx.main, 1).await;
    assert!(!items[0].text.contains("/status"), "{}", items[0].text);
    assert_contains_all(&items[0].text, &["content of dl-a"]);
    album_done(fx).await;
}

#[tokio::test]
async fn albums_of_two_users_never_merge() {
    let fx = album_fixture(true).await;
    for (id, user, file) in [(41, 1111, "dl-alice"), (42, 2222, "dl-bob")] {
        let extra = doc(file, "f.txt", None, Some("@mh_bot read"));
        album_send(&fx, id, ALBUM_GROUP, user, extra).await;
    }
    assert_eq!(album_flush(&fx), 2);
    let items = album_wait_queue(&fx.main, 2).await;
    assert_eq!(items.len(), 2, "{items:?}");
    for item in &items {
        assert_ne!(
            item.text.contains("content of dl-alice"),
            item.text.contains("content of dl-bob"),
            "{}",
            item.text
        );
    }
    album_done(fx).await;
}

#[tokio::test]
async fn group_album_with_one_addressed_part_admits_siblings_in_either_order() {
    for addressed_first in [true, false] {
        let fx = album_fixture(true).await;
        let mut parts = vec![
            (51, doc("dl-a", "a.txt", Some("g2"), None)),
            (
                52,
                doc("dl-b", "b.txt", Some("g2"), Some("@mh_bot summarize")),
            ),
        ];
        if addressed_first {
            parts.reverse();
        }
        for (id, extra) in parts {
            album_send(&fx, id, ALBUM_GROUP, 1111, extra).await;
        }
        assert_eq!(album_flush(&fx), 1);
        let items = album_wait_queue(&fx.main, 1).await;
        assert_contains_all(
            &items[0].text,
            &["summarize", "content of dl-a", "content of dl-b"],
        );
        album_done(fx).await;
    }
}

#[tokio::test]
async fn unaddressed_group_album_is_dropped_silently() {
    let fx = album_fixture(true).await;
    for (id, file) in [(61, "dl-a"), (62, "dl-b")] {
        let extra = doc(file, "f.txt", Some("g3"), None);
        album_send(&fx, id, ALBUM_GROUP, 1111, extra).await;
    }
    assert_eq!(album_flush(&fx), 0);
    assert!(fx.main.queue_list().is_empty());
    assert!(
        !fx.calls
            .lock()
            .unwrap()
            .iter()
            .any(|(m, _)| m == "getFile" || m == "sendMessage")
    );
    assert_eq!(fx.hub.metrics_snapshot().updates_denied, 0);
    album_done(fx).await;
}

#[test]
fn ten_part_album_costs_one_rate_slot() {
    let limiter = InboundRateLimiter::new(2, Duration::from_secs(60));
    let now = Instant::now();
    for part in 0..10 {
        assert!(
            limiter.check_and_record_album_at(1, "g", now),
            "part {part}"
        );
    }
    assert!(limiter.check_and_record_at(1, now), "second slot is free");
    // The eleventh part needs a slot of its own.
    assert!(!limiter.check_and_record_album_at(1, "g", now));
    assert!(!limiter.check_and_record_at(1, now));
}

#[tokio::test]
async fn failing_album_part_does_not_lose_the_others() {
    let fx = album_fixture(true).await;
    album_send(&fx, 71, 1111, 1111, doc("dl-a", "a.txt", Some("g4"), None)).await;
    let broken = doc("dl-fail", "broken.txt", Some("g4"), None);
    album_send(&fx, 72, 1111, 1111, broken).await;
    assert_eq!(album_flush(&fx), 1);
    let items = album_wait_queue(&fx.main, 1).await;
    assert_contains_all(
        &items[0].text,
        &["content of dl-a", "broken.txt: could not be downloaded"],
    );
    assert_eq!(album_sent(&fx.calls, "Could not read the attachment"), 1);
    album_done(fx).await;
}

#[tokio::test]
async fn large_text_documents_are_referenced_by_path() {
    let fx = album_fixture(true).await;
    album_send(
        &fx,
        81,
        1111,
        1111,
        doc("dl-big1", "one.txt", Some("g5"), None),
    )
    .await;
    album_send(
        &fx,
        82,
        1111,
        1111,
        doc("dl-big2", "two.txt", Some("g5"), None),
    )
    .await;
    assert_eq!(album_flush(&fx), 1);
    let items = album_wait_queue(&fx.main, 1).await;
    let text = &items[0].text;
    assert!(
        text.len() <= harness_core::inbox::DEFAULT_MAX_ITEM_BYTES,
        "{}",
        text.len()
    );
    assert_contains_all(text, &["one.txt", "two.txt", "telegram_media"]);
    album_done(fx).await;
}

#[tokio::test]
async fn channel_token_in_one_part_is_refused() {
    let fx = album_fixture(true).await;
    let token = format!("{}secretvalue", crate::telegram::acl::CHANNEL_TOKEN_PREFIX);
    album_send(&fx, 91, 1111, 1111, doc("dl-a", "a.txt", Some("g6"), None)).await;
    let tainted = doc("dl-b", "b.txt", Some("g6"), Some(token.as_str()));
    album_send(&fx, 92, 1111, 1111, tainted).await;
    assert_eq!(album_sent(&fx.calls, "Channel tokens are only used"), 1);
    assert_eq!(album_flush(&fx), 1);
    let items = album_wait_queue(&fx.main, 1).await;
    assert!(!items[0].text.contains("secretvalue"), "{}", items[0].text);
    assert!(!items[0].text.contains("content of dl-b"));
    album_done(fx).await;
}

#[tokio::test]
async fn pending_batch_flushes_on_its_own_timer() {
    let fx = album_fixture(true).await;
    fx.hub
        .albums
        .set_timing_for_test(Duration::from_millis(20), Duration::from_millis(200));
    let extra = doc("dl-a", "a.txt", None, Some("read it"));
    album_send(&fx, 95, 1111, 1111, extra).await;
    let items = album_wait_queue(&fx.main, 1).await;
    assert_contains_all(&items[0].text, &["read it", "content of dl-a"]);
    album_done(fx).await;
}

// ---------------------------------------------------------------------------
// Personal workspaces: users below Admin reach only their own confined project.
// ---------------------------------------------------------------------------

mod personal {
    use super::*;
    use harness_core::fleet::proto::{
        ERR_TARGET_EXISTS, FLEET_PROTO_VERSION, FileWriteParams, PROBE_SUBDIR, ProbeOutcome,
        ProbeSubdirParams, ProbeSubdirResult, RunTaskParams, WorkerCaps, WorkerHello, b64_decode,
        digest_hex,
    };

    use crate::fleet::store_util::now_unix;
    use crate::projects::ProjectSpec;
    use crate::telegram::acl::{ChatCap, UserRole, UserTarget};
    use crate::telegram::auth::TgPrincipal;
    use crate::telegram::targets::ChatTarget;

    const VIEWER: i64 = 7001;
    const OPERATOR: i64 = 7002;
    const ADMIN: i64 = 1111;
    const GROUP: i64 = -100_600;

    #[derive(Default)]
    struct Seen {
        runs: Mutex<Vec<RunTaskParams>>,
        writes: Mutex<Vec<FileWriteParams>>,
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        calls: RecordedCalls,
        state: Arc<FleetState>,
        main: Arc<MainAgentHub>,
        hub: Arc<TelegramHub>,
        seen: Arc<Seen>,
    }

    impl Fixture {
        async fn send(&self, id: i64, chat: i64, user: i64, extra: Value) {
            self.hub
                .process_inbound_update(album_update(id, chat, user, extra))
                .await;
        }

        async fn text(&self, id: i64, chat: i64, user: i64, text: &str) {
            self.send(id, chat, user, json!({ "text": text })).await;
        }

        fn flush(&self) -> usize {
            crate::telegram::album::flush_all_for_test(&self.hub)
        }

        fn sent(&self, needle: &str) -> usize {
            album_sent(&self.calls, needle)
        }

        fn assert_main_untouched(&self) {
            assert!(self.main.queue_list().is_empty());
            assert!(self.main.history(20).is_empty());
        }

        async fn done(self) {
            self.main.agent().set_busy_for_test(false);
            self.hub.shutdown().await;
        }
    }

    async fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        tokio::time::timeout(BUG005_TIMEOUT, async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    /// A worker that records prompts and uploads and finishes every task at once.
    async fn connect_worker(state: &Arc<FleetState>, seen: Arc<Seen>) {
        let (server_io, client_io) = tokio::io::duplex(1024 * 1024);
        let (sr, sw) = tokio::io::split(server_io);
        let (cr, cw) = tokio::io::split(client_io);
        let hello = WorkerHello {
            msg_type: "worker_hello".into(),
            proto: FLEET_PROTO_VERSION,
            token: None,
            id: "w-p".into(),
            nonce: "nonce-w-p".into(),
            version: "0.1.0".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            hostname: "host".into(),
            cwd: "/srv/work".into(),
            tags: vec![],
            permission: "ask".into(),
            allow_outside_workspace: false,
            caps: WorkerCaps {
                prompt: true,
                max_tasks: 4,
                subdir: true,
                tg_relay: true,
                probe_subdir: true,
                confined: true,
                upload: true,
                ..WorkerCaps::default()
            },
            auth_mode: None,
            pubkey: None,
            new_pubkey: None,
            worker_name: None,
        };
        let st = Arc::clone(state);
        tokio::spawn(async move {
            let peer = "127.0.0.1:40002".parse().unwrap();
            let _ = crate::fleet::server::handle_worker(sr, sw, peer, st, hello).await;
        });
        let mut br = tokio::io::BufReader::new(cr);
        let mut line = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut br, &mut line)
            .await
            .unwrap();
        let (rpc, mut requests, notifications) = crate::rpc::RpcClient::spawn(br, cw);
        tokio::spawn(async move {
            let _notifications = notifications;
            let mut published = std::collections::HashSet::new();
            while let Some(req) = requests.recv().await {
                if req.method == PROBE_SUBDIR {
                    let p: ProbeSubdirParams = serde_json::from_value(req.params).unwrap();
                    let result = ProbeSubdirResult {
                        req_id: p.req_id,
                        outcome: ProbeOutcome::Ok { is_dir: true },
                    };
                    let _ = req
                        .responder
                        .ok(serde_json::to_value(result).unwrap())
                        .await;
                } else if req.method == "files/write" {
                    let p: FileWriteParams = serde_json::from_value(req.params).unwrap();
                    if !published.insert((p.subdir.clone(), p.path.clone())) {
                        let _ = req.responder.err(ERR_TARGET_EXISTS, "target exists").await;
                        continue;
                    }
                    seen.writes.lock().unwrap().push(p);
                    let _ = req.responder.ok(json!({})).await;
                } else if req.method == "fleet/run_task" {
                    let p: RunTaskParams = serde_json::from_value(req.params).unwrap();
                    let task_id = p.task_id.clone();
                    seen.runs.lock().unwrap().push(p);
                    let _ = req.responder.ok(json!({})).await;
                    let _ = rpc
                        .notify(
                            "fleet/task_done",
                            json!({ "task_id": task_id, "stop_reason": "end_turn" }),
                        )
                        .await;
                } else {
                    let _ = req.responder.ok(json!({})).await;
                }
            }
        });
        wait_for("the worker", || state.worker("w-p").is_some()).await;
    }

    /// Main-routed hub with a busy Main Agent: anything that reaches it shows up in its queue.
    async fn fixture(with_worker: bool) -> Fixture {
        let (base, calls) = start_recording_mock().await;
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let main = MainAgentHub::new(
            state.admin_core(),
            AdminAgentConfig {
                default_backend: BackendPreset::Custom,
                custom_cmd: Some("false".to_string()),
                fleet_addr: "127.0.0.1:1".to_string(),
                fleet_tls: None,
                ..Default::default()
            },
            MainAgentOptions {
                root: Some(dir.path().join("main_agent")),
                ..Default::default()
            },
        )
        .unwrap();
        state.set_main_hub(Arc::clone(&main));
        main.agent().set_busy_for_test(true);
        let seen = Arc::new(Seen::default());
        if with_worker {
            connect_worker(&state, Arc::clone(&seen)).await;
        }
        let mut cfg = sample_config();
        cfg.enabled = true;
        cfg.mode = TelegramMode::Webhook;
        cfg.webhook_secret = Some("test-webhook-secret-0123456789".to_string());
        cfg.webhook_path_id = Some("test-webhook-path-0123456789".to_string());
        cfg.api_base = base;
        cfg.data_dir = Some(dir.path().to_path_buf());
        cfg.route = crate::telegram::config::TelegramRoute::Main;
        let hub =
            TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();
        hub.set_bot_identity(999_999, Some("mh_bot".to_string()));
        hub.albums
            .set_timing_for_test(Duration::from_secs(600), Duration::from_secs(600));
        for (id, role) in [(VIEWER, UserRole::Viewer), (OPERATOR, UserRole::Operator)] {
            hub.acl
                .allow_user(&hub.config(), &UserTarget::Id(id), role, ADMIN, now_unix())
                .unwrap();
        }
        hub.acl
            .register_chat(
                &hub.config(),
                GROUP,
                "ops",
                ChatCap::Operator,
                ADMIN,
                now_unix(),
            )
            .unwrap();
        Fixture {
            _dir: dir,
            calls,
            state,
            main,
            hub,
            seen,
        }
    }

    fn personal(user_id: i64) -> TgPrincipal {
        TgPrincipal {
            user_id,
            user_name: "u".into(),
            chat_id: user_id,
            thread_id: None,
            level: AdminLevel::Viewer,
            toolset: harness_core::tools::Toolset::ReadOnly,
            static_admin: false,
        }
    }

    fn shared_project(fx: &Fixture, id: &str, subdir: &str) {
        fx.state
            .projects
            .create(
                ProjectSpec {
                    id: id.into(),
                    name: id.into(),
                    worker_id: "w-p".into(),
                    subdir: subdir.into(),
                    ..ProjectSpec::default()
                },
                "test",
            )
            .unwrap();
    }

    #[tokio::test]
    async fn viewer_and_operator_reach_only_their_own_project() {
        let fx = fixture(true).await;
        fx.text(1, VIEWER, VIEWER, "viewer-dm").await;
        wait_for("the viewer turn", || {
            fx.seen.runs.lock().unwrap().len() == 1
        })
        .await;
        fx.text(2, OPERATOR, OPERATOR, "operator-dm").await;
        wait_for("the operator turn", || {
            fx.seen.runs.lock().unwrap().len() == 2
        })
        .await;
        fx.text(3, GROUP, VIEWER, "@mh_bot viewer-group").await;
        wait_for("the group turn", || fx.seen.runs.lock().unwrap().len() == 3).await;

        let runs = fx.seen.runs.lock().unwrap().clone();
        for (run, (user, text)) in runs.iter().zip([
            (VIEWER, "viewer-dm"),
            (OPERATOR, "operator-dm"),
            (VIEWER, "viewer-group"),
        ]) {
            assert!(run.confined);
            assert_eq!(
                run.subdir.as_deref(),
                Some(format!("mini_harness/users/{user}").as_str())
            );
            assert_contains_all(&run.prompt, &[text, "INDEX.md", "memory/refs", "locked"]);
            assert!(!run.prompt.contains("ALWAYS delegate"), "{}", run.prompt);
        }
        for user in [VIEWER, OPERATOR] {
            let project = fx.state.projects.get(&format!("u{user}")).unwrap();
            assert!(project.confined);
            assert_eq!(project.manager.backend.as_deref(), Some("claude"));
        }
        fx.assert_main_untouched();
        assert_eq!(fx.hub.targets.resolve(VIEWER, None), ChatTarget::Main);
        assert_eq!(fx.hub.targets.resolve(GROUP, None), ChatTarget::Main);
        fx.done().await;
    }

    #[tokio::test]
    async fn viewer_files_land_in_artifacts_renamed_and_without_server_paths() {
        let fx = fixture(true).await;
        let name = "Öğrenci raporu.txt";
        fx.send(1, VIEWER, VIEWER, doc("dl-a", name, Some("g"), None))
            .await;
        fx.send(2, VIEWER, VIEWER, doc("dl-b", name, Some("g"), None))
            .await;
        fx.send(
            3,
            VIEWER,
            VIEWER,
            doc("dl-pdf", "../../.bash\u{202e}rc", Some("g"), None),
        )
        .await;
        assert_eq!(fx.flush(), 1);
        wait_for("the upload turn", || {
            fx.seen.runs.lock().unwrap().len() == 1
        })
        .await;

        let writes = fx.seen.writes.lock().unwrap().clone();
        let year = crate::telegram::user_workspace::year_of(now_unix());
        let paths: Vec<&str> = writes.iter().map(|w| w.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                format!("artifacts/{year}/Öğrenci_raporu.txt"),
                format!("artifacts/{year}/Öğrenci_raporu-2.txt"),
                format!("artifacts/{year}/_.._.bashrc"),
            ]
        );
        for write in &writes {
            assert_eq!(write.subdir.as_deref(), Some("mini_harness/users/7001"));
            assert!(write.final_chunk && write.mkdir && !write.overwrite);
        }
        assert_eq!(b64_decode(&writes[0].b64).unwrap(), b"content of dl-a");
        let sha = digest_hex(&ring::digest::digest(
            &ring::digest::SHA256,
            b"content of dl-a",
        ));
        assert_eq!(writes[0].sha256.as_deref(), Some(sha.as_str()));

        let prompt = fx.seen.runs.lock().unwrap()[0].prompt.clone();
        assert_contains_all(&prompt, &["Öğrenci_raporu-2.txt", "15 bytes", "text/plain"]);
        assert!(!prompt.contains("telegram_media"), "{prompt}");
        fx.assert_main_untouched();
        fx.done().await;
    }

    #[tokio::test]
    async fn admin_reaches_main_and_shared_project_uploads_go_to_uploads() {
        let fx = fixture(true).await;
        fx.text(1, ADMIN, ADMIN, "for main").await;
        wait_for("the main queue", || fx.main.queue_list().len() == 1).await;

        shared_project(&fx, "shared", "shared");
        fx.hub
            .targets
            .set(
                ADMIN,
                None,
                ChatTarget::Project {
                    project_id: "shared".into(),
                },
                ADMIN,
            )
            .unwrap();
        fx.send(2, ADMIN, ADMIN, doc("dl-a", "a.txt", None, None))
            .await;
        assert_eq!(fx.flush(), 1);
        wait_for("the project turn", || {
            fx.seen.runs.lock().unwrap().len() == 1
        })
        .await;
        let write = fx.seen.writes.lock().unwrap()[0].clone();
        assert_eq!(write.path, "uploads/a.txt");
        assert_eq!(write.subdir.as_deref(), Some("shared"));
        let prompt = fx.seen.runs.lock().unwrap()[0].prompt.clone();
        assert!(!prompt.contains("telegram_media"), "{prompt}");
        fx.done().await;
    }

    #[tokio::test]
    async fn user_agent_sets_and_resets_the_model_of_one_personal_workspace() {
        let fx = fixture(true).await;
        fx.text(1, ADMIN, ADMIN, "/user_agent 7001 opus-high").await;
        wait_for("the confirmation", || fx.sent("kişiye özel") == 1).await;
        let project = fx.state.projects.get("u7001").unwrap();
        assert!(project.confined);
        assert_eq!(project.manager.backend.as_deref(), Some("claude"));
        assert_eq!(project.manager.model.as_deref(), Some("opus"));
        assert_eq!(project.manager.reasoning.as_deref(), Some("high"));
        assert!(fx.state.projects.get("u7002").is_none());

        fx.text(2, VIEWER, VIEWER, "own-model").await;
        wait_for("the turn", || fx.seen.runs.lock().unwrap().len() == 1).await;
        let run = fx.seen.runs.lock().unwrap()[0].clone();
        assert_eq!(run.model.as_deref(), Some("opus"));
        assert_eq!(run.reasoning.as_deref(), Some("high"));

        fx.state
            .projects
            .set_manager_session("u7001", "sess-1")
            .unwrap();
        let before = fx.state.projects.get("u7001").unwrap();
        fx.text(3, ADMIN, ADMIN, "/user_agent u7001 reset").await;
        wait_for("the reset", || fx.sent("ayarlanmamış") == 1).await;
        let mut expected = before;
        expected.manager.model = None;
        expected.manager.reasoning = None;
        assert_eq!(fx.state.projects.get("u7001").unwrap(), expected);

        // Another project keeps its own setting.
        shared_project(&fx, "shared", "shared");
        fx.state
            .projects
            .set_manager_model("shared", Some("shared-model".into()), None)
            .unwrap();
        fx.hub
            .targets
            .set(
                ADMIN,
                None,
                ChatTarget::Project {
                    project_id: "shared".into(),
                },
                ADMIN,
            )
            .unwrap();
        fx.text(4, ADMIN, ADMIN, "shared-turn").await;
        wait_for("the shared turn", || {
            fx.seen.runs.lock().unwrap().len() == 2
        })
        .await;
        assert_eq!(
            fx.seen.runs.lock().unwrap()[1].model.as_deref(),
            Some("shared-model")
        );

        let audit = fx.state.audit.recent(&AuditQuery {
            action_prefix: Some("tg.user_agent".into()),
            limit: 10,
            ..Default::default()
        });
        let actions: Vec<&str> = audit.iter().map(|r| r.action.as_str()).collect();
        assert!(actions.contains(&"tg.user_agent.set"), "{actions:?}");
        assert!(actions.contains(&"tg.user_agent.reset"), "{actions:?}");
        fx.done().await;
    }

    #[tokio::test]
    async fn user_agent_refuses_unauthorized_callers_and_bad_targets() {
        let fx = fixture(true).await;
        fx.text(1, GROUP, ADMIN, "/user_agent 7001 opus").await;
        fx.text(2, VIEWER, VIEWER, "/user_agent 7001 opus").await;
        fx.text(3, OPERATOR, OPERATOR, "/user_agent").await;
        assert_eq!(fx.sent(""), 0);
        let denied = fx.state.audit.recent(&AuditQuery {
            action_prefix: Some("tg.denied".into()),
            limit: 100,
            ..Default::default()
        });
        assert!(denied.len() >= 3, "{denied:?}");

        fx.text(4, ADMIN, ADMIN, "/user_agent 1111 opus").await;
        fx.text(5, ADMIN, ADMIN, "/user_agent 4242 opus").await;
        wait_for("the refusals", || fx.sent("kişisel kullanıcı değil") == 2).await;
        fx.text(6, ADMIN, ADMIN, "/user_agent 7001 agy/sonnet")
            .await;
        wait_for("the backend refusal", || fx.sent("claude") >= 1).await;
        assert!(fx.state.projects.list().is_empty());
        fx.done().await;
    }

    #[tokio::test]
    async fn user_agent_changes_nothing_without_a_worker() {
        let fx = fixture(false).await;
        fx.text(1, ADMIN, ADMIN, "/user_agent 7001 opus").await;
        wait_for("the error", || fx.sent("çevrimiçi worker yok") == 1).await;
        assert!(fx.state.projects.get("u7001").is_none());
        fx.done().await;
    }

    #[tokio::test]
    async fn personal_failure_never_falls_back_to_main_or_changes_targets() {
        let fx = fixture(false).await;
        let target = ChatTarget::Project {
            project_id: "shared".into(),
        };
        fx.hub
            .targets
            .set(VIEWER, None, target.clone(), ADMIN)
            .unwrap();
        fx.text(1, VIEWER, VIEWER, "hello").await;
        wait_for("the error", || fx.sent("Kişisel çalışma alanın") == 1).await;
        fx.assert_main_untouched();
        assert_eq!(fx.hub.targets.resolve(VIEWER, None), target);
        assert!(fx.state.projects.get("u7001").is_none());
        fx.done().await;
    }

    #[tokio::test]
    async fn a_pre_existing_unconfined_user_project_is_refused() {
        let fx = fixture(true).await;
        shared_project(&fx, "u7001", "mini_harness/users/7001");
        fx.text(1, VIEWER, VIEWER, "hello").await;
        wait_for("the refusal", || fx.sent("Kişisel çalışma alanın") == 1).await;
        assert!(fx.seen.runs.lock().unwrap().is_empty());
        assert!(!fx.state.projects.get("u7001").unwrap().confined);
        fx.assert_main_untouched();
        fx.done().await;
    }

    #[tokio::test]
    async fn a_personal_user_cannot_route_to_another_users_project() {
        let fx = fixture(true).await;
        fx.text(1, VIEWER, VIEWER, "mine").await;
        wait_for("the first turn", || fx.seen.runs.lock().unwrap().len() == 1).await;
        let msg: Message = serde_json::from_value(json!({
            "message_id": 2,
            "chat": { "id": OPERATOR, "type": "private" },
            "from": { "id": OPERATOR, "is_bot": false, "first_name": "U" },
            "text": "theirs"
        }))
        .unwrap();
        crate::telegram::project_route::route(
            &fx.hub,
            personal(OPERATOR),
            vec![msg],
            "theirs".to_string(),
            "u7001".to_string(),
        )
        .await;
        assert_eq!(fx.seen.runs.lock().unwrap().len(), 1);
        assert_eq!(fx.sent("sana ait değil"), 1);
        fx.assert_main_untouched();
        fx.done().await;
    }

    #[tokio::test]
    async fn personal_commands_and_buttons_cannot_touch_anything_shared() {
        let fx = fixture(true).await;
        for (id, text) in [
            (1, "/run w-p do it"),
            (2, "/exec w-p ls"),
            (3, "/tasks"),
            (4, "/status"),
        ] {
            fx.text(id, OPERATOR, OPERATOR, text).await;
        }
        assert_eq!(fx.sent(""), 0);
        let denied = fx.state.audit.recent(&AuditQuery {
            action_prefix: Some("tg.denied".into()),
            limit: 100,
            ..Default::default()
        });
        assert!(denied.len() >= 4, "{denied:?}");
        assert!(fx.hub.interactions.is_empty());

        let nonce = InteractionStore::generate_nonce();
        fx.hub.interactions.insert(PendingInteraction {
            nonce: nonce.clone(),
            kind: InteractionKind::MainCancel,
            chat_id: OPERATOR,
            message_id: 5,
            allowed_users: vec![OPERATOR],
            min_level: AdminLevel::Operator,
            expires_at: Instant::now() + Duration::from_secs(60),
            base_html: "x".into(),
        });
        let callback: Update = serde_json::from_value(json!({
            "update_id": 900,
            "callback_query": {
                "id": "c1",
                "from": { "id": OPERATOR, "is_bot": false, "first_name": "U" },
                "message": { "message_id": 5, "chat": { "id": OPERATOR, "type": "private" } },
                "data": InteractionStore::callback_data(&nonce, 0)
            }
        }))
        .unwrap();
        fx.hub.process_inbound_update(callback).await;
        assert_eq!(fx.hub.interactions.len(), 1, "the button must survive");

        fx.text(6, OPERATOR, OPERATOR, "/cancel").await;
        assert!(fx.main.status().busy);
        assert_eq!(fx.sent("İptal edilecek bir görevin yok"), 1);
        fx.assert_main_untouched();
        fx.done().await;
    }

    #[tokio::test]
    async fn a_message_for_a_busy_project_is_queued_and_runs_as_one_turn() {
        let fx = fixture(true).await;
        let guard = fx
            .state
            .project_gate
            .acquire(
                "u7001",
                crate::project_gate::GateHolder::Telegram {
                    chat_id: VIEWER,
                    thread_id: None,
                },
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        fx.text(1, VIEWER, VIEWER, "ilk-istek").await;
        wait_for("the first queue notice", || fx.sent("sıraya alındı") == 1).await;
        fx.text(2, VIEWER, VIEWER, "ikinci-istek").await;
        wait_for("the second queue notice", || fx.sent("sıraya alındı") == 2).await;
        assert!(fx.seen.runs.lock().unwrap().is_empty());
        drop(guard);
        wait_for("the merged turn", || {
            !fx.seen.runs.lock().unwrap().is_empty()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        let runs = fx.seen.runs.lock().unwrap().clone();
        assert_eq!(runs.len(), 1);
        assert_contains_all(&runs[0].prompt, &["ilk-istek", "ikinci-istek"]);
        fx.done().await;
    }

    #[tokio::test]
    async fn cancel_drops_the_pending_batch() {
        let fx = fixture(false).await;
        fx.main.agent().set_busy_for_test(false);
        fx.send(1, ADMIN, ADMIN, doc("dl-a", "a.txt", None, None))
            .await;
        fx.text(2, ADMIN, ADMIN, "/cancel").await;
        assert_eq!(fx.flush(), 0);
        fx.assert_main_untouched();
        fx.done().await;
    }

    #[test]
    fn upload_names_keep_letters_and_extension_only() {
        use crate::telegram::media::upload_file_name;
        assert_eq!(upload_file_name("Çağrı İş.pdf"), "Çağrı_İş.pdf");
        assert_eq!(upload_file_name("a/b\\c\n.md"), "a_b_c.md");
        assert_eq!(upload_file_name("..."), "file");
        assert_eq!(upload_file_name("\u{202e}x.zip"), "x.zip");
        let long = upload_file_name(&format!("{}.docx", "ş".repeat(400)));
        assert!(long.len() <= 105 && long.ends_with(".docx"), "{long}");
    }

    async fn read_raw_bot_request(
        stream: &mut TcpStream,
    ) -> Option<(String, Vec<(String, String)>, Vec<u8>)> {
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
            let mut headers = Vec::new();
            for line in head.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':') {
                    headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
                }
            }
            let length = headers
                .iter()
                .find(|(k, _)| k == "content-length")
                .and_then(|(_, v)| v.parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() < end + 4 + length {
                continue;
            }
            let target = head.split_whitespace().nth(1)?;
            let method = target.split('?').next()?.rsplit('/').next()?.to_string();
            let body = buf[end + 4..end + 4 + length].to_vec();
            return Some((method, headers, body));
        }
    }

    #[tokio::test]
    async fn send_document_uses_octet_stream_50mib_cap_and_notify_document_routes_and_redacts() {
        use crate::telegram::client::MAX_DOCUMENT_BYTES;
        use crate::telegram::render::MAX_RENDER_DOCUMENT_BYTES;

        assert_eq!(MAX_DOCUMENT_BYTES, 50 * 1024 * 1024);
        assert_eq!(MAX_RENDER_DOCUMENT_BYTES, 5 * 1024 * 1024);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        type CapturedMultipart = (String, Vec<(String, String)>, Vec<u8>);
        let captured: Arc<Mutex<Vec<CapturedMultipart>>> = Arc::default();
        let captured_srv = Arc::clone(&captured);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let Some((method, headers, body)) = read_raw_bot_request(&mut stream).await else {
                    continue;
                };
                if method == "sendDocument" {
                    captured_srv
                        .lock()
                        .unwrap()
                        .push((method.clone(), headers, body));
                }
                let result = if method == "getMe" {
                    json!({ "id": 123456789, "is_bot": true, "first_name": "MockBot", "username": "mock_bot" })
                } else if method == "sendDocument" {
                    json!({
                        "message_id": 7,
                        "chat": { "id": 1111, "type": "private" }
                    })
                } else {
                    json!(true)
                };
                let payload = json!({
                    "ok": true,
                    "result": result
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let bot_secret = "123456789:AAFakeTestTokenForUnitTests0123456789";
        let client =
            TelegramClient::new(BotToken::new(bot_secret).unwrap(), Some(base.clone())).unwrap();
        let pdf_bytes = b"%PDF-1.4\n\x00\x01\xffbinary-body";
        client
            .send_document(1111, None, None, Some("hi"), "report.pdf", pdf_bytes)
            .await
            .unwrap();

        let err = client
            .send_document(
                1111,
                None,
                None,
                None,
                "huge.bin",
                &vec![b'a'; MAX_DOCUMENT_BYTES + 1],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, TelegramError::InvalidInput(_)), "{err:?}");

        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let mut cfg = sample_config();
        cfg.enabled = true;
        cfg.mode = TelegramMode::Webhook;
        cfg.webhook_secret = Some("whsec_test_secret_0123456789abcdef".to_string());
        cfg.webhook_path_id = Some("path_test_1234".to_string());
        cfg.api_base = base;
        let hub =
            TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();

        // Empty or >50MiB rejected before sending.
        assert!(
            hub.notify_document(None, "a.pdf", b"", None, false)
                .await
                .is_err()
        );
        assert!(
            hub.notify_document(
                None,
                "huge.bin",
                &vec![1u8; MAX_DOCUMENT_BYTES + 1],
                None,
                false
            )
            .await
            .is_err()
        );

        // Default `None` routes only to ApprovalAdmins (`1111` and `-10012345`), NOT Notify `-10099999`.
        let leak = "mht_deadbeefcafe0123456789abcdef";
        let long_caption = format!(
            "tok={bot_secret} secret={leak} <tag>& {}",
            "🚀".repeat(1200)
        );
        let sent_default = hub
            .notify_document(
                None,
                "../../evil name.pdf",
                pdf_bytes,
                Some(&long_caption),
                false,
            )
            .await
            .unwrap();
        assert_eq!(sent_default, vec![1111, -10012345]);

        // Explicit Notify chat succeeds when `admin_only = false`, fails when `admin_only = true`.
        assert!(
            hub.notify_document(Some(-10099999), "note.txt", b"ok", None, true)
                .await
                .is_err()
        );
        let sent_notify = hub
            .notify_document(Some(-10099999), "note.txt", b"ok", None, false)
            .await
            .unwrap();
        assert_eq!(sent_notify, vec![-10099999]);

        let calls = captured.lock().unwrap().clone();
        assert_eq!(calls.len(), 4);
        let (_, headers0, body0) = &calls[0];
        assert!(
            headers0.iter().any(
                |(k, v)| k == "content-type" && v.starts_with("multipart/form-data; boundary=")
            )
        );
        let body0_lossy = String::from_utf8_lossy(body0);
        assert!(body0_lossy.contains("Content-Type: application/octet-stream"));
        assert!(!body0_lossy.contains("Content-Type: text/plain"));
        assert!(body0.windows(pdf_bytes.len()).any(|w| w == pdf_bytes));

        // Verify caption redaction, HTML escaping, filename sanitization, and <=1024-char cap on call 1.
        let (_, _, body1) = &calls[1];
        let body1_lossy = String::from_utf8_lossy(body1);
        assert!(!body1_lossy.contains(bot_secret));
        assert!(!body1_lossy.contains(leak));
        assert!(body1_lossy.contains("filename=\"_.._evil_name.pdf\""));
        assert!(body1_lossy.contains("&lt;tag&gt;&amp;"));
        let cap_marker = "name=\"caption\"\r\n\r\n";
        let cap_start = body1_lossy.find(cap_marker).unwrap() + cap_marker.len();
        let cap_end = body1_lossy[cap_start..].find("\r\n--").unwrap() + cap_start;
        let sent_cap = &body1_lossy[cap_start..cap_end];
        assert!(
            sent_cap.chars().count() <= 1024,
            "len={}",
            sent_cap.chars().count()
        );

        // Entity-boundary truncation check when caption consists of `&` / `<` near 1024 chars.
        let ampersands = "&<".repeat(300);
        hub.notify_document(Some(1111), "amp.txt", b"ok", Some(&ampersands), false)
            .await
            .unwrap();
        let calls_after = captured.lock().unwrap().clone();
        let body_amp = String::from_utf8_lossy(&calls_after.last().unwrap().2);
        let amp_start = body_amp.find(cap_marker).unwrap() + cap_marker.len();
        let amp_end = body_amp[amp_start..].find("\r\n--").unwrap() + amp_start;
        let sent_amp = &body_amp[amp_start..amp_end];
        assert!(sent_amp.chars().count() <= 1024);
        assert!(
            sent_amp.ends_with("&amp;") || sent_amp.ends_with("&lt;"),
            "{sent_amp}"
        );

        hub.shutdown().await;
    }

    mod project_steer_tests {
        use super::*;
        use crate::projects::ProjectSpec;
        use crate::telegram::acl::{ChatCap, UserRole, UserTarget};
        use crate::telegram::auth::TgPrincipal;
        use crate::telegram::dispatch::handle_authorized_update;
        use crate::telegram::targets::ChatTarget;
        use harness_core::fleet::proto::{
            FLEET_PROTO_VERSION, FleetSteerMode, METHOD_STEER_TASK, PROBE_SUBDIR, ProbeOutcome,
            ProbeSubdirParams, ProbeSubdirResult, RunTaskParams, SteerTaskParams, SteerTaskResult,
            WorkerCaps, WorkerHello,
        };

        const ADMIN: i64 = 1111;
        const ADMIN_GROUP: i64 = -10012345;
        const NOTIFY_GROUP: i64 = -10099999;
        const OP_GROUP: i64 = -100_600;
        const PERSONAL_USER: i64 = 7001;

        struct SteerHold {
            match_substr: String,
            arrived_tx: Option<tokio::sync::oneshot::Sender<()>>,
            release_rx: Option<tokio::sync::oneshot::Receiver<Result<(), (i64, String)>>>,
        }

        struct SteerWorkerHandle {
            runs: Arc<Mutex<Vec<RunTaskParams>>>,
            steers: Arc<Mutex<Vec<SteerTaskParams>>>,
            finish_tx: tokio::sync::broadcast::Sender<()>,
            steer_outcomes: Arc<Mutex<std::collections::VecDeque<Result<(), (i64, String)>>>>,
            steer_hold: Arc<Mutex<Option<SteerHold>>>,
        }

        async fn connect_steer_worker(state: &Arc<FleetState>) -> SteerWorkerHandle {
            let (server_io, client_io) = tokio::io::duplex(1024 * 1024);
            let (sr, sw) = tokio::io::split(server_io);
            let (cr, cw) = tokio::io::split(client_io);
            let hello = WorkerHello {
                msg_type: "worker_hello".into(),
                proto: FLEET_PROTO_VERSION,
                token: None,
                id: "w-steer".into(),
                nonce: "nonce-w-steer".into(),
                version: "0.1.0".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
                hostname: "host".into(),
                cwd: "/srv/work".into(),
                tags: vec![],
                permission: "ask".into(),
                allow_outside_workspace: false,
                caps: WorkerCaps {
                    prompt: true,
                    max_tasks: 4,
                    subdir: true,
                    tg_relay: true,
                    probe_subdir: true,
                    confined: true,
                    upload: true,
                    task_steer: true,
                    ..WorkerCaps::default()
                },
                auth_mode: None,
                pubkey: None,
                new_pubkey: None,
                worker_name: None,
            };
            let st = Arc::clone(state);
            tokio::spawn(async move {
                let peer = "127.0.0.1:40099".parse().unwrap();
                let _ = crate::fleet::server::handle_worker(sr, sw, peer, st, hello).await;
            });
            let mut br = tokio::io::BufReader::new(cr);
            let mut line = String::new();
            tokio::io::AsyncBufReadExt::read_line(&mut br, &mut line)
                .await
                .unwrap();
            let (rpc, mut requests, notifications) = crate::rpc::RpcClient::spawn(br, cw);
            let runs = Arc::new(Mutex::new(Vec::new()));
            let steers = Arc::new(Mutex::new(Vec::new()));
            let (finish_tx, _) = tokio::sync::broadcast::channel::<()>(16);
            let steer_outcomes = Arc::new(Mutex::new(std::collections::VecDeque::new()));
            let steer_hold: Arc<Mutex<Option<SteerHold>>> = Arc::new(Mutex::new(None));

            let runs_c = Arc::clone(&runs);
            let steers_c = Arc::clone(&steers);
            let ftx = finish_tx.clone();
            let outcomes_c = Arc::clone(&steer_outcomes);
            let hold_c = Arc::clone(&steer_hold);
            tokio::spawn(async move {
                let _notifications = notifications;
                while let Some(req) = requests.recv().await {
                    if req.method == PROBE_SUBDIR {
                        let p: ProbeSubdirParams = serde_json::from_value(req.params).unwrap();
                        let _ = req
                            .responder
                            .ok(serde_json::to_value(ProbeSubdirResult {
                                req_id: p.req_id,
                                outcome: ProbeOutcome::Ok { is_dir: true },
                            })
                            .unwrap())
                            .await;
                    } else if req.method == "fleet/run_task" {
                        let p: RunTaskParams = serde_json::from_value(req.params).unwrap();
                        let tid = p.task_id.clone();
                        let immediate = p.prompt.contains("idle-immediate");
                        runs_c.lock().unwrap().push(p);
                        let _ = req.responder.ok(json!({})).await;
                        let rpc_c = rpc.clone();
                        let mut rx = ftx.subscribe();
                        tokio::spawn(async move {
                            if !immediate {
                                let _ = rx.recv().await;
                            }
                            let _ = rpc_c
                                .notify(
                                    "fleet/task_done",
                                    json!({ "task_id": tid, "stop_reason": "end_turn" }),
                                )
                                .await;
                        });
                    } else if req.method == METHOD_STEER_TASK {
                        let p: SteerTaskParams = serde_json::from_value(req.params).unwrap();
                        let mode = p.mode;
                        let held = {
                            let mut guard = hold_c.lock().unwrap();
                            if let Some(h) = guard.as_mut()
                                && p.text.contains(&h.match_substr)
                            {
                                Some((h.arrived_tx.take(), h.release_rx.take()))
                            } else {
                                None
                            }
                        };
                        if let Some((arrived_tx, release_rx)) = held {
                            let steers_c_spawn = Arc::clone(&steers_c);
                            tokio::spawn(async move {
                                if let Some(tx) = arrived_tx {
                                    let _ = tx.send(());
                                }
                                let outcome = match release_rx {
                                    Some(rx) => rx.await.unwrap_or(Ok(())),
                                    None => Ok(()),
                                };
                                match outcome {
                                    Ok(()) => {
                                        steers_c_spawn.lock().unwrap().push(p);
                                        let _ = req
                                            .responder
                                            .ok(serde_json::to_value(SteerTaskResult {
                                                message_id: 99,
                                                queue_len: 1,
                                                effective_mode: mode,
                                            })
                                            .unwrap())
                                            .await;
                                    }
                                    Err((code, msg)) => {
                                        let _ = req.responder.err(code, &msg).await;
                                    }
                                }
                            });
                            continue;
                        }
                        let next_outcome = outcomes_c.lock().unwrap().pop_front().unwrap_or(Ok(()));
                        match next_outcome {
                            Ok(()) => {
                                steers_c.lock().unwrap().push(p);
                                let _ = req
                                    .responder
                                    .ok(serde_json::to_value(SteerTaskResult {
                                        message_id: 99,
                                        queue_len: 1,
                                        effective_mode: mode,
                                    })
                                    .unwrap())
                                    .await;
                            }
                            Err((code, msg)) => {
                                let _ = req.responder.err(code, &msg).await;
                            }
                        }
                    } else {
                        let _ = req.responder.ok(json!({})).await;
                    }
                }
            });
            for _ in 0..100 {
                if state.worker("w-steer").is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(state.worker("w-steer").is_some());
            SteerWorkerHandle {
                runs,
                steers,
                finish_tx,
                steer_outcomes,
                steer_hold,
            }
        }

        async fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !ready() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
        }

        async fn setup() -> (
            tempfile::TempDir,
            RecordedCalls,
            Arc<FleetState>,
            Arc<MainAgentHub>,
            Arc<TelegramHub>,
            SteerWorkerHandle,
        ) {
            let (base, calls) = start_recording_mock().await;
            let dir = tempfile::tempdir().unwrap();
            let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
            let main = MainAgentHub::new(
                state.admin_core(),
                AdminAgentConfig {
                    default_backend: BackendPreset::Custom,
                    custom_cmd: Some("false".to_string()),
                    fleet_addr: "127.0.0.1:1".to_string(),
                    fleet_tls: None,
                    ..Default::default()
                },
                MainAgentOptions {
                    root: Some(dir.path().join("main_agent")),
                    ..Default::default()
                },
            )
            .unwrap();
            state.set_main_hub(Arc::clone(&main));
            main.agent().set_busy_for_test(true);

            let worker = connect_steer_worker(&state).await;
            state
                .projects
                .create(
                    ProjectSpec {
                        id: "proj-shared".into(),
                        name: "Shared".into(),
                        worker_id: "w-steer".into(),
                        subdir: "shared".into(),
                        ..ProjectSpec::default()
                    },
                    "test",
                )
                .unwrap();

            let mut cfg = sample_config();
            cfg.enabled = true;
            cfg.mode = TelegramMode::Webhook;
            cfg.webhook_secret = Some("test-webhook-secret-0123456789".to_string());
            cfg.webhook_path_id = Some("test-webhook-path-0123456789".to_string());
            cfg.api_base = base;
            cfg.data_dir = Some(dir.path().to_path_buf());
            cfg.route = crate::telegram::config::TelegramRoute::Main;
            let hub =
                TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None)
                    .unwrap();
            hub.set_bot_identity(999_999, Some("mh_bot".to_string()));
            hub.acl
                .allow_user(
                    &hub.config(),
                    &UserTarget::Id(PERSONAL_USER),
                    UserRole::Viewer,
                    ADMIN,
                    now_unix(),
                )
                .unwrap();
            hub.acl
                .register_chat(
                    &hub.config(),
                    OP_GROUP,
                    "op-grp",
                    ChatCap::Operator,
                    ADMIN,
                    now_unix(),
                )
                .unwrap();
            (dir, calls, state, main, hub, worker)
        }

        fn make_upd(
            id: i64,
            chat_id: i64,
            thread_id: Option<i64>,
            user_id: i64,
            text: &str,
        ) -> Update {
            let chat_type = if chat_id > 0 { "private" } else { "supergroup" };
            let mut msg = json!({
                "message_id": id,
                "chat": { "id": chat_id, "type": chat_type },
                "from": { "id": user_id, "is_bot": false, "first_name": "U" },
                "text": text
            });
            if let Some(tid) = thread_id {
                msg["message_thread_id"] = json!(tid);
            }
            serde_json::from_value(json!({
                "update_id": id,
                "message": msg
            }))
            .unwrap()
        }

        #[tokio::test]
        async fn project_steer_interrupt_idle_fallback_and_audit() {
            let (_dir, _calls, state, main, hub, worker) = setup().await;
            hub.targets
                .set(
                    ADMIN,
                    None,
                    ChatTarget::Project {
                        project_id: "proj-shared".into(),
                    },
                    ADMIN,
                )
                .unwrap();

            // 1. Idle fallback: `/steer idle-immediate` launches a project turn via project_route.
            hub.process_inbound_update(make_upd(1, ADMIN, None, ADMIN, "/steer idle-immediate"))
                .await;
            wait_for("idle project run", || {
                worker.runs.lock().unwrap().len() == 1
            })
            .await;
            wait_for("idle task cleared", || {
                hub.active_project_task((ADMIN, None)).is_none()
            })
            .await;

            // 2. Running task: `/steer` and `/steer!` deliver METHOD_STEER_TASK and audit redaction.
            hub.process_inbound_update(make_upd(2, ADMIN, None, ADMIN, "long running turn"))
                .await;
            wait_for("running project task", || {
                hub.active_project_task((ADMIN, None)).is_some()
            })
            .await;

            let secret = "mht_deadbeefcafe0123456789abcd";
            hub.process_inbound_update(make_upd(
                3,
                ADMIN,
                None,
                ADMIN,
                &format!("/steer check logs token={secret}"),
            ))
            .await;
            hub.process_inbound_update(make_upd(4, ADMIN, None, ADMIN, "/steer! pivot now"))
                .await;

            let steers = worker.steers.lock().unwrap().clone();
            assert_eq!(steers.len(), 2);
            assert_eq!(steers[0].mode, FleetSteerMode::Steer);
            assert_eq!(steers[1].mode, FleetSteerMode::Interrupt);
            assert_eq!(
                steers[0].task_id,
                hub.active_project_task((ADMIN, None)).unwrap().task_id
            );

            let audits = state.audit.recent(&AuditQuery {
                action_prefix: Some("tg.project.steer".into()),
                limit: 10,
                ..Default::default()
            });
            assert_eq!(audits.len(), 2);
            let p0 = audits.iter().find(|a| a.detail["mode"] == "steer").unwrap();
            let preview = p0.detail["preview"].as_str().unwrap();
            assert!(!preview.contains(secret), "{preview}");
            assert!(preview.contains("[REDACTED]"), "{preview}");
            assert_eq!(p0.detail["cross_holder"], false);

            assert!(
                main.queue_list().is_empty(),
                "MainAgent must stay untouched"
            );

            let _ = worker.finish_tx.send(());
            wait_for("task cleanup", || {
                hub.active_project_task((ADMIN, None)).is_none()
            })
            .await;
            main.agent().set_busy_for_test(false);
            hub.shutdown().await;
        }

        #[tokio::test]
        async fn project_steer_rejects_notify_chat_group_operator_and_non_admin_cross_holder() {
            let (_dir, calls, state, main, hub, worker) = setup().await;

            // Start an active task on proj-shared held by ADMIN DM.
            hub.targets
                .set(
                    ADMIN,
                    None,
                    ChatTarget::Project {
                        project_id: "proj-shared".into(),
                    },
                    ADMIN,
                )
                .unwrap();
            hub.process_inbound_update(make_upd(10, ADMIN, None, ADMIN, "holder turn"))
                .await;
            wait_for("holder task", || {
                hub.active_project_task((ADMIN, None)).is_some()
            })
            .await;

            // 1. Notify chat cannot steer or interrupt (even via direct authorized dispatch).
            let notify_principal = TgPrincipal {
                user_id: ADMIN,
                user_name: "alice".into(),
                chat_id: NOTIFY_GROUP,
                thread_id: None,
                level: AdminLevel::Admin,
                toolset: harness_core::tools::Toolset::All,
                static_admin: false,
            };
            for (id, cmd) in [(11, "/steer hijack"), (12, "/steer! hijack")] {
                let upd = make_upd(id, NOTIFY_GROUP, None, ADMIN, cmd);
                handle_authorized_update(&hub, upd, notify_principal.clone()).await;
            }
            assert!(worker.steers.lock().unwrap().is_empty());
            assert!(main.queue_list().is_empty());

            // 2. Personal user (non-Admin, non-static_admin) in OP_GROUP targeting proj-shared
            //    cannot reach or steer proj-shared.
            hub.targets
                .set(
                    OP_GROUP,
                    None,
                    ChatTarget::Project {
                        project_id: "proj-shared".into(),
                    },
                    ADMIN,
                )
                .unwrap();
            let personal_group_principal = TgPrincipal {
                user_id: PERSONAL_USER,
                user_name: "u7001".into(),
                chat_id: OP_GROUP,
                thread_id: None,
                level: AdminLevel::Viewer,
                toolset: harness_core::tools::Toolset::ReadOnly,
                static_admin: false,
            };
            handle_authorized_update(
                &hub,
                make_upd(13, OP_GROUP, None, PERSONAL_USER, "/steer hijack"),
                personal_group_principal,
            )
            .await;
            assert!(worker.steers.lock().unwrap().is_empty());
            assert!(main.queue_list().is_empty());

            // 3. Static admin in OP_GROUP resolves with level=Operator (non-Admin) and cannot
            //    cross-steer ADMIN DM's active gate on proj-shared.
            hub.process_inbound_update(make_upd(14, OP_GROUP, None, ADMIN, "/steer cross-hijack"))
                .await;
            assert!(worker.steers.lock().unwrap().is_empty());
            assert!(
                calls.lock().unwrap().iter().any(|(m, body)| {
                    m == "sendMessage"
                        && body["chat_id"] == OP_GROUP
                        && body["text"]
                            .as_str()
                            .is_some_and(|t| t.contains("Admin yetkisi gerekir"))
                }),
                "non-Admin cross-holder steer in Operator group must be rejected clearly"
            );
            let denied = state.audit.recent(&AuditQuery {
                action_prefix: Some("tg.denied".into()),
                limit: 10,
                ..Default::default()
            });
            assert!(
                denied.iter().any(|a| a.detail["chat_id"] == OP_GROUP),
                "{denied:?}"
            );

            // 4. Cross-holder AdminLevel::Admin in ADMIN_GROUP (thread 42) CAN steer and is audited.
            hub.targets
                .set(
                    ADMIN_GROUP,
                    Some(42),
                    ChatTarget::Project {
                        project_id: "proj-shared".into(),
                    },
                    ADMIN,
                )
                .unwrap();
            let adm_group_principal = TgPrincipal {
                user_id: ADMIN,
                user_name: "alice".into(),
                chat_id: ADMIN_GROUP,
                thread_id: Some(42),
                level: AdminLevel::Admin,
                toolset: harness_core::tools::Toolset::All,
                static_admin: true,
            };
            handle_authorized_update(
                &hub,
                make_upd(15, ADMIN_GROUP, Some(42), ADMIN, "/steer admin cross steer"),
                adm_group_principal,
            )
            .await;
            let steers = worker.steers.lock().unwrap().clone();
            assert_eq!(steers.len(), 1);
            assert_eq!(steers[0].text, "admin cross steer");
            let audits = state.audit.recent(&AuditQuery {
                action_prefix: Some("tg.project.steer".into()),
                limit: 10,
                ..Default::default()
            });
            assert_eq!(audits.len(), 1);
            assert_eq!(audits[0].detail["cross_holder"], true);

            let _ = worker.finish_tx.send(());
            wait_for("task cleanup", || {
                hub.active_project_task((ADMIN, None)).is_none()
            })
            .await;
            main.agent().set_busy_for_test(false);
            hub.shutdown().await;
        }

        #[tokio::test]
        async fn personal_workspace_steer_ignores_chat_targets_and_steers_own_task() {
            let (_dir, _calls, state, main, hub, worker) = setup().await;
            // Even if chat targets point to `proj-shared`, personal user MUST ignore it.
            hub.targets
                .set(
                    PERSONAL_USER,
                    None,
                    ChatTarget::Project {
                        project_id: "proj-shared".into(),
                    },
                    ADMIN,
                )
                .unwrap();

            hub.process_inbound_update(make_upd(
                20,
                PERSONAL_USER,
                None,
                PERSONAL_USER,
                "personal running task",
            ))
            .await;
            let personal_key = (PERSONAL_USER, Some(-PERSONAL_USER));
            wait_for("personal project task", || {
                hub.active_project_task(personal_key).is_some()
            })
            .await;
            let active = hub.active_project_task(personal_key).unwrap();
            assert_eq!(active.project_id, "u7001");

            hub.process_inbound_update(make_upd(
                21,
                PERSONAL_USER,
                None,
                PERSONAL_USER,
                "/steer personal note",
            ))
            .await;
            hub.process_inbound_update(make_upd(
                22,
                PERSONAL_USER,
                None,
                PERSONAL_USER,
                "/steer! personal pivot",
            ))
            .await;

            let steers = worker.steers.lock().unwrap().clone();
            assert_eq!(steers.len(), 2);
            assert_eq!(steers[0].task_id, active.task_id);
            assert_eq!(steers[0].mode, FleetSteerMode::Steer);
            assert_eq!(steers[1].task_id, active.task_id);
            assert_eq!(steers[1].mode, FleetSteerMode::Interrupt);
            assert!(main.queue_list().is_empty());

            let audits = state.audit.recent(&AuditQuery {
                action_prefix: Some("tg.project.steer".into()),
                limit: 10,
                ..Default::default()
            });
            assert_eq!(audits.len(), 2);
            assert!(
                audits
                    .iter()
                    .all(|a| a.detail["project_id"] == "u7001" && a.detail["cross_holder"] == false)
            );

            let _ = worker.finish_tx.send(());
            wait_for("personal cleanup", || {
                hub.active_project_task(personal_key).is_none()
            })
            .await;
            main.agent().set_busy_for_test(false);
            hub.shutdown().await;
        }

        fn make_doc_upd(
            id: i64,
            chat_id: i64,
            thread_id: Option<i64>,
            user_id: i64,
            file_id: &str,
            name: &str,
            caption: Option<&str>,
        ) -> Update {
            let chat_type = if chat_id > 0 { "private" } else { "supergroup" };
            let mut msg = json!({
                "message_id": id,
                "chat": { "id": chat_id, "type": chat_type },
                "from": { "id": user_id, "is_bot": false, "first_name": "U" },
            });
            if let Some(tid) = thread_id {
                msg["message_thread_id"] = json!(tid);
            }
            let extra = doc(file_id, name, None, caption);
            msg.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value(json!({ "update_id": id, "message": msg })).unwrap()
        }

        #[tokio::test]
        async fn project_empty_steer_handles_empty_queue_and_attachment_only_queue() {
            let (_dir, calls, state, main, hub, worker) = setup().await;
            hub.albums
                .set_timing_for_test(Duration::from_secs(600), Duration::from_secs(600));
            hub.targets
                .set(
                    ADMIN,
                    None,
                    ChatTarget::Project {
                        project_id: "proj-shared".into(),
                    },
                    ADMIN,
                )
                .unwrap();

            // 1. Idle project with empty queue -> Turkish empty reply, no runs or steers.
            hub.process_inbound_update(make_upd(100, ADMIN, None, ADMIN, "/steer"))
                .await;
            assert_eq!(album_sent(&calls, "Kuyrukta bekleyen mesaj yok."), 1);
            assert!(worker.runs.lock().unwrap().is_empty());
            assert!(worker.steers.lock().unwrap().is_empty());

            // 2. Running task with empty queue -> Turkish empty reply.
            hub.process_inbound_update(make_upd(101, ADMIN, None, ADMIN, "turn one"))
                .await;
            wait_for("running turn", || {
                hub.active_project_task((ADMIN, None)).is_some()
            })
            .await;
            hub.process_inbound_update(make_upd(102, ADMIN, None, ADMIN, "/steer"))
                .await;
            assert_eq!(album_sent(&calls, "Kuyrukta bekleyen mesaj yok."), 2);
            assert!(worker.steers.lock().unwrap().is_empty());
            assert!(
                state
                    .audit
                    .recent(&AuditQuery {
                        action_prefix: Some("tg.project.steer".into()),
                        limit: 10,
                        ..Default::default()
                    })
                    .is_empty()
            );

            // 3. Queue with only a media message stays queued and reports 0 pushed, 1 stayed.
            hub.process_inbound_update(make_doc_upd(
                103,
                ADMIN,
                None,
                ADMIN,
                "dl-only",
                "only.txt",
                Some("only media"),
            ))
            .await;
            assert_eq!(crate::telegram::album::flush_all_for_test(&hub), 1);
            wait_for("media queued notice", || {
                album_sent(&calls, "sıraya alındı") == 1
            })
            .await;

            hub.process_inbound_update(make_upd(104, ADMIN, None, ADMIN, "/steer"))
                .await;
            assert_eq!(album_sent(&calls, "0 mesaj"), 1);
            assert_eq!(album_sent(&calls, "ekli 1 mesaj"), 1);
            assert!(worker.steers.lock().unwrap().is_empty());

            let _ = worker.finish_tx.send(());
            wait_for("media follow-up turn", || {
                worker.runs.lock().unwrap().len() == 2
            })
            .await;
            assert!(worker.runs.lock().unwrap()[1].prompt.contains("only media"));
            let _ = worker.finish_tx.send(());
            wait_for("cleanup", || {
                hub.active_project_task((ADMIN, None)).is_none()
            })
            .await;

            main.agent().set_busy_for_test(false);
            hub.shutdown().await;
        }

        #[tokio::test]
        async fn project_empty_steer_promotes_text_in_order_keeps_media_and_avoids_empty_turn() {
            let (_dir, calls, state, main, hub, worker) = setup().await;
            hub.albums
                .set_timing_for_test(Duration::from_secs(600), Duration::from_secs(600));
            hub.targets
                .set(
                    ADMIN,
                    None,
                    ChatTarget::Project {
                        project_id: "proj-shared".into(),
                    },
                    ADMIN,
                )
                .unwrap();

            // Part A: text-only queue becomes empty -> waiting task ends cleanly with no empty turn.
            hub.process_inbound_update(make_upd(201, ADMIN, None, ADMIN, "turn A"))
                .await;
            wait_for("turn A active", || {
                hub.active_project_task((ADMIN, None)).is_some()
            })
            .await;
            hub.process_inbound_update(make_upd(202, ADMIN, None, ADMIN, "first queued text"))
                .await;
            wait_for("q1 notice", || album_sent(&calls, "sıraya alındı") == 1).await;
            hub.process_inbound_update(make_upd(203, ADMIN, None, ADMIN, "second queued text"))
                .await;
            wait_for("q2 notice", || album_sent(&calls, "sıraya alındı") == 2).await;

            hub.process_inbound_update(make_upd(204, ADMIN, None, ADMIN, "/steer"))
                .await;
            let steers: Vec<String> = worker
                .steers
                .lock()
                .unwrap()
                .iter()
                .map(|s| s.text.clone())
                .collect();
            assert_eq!(steers, vec!["first queued text", "second queued text"]);
            assert_eq!(album_sent(&calls, "2 mesaj"), 1);

            let audits = state.audit.recent(&AuditQuery {
                action_prefix: Some("tg.project.steer".into()),
                limit: 10,
                ..Default::default()
            });
            assert_eq!(audits.len(), 2);

            let _ = worker.finish_tx.send(());
            wait_for("turn A ended", || {
                hub.active_project_task((ADMIN, None)).is_none()
            })
            .await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_eq!(
                worker.runs.lock().unwrap().len(),
                1,
                "waiting task must end cleanly without starting an empty turn"
            );

            // Part B: mixed text + media -> text steered in order, media runs once on follow-up turn.
            worker.steers.lock().unwrap().clear();
            hub.process_inbound_update(make_upd(205, ADMIN, None, ADMIN, "turn B"))
                .await;
            wait_for("turn B active", || {
                hub.active_project_task((ADMIN, None)).is_some()
            })
            .await;

            hub.process_inbound_update(make_upd(206, ADMIN, None, ADMIN, "alpha steer"))
                .await;
            wait_for("alpha queued", || album_sent(&calls, "sıraya alındı") == 3).await;
            hub.process_inbound_update(make_doc_upd(
                207,
                ADMIN,
                None,
                ADMIN,
                "dl-mix",
                "mix.txt",
                Some("doc stays queued"),
            ))
            .await;
            assert_eq!(crate::telegram::album::flush_all_for_test(&hub), 1);
            wait_for("doc queued", || album_sent(&calls, "sıraya alındı") == 4).await;
            hub.process_inbound_update(make_upd(208, ADMIN, None, ADMIN, "beta steer"))
                .await;
            wait_for("beta queued", || album_sent(&calls, "sıraya alındı") == 5).await;

            hub.process_inbound_update(make_upd(209, ADMIN, None, ADMIN, "/steer"))
                .await;
            let steers: Vec<String> = worker
                .steers
                .lock()
                .unwrap()
                .iter()
                .map(|s| s.text.clone())
                .collect();
            assert_eq!(steers, vec!["alpha steer", "beta steer"]);
            assert_eq!(album_sent(&calls, "2 mesaj"), 2);
            assert_eq!(album_sent(&calls, "ekli 1 mesaj"), 1);

            let _ = worker.finish_tx.send(());
            wait_for("media follow-up turn", || {
                worker.runs.lock().unwrap().len() == 3
            })
            .await;
            let followup = &worker.runs.lock().unwrap()[2].prompt;
            assert!(followup.contains("doc stays queued"), "{followup}");
            assert!(!followup.contains("alpha steer"), "{followup}");
            assert!(!followup.contains("beta steer"), "{followup}");

            let _ = worker.finish_tx.send(());
            wait_for("cleanup", || {
                hub.active_project_task((ADMIN, None)).is_none()
            })
            .await;
            main.agent().set_busy_for_test(false);
            hub.shutdown().await;
        }

        #[tokio::test]
        async fn project_empty_steer_failure_and_turn_end_race_preserves_order_without_double_delivery()
         {
            let (_dir, calls, _state, main, hub, worker) = setup().await;
            hub.albums
                .set_timing_for_test(Duration::from_secs(600), Duration::from_secs(600));
            hub.targets
                .set(
                    ADMIN,
                    None,
                    ChatTarget::Project {
                        project_id: "proj-shared".into(),
                    },
                    ADMIN,
                )
                .unwrap();

            hub.process_inbound_update(make_upd(301, ADMIN, None, ADMIN, "long turn"))
                .await;
            wait_for("long turn active", || {
                hub.active_project_task((ADMIN, None)).is_some()
            })
            .await;

            hub.process_inbound_update(make_upd(302, ADMIN, None, ADMIN, "m1 delivered"))
                .await;
            wait_for("m1 queued", || album_sent(&calls, "sıraya alındı") == 1).await;
            hub.process_inbound_update(make_doc_upd(
                303,
                ADMIN,
                None,
                ADMIN,
                "dl-race",
                "race.txt",
                Some("m2 media"),
            ))
            .await;
            assert_eq!(crate::telegram::album::flush_all_for_test(&hub), 1);
            wait_for("m2 queued", || album_sent(&calls, "sıraya alındı") == 2).await;
            hub.process_inbound_update(make_upd(304, ADMIN, None, ADMIN, "m3 hold-me"))
                .await;
            wait_for("m3 queued", || album_sent(&calls, "sıraya alındı") == 3).await;
            hub.process_inbound_update(make_upd(305, ADMIN, None, ADMIN, "m4 trailing"))
                .await;
            wait_for("m4 queued", || album_sent(&calls, "sıraya alındı") == 4).await;

            // 1. Immediate RPC failure on first steer returns all text items in original order.
            worker
                .steer_outcomes
                .lock()
                .unwrap()
                .push_back(Err((-32000, "transient steer error".to_string())));
            hub.process_inbound_update(make_upd(306, ADMIN, None, ADMIN, "/steer"))
                .await;
            assert!(worker.steers.lock().unwrap().is_empty());
            assert_eq!(album_sent(&calls, "0 mesaj iletildi"), 1);

            // 2. Partial delivery + turn-end race: m1 succeeds, m3 is held while T1 finishes,
            //    waiter hits take_queued, then m3 fails and [m3, m4] return around m2 in order.
            let (arrived_tx, arrived_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            *worker.steer_hold.lock().unwrap() = Some(SteerHold {
                match_substr: "m3 hold-me".to_string(),
                arrived_tx: Some(arrived_tx),
                release_rx: Some(release_rx),
            });

            let hub_c = Arc::clone(&hub);
            let steer_task = tokio::spawn(async move {
                hub_c
                    .process_inbound_update(make_upd(307, ADMIN, None, ADMIN, "/steer"))
                    .await;
            });

            arrived_rx.await.unwrap();
            assert_eq!(
                worker
                    .steers
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<Vec<_>>(),
                vec!["m1 delivered"]
            );

            // End T1 at the exact moment m3 steer is in flight so waiter acquires gate & calls take_queued.
            let _ = worker.finish_tx.send(());
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_eq!(
                worker.runs.lock().unwrap().len(),
                1,
                "waiter must wait for in-flight steer before consuming queue"
            );

            // Fail m3 steer -> m3 and m4 return to the queue around m2 in exact original order.
            let _ = release_tx.send(Err((-32000, "task already finished".to_string())));
            steer_task.await.unwrap();

            wait_for("follow-up turn runs returned items", || {
                worker.runs.lock().unwrap().len() == 2
            })
            .await;
            let followup = worker.runs.lock().unwrap()[1].prompt.clone();
            assert!(
                !followup.contains("m1 delivered"),
                "delivered steer must not be delivered twice: {followup}"
            );
            let p2 = followup.find("m2 media").expect("m2 media missing");
            let p3 = followup.find("m3 hold-me").expect("m3 hold-me missing");
            let p4 = followup.find("m4 trailing").expect("m4 trailing missing");
            assert!(p2 < p3 && p3 < p4, "order broken: {followup}");
            assert_eq!(album_sent(&calls, "2 mesaj iletilemedi"), 1);

            let _ = worker.finish_tx.send(());
            wait_for("cleanup", || {
                hub.active_project_task((ADMIN, None)).is_none()
            })
            .await;
            main.agent().set_busy_for_test(false);
            hub.shutdown().await;
        }

        #[tokio::test]
        async fn personal_empty_steer_scopes_to_own_project_and_cross_chat_cannot_steal_queue() {
            let (_dir, calls, state, main, hub, worker) = setup().await;
            hub.albums
                .set_timing_for_test(Duration::from_secs(600), Duration::from_secs(600));

            // 1. Personal user queues text1, doc, text2 on own confined project `u7001`.
            hub.process_inbound_update(make_upd(
                401,
                PERSONAL_USER,
                None,
                PERSONAL_USER,
                "personal running",
            ))
            .await;
            let personal_key = (PERSONAL_USER, Some(-PERSONAL_USER));
            wait_for("personal task active", || {
                hub.active_project_task(personal_key).is_some()
            })
            .await;

            hub.process_inbound_update(make_upd(402, PERSONAL_USER, None, PERSONAL_USER, "p1"))
                .await;
            wait_for("p1 queued", || album_sent(&calls, "sıraya alındı") == 1).await;
            hub.process_inbound_update(make_doc_upd(
                403,
                PERSONAL_USER,
                None,
                PERSONAL_USER,
                "dl-pers",
                "p2.txt",
                Some("p2 media"),
            ))
            .await;
            assert_eq!(crate::telegram::album::flush_all_for_test(&hub), 1);
            wait_for("p2 queued", || album_sent(&calls, "sıraya alındı") == 2).await;
            hub.process_inbound_update(make_upd(404, PERSONAL_USER, None, PERSONAL_USER, "p3"))
                .await;
            wait_for("p3 queued", || album_sent(&calls, "sıraya alındı") == 3).await;

            hub.process_inbound_update(make_upd(405, PERSONAL_USER, None, PERSONAL_USER, "/steer"))
                .await;
            assert_eq!(
                worker
                    .steers
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<Vec<_>>(),
                vec!["p1", "p3"]
            );
            assert!(main.queue_list().is_empty());

            let _ = worker.finish_tx.send(());
            wait_for("personal media turn", || {
                worker.runs.lock().unwrap().len() == 2
            })
            .await;
            assert!(worker.runs.lock().unwrap()[1].prompt.contains("p2 media"));
            let _ = worker.finish_tx.send(());
            wait_for("personal cleanup", || {
                hub.active_project_task(personal_key).is_none()
            })
            .await;

            // 2. Cross-chat Admin / non-Admin cannot steal caller's queue on proj-shared.
            worker.steers.lock().unwrap().clear();
            hub.targets
                .set(
                    ADMIN,
                    None,
                    ChatTarget::Project {
                        project_id: "proj-shared".into(),
                    },
                    ADMIN,
                )
                .unwrap();
            hub.process_inbound_update(make_upd(410, ADMIN, None, ADMIN, "shared running"))
                .await;
            wait_for("shared active", || {
                hub.active_project_task((ADMIN, None)).is_some()
            })
            .await;
            hub.process_inbound_update(make_upd(411, ADMIN, None, ADMIN, "dm-only queued"))
                .await;
            wait_for("dm queued", || album_sent(&calls, "sıraya alındı") == 4).await;

            hub.targets
                .set(
                    ADMIN_GROUP,
                    Some(42),
                    ChatTarget::Project {
                        project_id: "proj-shared".into(),
                    },
                    ADMIN,
                )
                .unwrap();
            let adm_group_principal = TgPrincipal {
                user_id: ADMIN,
                user_name: "alice".into(),
                chat_id: ADMIN_GROUP,
                thread_id: Some(42),
                level: AdminLevel::Admin,
                toolset: harness_core::tools::Toolset::All,
                static_admin: true,
            };
            handle_authorized_update(
                &hub,
                make_upd(412, ADMIN_GROUP, Some(42), ADMIN, "/steer"),
                adm_group_principal,
            )
            .await;
            assert!(worker.steers.lock().unwrap().is_empty());
            assert_eq!(album_sent(&calls, "Kuyrukta bekleyen mesaj yok."), 1);

            hub.targets
                .set(
                    OP_GROUP,
                    None,
                    ChatTarget::Project {
                        project_id: "proj-shared".into(),
                    },
                    ADMIN,
                )
                .unwrap();
            hub.process_inbound_update(make_upd(413, OP_GROUP, None, ADMIN, "/steer"))
                .await;
            assert!(worker.steers.lock().unwrap().is_empty());
            let denied = state.audit.recent(&AuditQuery {
                action_prefix: Some("tg.denied".into()),
                limit: 10,
                ..Default::default()
            });
            assert!(denied.iter().any(|a| a.detail["chat_id"] == OP_GROUP));

            let _ = worker.finish_tx.send(());
            wait_for("dm queued still runs", || {
                worker.runs.lock().unwrap().len() == 4
            })
            .await;
            assert!(
                worker.runs.lock().unwrap()[3]
                    .prompt
                    .contains("dm-only queued")
            );
            let _ = worker.finish_tx.send(());
            wait_for("shared cleanup", || {
                hub.active_project_task((ADMIN, None)).is_none()
            })
            .await;

            main.agent().set_busy_for_test(false);
            hub.shutdown().await;
        }
    }
}
