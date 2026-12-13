//! End-to-end integration tests for the Telegram Bot API bridge using a localhost mock
//! Telegram HTTP server and live Admin HTTP server.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use server::admin::agent::{AdminAgent, AdminAgentConfig};
use server::admin::api::{AdminServerConfig, serve_admin_with_listener};
use server::admin::recording::ShellRecording;
use server::config::BackendPreset;
use server::fleet::audit::AuditQuery;
use server::fleet::events::FleetEvent;
use server::fleet::proto::{FleetServerConfig, WorkerCaps, WorkerInfo};
use server::fleet::server::FleetState;
use server::fleet::tokens::{AdminLevel, CreateTokenOpts, Role};
use server::telegram::config::{
    ChatRole, TelegramChatRule, TelegramConfig, TelegramMode, TelegramUserRule, TokenSource,
};
use server::telegram::{Target, TelegramHub};

const FAKE_TOKEN: &str = "123456789:AAMockIntegrationTestToken000111222";
const ADMIN_TOKEN: &str = "adm_test_secret_token_for_telegram_e2e_123456";

#[derive(Debug, Clone)]
struct RecordedCall {
    method: String,
    query: String,
    body: Value,
}

#[derive(Default)]
struct MockState {
    calls: Vec<RecordedCall>,
    get_updates_queue: VecDeque<(u16, Value)>,
    next_send_status: VecDeque<(u16, Value)>,
    next_msg_id: i64,
}

struct MockTelegram {
    base_url: String,
    state: Arc<Mutex<MockState>>,
    task: tokio::task::JoinHandle<()>,
}

impl MockTelegram {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(MockState {
            next_msg_id: 1000,
            ..Default::default()
        }));
        let st = Arc::clone(&state);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let st_conn = Arc::clone(&st);
                tokio::spawn(async move {
                    let Some((method_name, query, body_bytes)) = read_mock_http(&mut stream).await
                    else {
                        return;
                    };
                    let body_json: Value =
                        serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                    let (status, resp_json) = {
                        let mut guard = st_conn.lock().unwrap();
                        guard.calls.push(RecordedCall {
                            method: method_name.clone(),
                            query,
                            body: body_json.clone(),
                        });
                        match method_name.as_str() {
                            "getMe" => (
                                200,
                                json!({
                                    "ok": true,
                                    "result": {
                                        "id": 999001,
                                        "is_bot": true,
                                        "first_name": "MHBot",
                                        "username": "mh_test_bot"
                                    }
                                }),
                            ),
                            "getUpdates" => guard
                                .get_updates_queue
                                .pop_front()
                                .unwrap_or((200, json!({ "ok": true, "result": [] }))),
                            "sendMessage" => {
                                if let Some(forced) = guard.next_send_status.pop_front() {
                                    forced
                                } else {
                                    guard.next_msg_id += 1;
                                    let mid = guard.next_msg_id;
                                    let cid = body_json
                                        .get("chat_id")
                                        .and_then(Value::as_i64)
                                        .unwrap_or(1111);
                                    (
                                        200,
                                        json!({
                                            "ok": true,
                                            "result": {
                                                "message_id": mid,
                                                "chat": { "id": cid, "type": if cid > 0 { "private" } else { "supergroup" } },
                                                "text": body_json.get("text").cloned().unwrap_or(Value::Null)
                                            }
                                        }),
                                    )
                                }
                            }
                            "editMessageText"
                            | "answerCallbackQuery"
                            | "sendChatAction"
                            | "deleteWebhook" => (200, json!({ "ok": true, "result": true })),
                            "sendDocument" => {
                                guard.next_msg_id += 1;
                                let mid = guard.next_msg_id;
                                (
                                    200,
                                    json!({
                                        "ok": true,
                                        "result": {
                                            "message_id": mid,
                                            "chat": { "id": 1111, "type": "private" }
                                        }
                                    }),
                                )
                            }
                            _ => (
                                404,
                                json!({ "ok": false, "error_code": 404, "description": "unknown method" }),
                            ),
                        }
                    };
                    let payload = resp_json.to_string();
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            state,
            task,
        }
    }

    fn push_updates(&self, status: u16, body: Value) {
        self.state
            .lock()
            .unwrap()
            .get_updates_queue
            .push_back((status, body));
    }

    fn push_send_override(&self, status: u16, body: Value) {
        self.state
            .lock()
            .unwrap()
            .next_send_status
            .push_back((status, body));
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.state.lock().unwrap().calls.clone()
    }
}

impl Drop for MockTelegram {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_mock_http(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end;
    loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            head_end = pos + 4;
            break;
        }
    }
    let head_str = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let first_line = head_str.lines().next()?;
    let target = first_line.split_whitespace().nth(1)?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let method_name = path.rsplit('/').next().unwrap_or("").to_string();

    let content_len: usize = head_str
        .lines()
        .skip(1)
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0);

    while buf.len() - head_end < content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = buf[head_end..head_end + content_len.min(buf.len() - head_end)].to_vec();
    Some((method_name, query.to_string(), body))
}

async fn raw_http(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: {}\r\nConnection: close\r\n",
        addr.port(),
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]);
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let json_body: Value = serde_json::from_slice(&raw[split + 4..]).unwrap_or(Value::Null);
    (status, json_body)
}

fn test_agent_cfg() -> AdminAgentConfig {
    AdminAgentConfig {
        default_backend: BackendPreset::Custom,
        custom_cmd: Some("cat".to_string()),
        fleet_addr: "127.0.0.1:1".to_string(),
        fleet_tls: None,
        autoapprove: false,
        ..AdminAgentConfig::default()
    }
}

fn test_tg_config(
    api_base: &str,
    data_dir: Option<std::path::PathBuf>,
    mode: TelegramMode,
) -> TelegramConfig {
    TelegramConfig {
        enabled: true,
        mode,
        bot_token: Some(FAKE_TOKEN.to_string()),
        token_source: TokenSource::Env,
        webhook_secret: Some("wh_secret_very_strong_1234567890".to_string()),
        webhook_path_id: Some("path_random_abc123".to_string()),
        api_base: api_base.to_string(),
        users: vec![TelegramUserRule {
            id: 1111,
            name: "alice".to_string(),
        }],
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
                id: -100555,
                thread_id: None,
                role: ChatRole::Notify,
                users: vec![],
                events: vec![],
                approvals: false,
            },
        ],
        max_sessions: 2,
        approval_ttl_secs: 120,
        approval_delete_after_secs: 10,
        data_dir,
        poll_timeout_secs: 1,
        coalesce_window_secs: 60,
        route: Default::default(),
        media_reader: Default::default(),
    }
}

async fn wait_for(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    cond()
}

#[tokio::test]
async fn poller_409_429_crash_replay_and_commands_e2e() {
    let mock = MockTelegram::start().await;
    let dir = tempfile::tempdir().unwrap();

    // Script:
    // 1. 409 Conflict (poller must back off and NEVER auto-call deleteWebhook)
    mock.push_updates(
        409,
        json!({ "ok": false, "error_code": 409, "description": "Conflict: terminated by other getUpdates" }),
    );
    // 2. Batch with /status (authorized), /token (authorized), and unknown user (denied)
    mock.push_updates(
        200,
        json!({
            "ok": true,
            "result": [
                {
                    "update_id": 100,
                    "message": {
                        "message_id": 1,
                        "chat": { "id": 1111, "type": "private" },
                        "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
                        "text": "/status"
                    }
                },
                {
                    "update_id": 101,
                    "message": {
                        "message_id": 2,
                        "chat": { "id": 1111, "type": "private" },
                        "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
                        "text": "/token"
                    }
                },
                {
                    "update_id": 102,
                    "message": {
                        "message_id": 3,
                        "chat": { "id": 9999, "type": "private" },
                        "from": { "id": 9999, "is_bot": false, "first_name": "Mallory" },
                        "text": "/status"
                    }
                }
            ]
        }),
    );

    // Force first sendMessage to return 429 retry_after=1 to verify retry + backoff!
    mock.push_send_override(
        429,
        json!({
            "ok": false,
            "error_code": 429,
            "description": "Too Many Requests",
            "parameters": { "retry_after": 1 }
        }),
    );

    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let cfg = test_tg_config(
        &mock.base_url,
        Some(dir.path().to_path_buf()),
        TelegramMode::Poll,
    );
    let hub = TelegramHub::spawn(cfg.clone(), core.clone(), test_agent_cfg(), None).unwrap();

    // Wait for /status and /token replies to be sent (after 2s 409 backoff + 1s 429 retry).
    let ok = wait_for(Duration::from_secs(8), || {
        let calls = mock.calls();
        let sends: Vec<_> = calls.iter().filter(|c| c.method == "sendMessage").collect();
        sends.iter().any(|c| {
            c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("Fleet Status"))
        }) && sends.iter().any(|c| {
            c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("Use the Web UI."))
        })
    })
    .await;
    assert!(
        ok,
        "expected /status and /token responses, calls={:?}",
        mock.calls()
    );

    // Never auto-calls deleteWebhook on 409!
    assert!(
        !mock.calls().iter().any(|c| c.method == "deleteWebhook"),
        "poller must never auto-call deleteWebhook"
    );

    let metrics = hub.metrics_snapshot();
    assert!(metrics.conflicts_409 >= 1);
    assert!(metrics.rate_limits_429 >= 1);
    assert_eq!(metrics.updates_denied, 1);

    // Verify Mallory was NEVER replied to and was audited.
    assert!(
        !mock
            .calls()
            .iter()
            .any(|c| c.method == "sendMessage" && c.body["chat_id"] == json!(9999))
    );
    let denied = core.audit.recent(&AuditQuery {
        limit: 20,
        action_prefix: Some("tg.denied".to_string()),
        ..Default::default()
    });
    assert_eq!(denied.len(), 1);

    hub.shutdown().await;

    // Crash replay test: restart TelegramHub against same data_dir, replay update_id=101 -> must be ignored!
    let send_count_before = mock
        .calls()
        .iter()
        .filter(|c| c.method == "sendMessage")
        .count();
    mock.push_updates(
        200,
        json!({
            "ok": true,
            "result": [{
                "update_id": 101,
                "message": {
                    "message_id": 2,
                    "chat": { "id": 1111, "type": "private" },
                    "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
                    "text": "/token"
                }
            }]
        }),
    );
    let hub2 = TelegramHub::spawn(cfg, core.clone(), test_agent_cfg(), None).unwrap();
    // Wait until a getUpdates with offset=103 is observed.
    let saw_offset = wait_for(Duration::from_secs(3), || {
        mock.calls()
            .iter()
            .any(|c| c.method == "getUpdates" && c.query.contains("offset=103"))
    })
    .await;
    assert!(saw_offset, "expected resumed offset=103");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let send_count_after = mock
        .calls()
        .iter()
        .filter(|c| c.method == "sendMessage")
        .count();
    assert_eq!(
        send_count_before, send_count_after,
        "replayed update_id=101 must not trigger duplicate send"
    );
    hub2.shutdown().await;
}

#[tokio::test]
async fn web_ui_approval_race_sync_and_ask_human_roundtrip() {
    let mock = MockTelegram::start().await;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let cfg = test_tg_config(&mock.base_url, None, TelegramMode::Webhook);
    let hub = TelegramHub::spawn(cfg, core.clone(), test_agent_cfg(), None).unwrap();
    core.set_telegram_hub(Some(Arc::clone(&hub)));

    // Record a pending worker and emit EnrollmentPending.
    let info = WorkerInfo {
        id: "w-race".to_string(),
        nonce: "n-race".to_string(),
        hostname: "race-host".to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        version: "0.1.0".to_string(),
        cwd: "/tmp".to_string(),
        tags: vec!["prod".to_string()],
        permission: "auto-read".to_string(),
        allow_outside_workspace: false,
        caps: WorkerCaps::default(),
        peer: "10.0.0.5:12345".to_string(),
    };
    state.inventory.record_pending(&info, 100).unwrap();
    core.emit_fleet_event(FleetEvent::EnrollmentPending {
        worker_id: "w-race".to_string(),
        hostname: "race-host".to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        peer: "10.0.0.5:12345".to_string(),
        tags: vec!["prod".to_string()],
        ts_ms: 100_000,
    });

    // Wait for enrollment message to hit Admin DM (WITH inline buttons) and Notify chat (NO buttons!).
    let posted = wait_for(Duration::from_secs(3), || {
        let calls = mock.calls();
        calls.iter().filter(|c| c.method == "sendMessage").count() >= 2
    })
    .await;
    assert!(posted);

    let calls = mock.calls();
    let admin_msg = calls
        .iter()
        .find(|c| c.method == "sendMessage" && c.body["chat_id"] == json!(1111))
        .expect("admin DM received enrollment");
    let notify_msg = calls
        .iter()
        .find(|c| c.method == "sendMessage" && c.body["chat_id"] == json!(-100555))
        .expect("notify chat received enrollment");
    assert!(
        admin_msg.body.get("reply_markup").is_some(),
        "Admin chat with approvals=true must receive inline buttons"
    );
    assert!(
        notify_msg.body.get("reply_markup").is_none(),
        "Notify chat must NEVER receive inline approval buttons"
    );

    // Web UI resolves the enrollment first!
    let (_view, was_pending) = core.approve_worker_by("w-race", "web-alice").unwrap();
    assert!(was_pending);
    // Second concurrent approve detects already-approved cleanly.
    let (_view2, was_pending2) = core.approve_worker_by("w-race", "tg-bob").unwrap();
    assert!(!was_pending2);

    // Telegram hub should automatically edit the Admin DM message to "✅ Approved by web-alice (web)".
    let edited = wait_for(Duration::from_secs(3), || {
        mock.calls().iter().any(|c| {
            c.method == "editMessageText"
                && c.body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Approved by web-alice (web)"))
        })
    })
    .await;
    assert!(edited, "expected Telegram message edit on Web UI approval");
    assert_eq!(hub.metrics_snapshot().pending_interactions, 0);

    // Test TelegramHub::ask round-trip!
    let hub_ask = Arc::clone(&hub);
    let ask_task = tokio::spawn(async move {
        hub_ask
            .ask(
                Target::ApprovalAdmins,
                "Deploy v2?",
                &["Yes", "No"],
                Duration::from_secs(5),
            )
            .await
    });

    // Wait for ask sendMessage and extract callback_data for "Yes" (choice 0).
    let mut ask_cb_data = String::new();
    let mut ask_msg_id = 0i64;
    let ask_sent = wait_for(Duration::from_secs(3), || {
        let calls = mock.calls();
        let mut mid = 1000i64;
        for c in calls {
            if c.method == "sendMessage" {
                mid += 1;
                if c.body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Deploy v2?"))
                {
                    ask_msg_id = mid;
                    ask_cb_data = c.body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    return !ask_cb_data.is_empty();
                }
            }
        }
        false
    })
    .await;
    assert!(ask_sent);

    // Simulate authorized user tapping "Yes" via webhook_ingest.
    let cb_payload = json!({
        "update_id": 500,
        "callback_query": {
            "id": "cb_ask_1",
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "message": {
                "message_id": ask_msg_id,
                "chat": { "id": 1111, "type": "private" },
                "from": { "id": 999001, "is_bot": true, "first_name": "Bot" },
                "text": "Deploy v2?"
            },
            "data": ask_cb_data
        }
    })
    .to_string();
    let res = hub.webhook_ingest(
        "path_random_abc123",
        Some("wh_secret_very_strong_1234567890"),
        cb_payload.as_bytes(),
        "127.0.0.1".parse().unwrap(),
    );
    assert_eq!(res, server::telegram::WebhookIngestResult::Accepted);

    let answer = ask_task.await.unwrap().unwrap();
    assert_eq!(answer.choice, "Yes");
    assert_eq!(answer.choice_index, 0);
    assert_eq!(answer.user_id, 1111);
    assert_eq!(answer.user_name, "alice");

    hub.shutdown().await;
}

#[tokio::test]
async fn admin_http_telegram_endpoints_and_webhook_secret_auth() {
    let mock = MockTelegram::start().await;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let viewer = core
        .create_token_with(
            "viewer-tok",
            Role::Admin,
            CreateTokenOpts {
                ttl_secs: Some(3600),
                scope: None,
                admin_level: Some(AdminLevel::Viewer),
                enroll: false,
            },
        )
        .unwrap();

    let cfg = test_tg_config(&mock.base_url, None, TelegramMode::Webhook);
    let hub = TelegramHub::spawn(cfg, core.clone(), test_agent_cfg(), None).unwrap();
    core.set_telegram_hub(Some(Arc::clone(&hub)));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = listener.local_addr().unwrap();
    let admin_cfg = AdminServerConfig {
        listen: admin_addr.to_string(),
        guacd_addr: None,
        admin_token: Some(ADMIN_TOKEN.to_string()),
        extra_hosts: Vec::new(),
        tls: None,
        insecure_non_loopback: false,
        step_up_window: None,
        agent_cfg: test_agent_cfg(),
        shell_recording: ShellRecording::Off,
        shell_record_input: false,
        rate_limit_rpm: None,
    };
    let web_agent = AdminAgent::new(core.clone(), admin_cfg.agent_cfg.clone());
    let server_task = tokio::spawn(serve_admin_with_listener(
        listener,
        admin_cfg,
        core.clone(),
        Arc::clone(&web_agent),
    ));

    // Confirm attaching web_agent did NOT subscribe to admin_events_tx!
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(web_agent.admin_events_receiver_count(), 0);

    // 1. Viewer cannot access GET /api/telegram (Admin only!).
    let (st, _) = raw_http(
        admin_addr,
        "GET",
        "/api/telegram",
        &[("Authorization", &format!("Bearer {}", viewer.secret))],
        "",
    )
    .await;
    assert_eq!(st, 403);

    // 2. Admin GET /api/telegram succeeds and NEVER exposes the bot token or webhook secret!
    let admin_hdr = format!("Bearer {ADMIN_TOKEN}");
    let (st, body) = raw_http(
        admin_addr,
        "GET",
        "/api/telegram",
        &[("Authorization", &admin_hdr)],
        "",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body["enabled"], json!(true));
    assert_eq!(body["mode"], json!("webhook"));
    assert_eq!(body["token_configured"], json!(true));
    assert!(!body.to_string().contains(FAKE_TOKEN));
    assert!(!body.to_string().contains("wh_secret_very_strong"));

    // 3. POST /api/telegram/test sends a redacted alert via mock server.
    let (st, body) = raw_http(
        admin_addr,
        "POST",
        "/api/telegram/test",
        &[
            ("Authorization", &admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"chat_id": 1111}"#,
    )
    .await;
    assert_eq!(st, 200, "body={body}");
    assert_eq!(body["sent_to"], json!([1111]));

    // 4. PUT /api/telegram updates non-secret config (Admin bearer has fresh step-up).
    let (st, body) = raw_http(
        admin_addr,
        "PUT",
        "/api/telegram",
        &[
            ("Authorization", &admin_hdr),
            ("Content-Type", "application/json"),
        ],
        r#"{"max_sessions": 4, "approval_ttl_secs": 90}"#,
    )
    .await;
    assert_eq!(st, 200, "body={body}");
    assert_eq!(body["max_sessions"], json!(4));
    assert_eq!(body["approval_ttl_secs"], json!(90));

    // 5. POST /telegram/webhook/<id> rejects wrong secret & audits tg.webhook_denied (no AdminAuth needed!).
    let (st, _) = raw_http(
        admin_addr,
        "POST",
        "/telegram/webhook/path_random_abc123",
        &[
            ("Content-Type", "application/json"),
            ("X-Telegram-Bot-Api-Secret-Token", "wrong_secret"),
        ],
        r#"{"update_id": 700}"#,
    )
    .await;
    assert_eq!(st, 401);
    let wh_denied = core.audit.recent(&AuditQuery {
        limit: 20,
        action_prefix: Some("tg.webhook_denied".to_string()),
        ..Default::default()
    });
    assert_eq!(wh_denied.len(), 1);

    // 6. POST /telegram/webhook/<id> accepts valid secret and dispatches /token command.
    let upd_body = json!({
        "update_id": 701,
        "message": {
            "message_id": 9,
            "chat": { "id": 1111, "type": "private" },
            "from": { "id": 1111, "is_bot": false, "first_name": "Alice" },
            "text": "/token"
        }
    })
    .to_string();
    let (st, body) = raw_http(
        admin_addr,
        "POST",
        "/telegram/webhook/path_random_abc123",
        &[
            ("Content-Type", "application/json"),
            (
                "X-Telegram-Bot-Api-Secret-Token",
                "wh_secret_very_strong_1234567890",
            ),
        ],
        &upd_body,
    )
    .await;
    assert_eq!(st, 200, "body={body}");
    let replied = wait_for(Duration::from_secs(3), || {
        mock.calls().iter().any(|c| {
            c.method == "sendMessage"
                && c.body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Use the Web UI."))
        })
    })
    .await;
    assert!(replied);

    server_task.abort();
    hub.shutdown().await;
}
