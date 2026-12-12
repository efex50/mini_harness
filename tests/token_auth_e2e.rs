use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use mini_harness::config::BackendPreset;
use mini_harness::fleet::AdminCore;
use mini_harness::fleet::proto::{
    CtlHello, FLEET_PROTO_VERSION, FleetServerConfig, Welcome, WorkerCaps, WorkerHello, WorkerView,
};
use mini_harness::fleet::registry::ConnEvent;
use mini_harness::fleet::server::FleetState;
use mini_harness::fleet::tokens::{Role, TokenStatus};
use mini_harness::remote::{ServerConfig, run_server_with_state, serve_with_listener};

struct TestServer {
    addr: SocketAddr,
    admin: AdminCore,
    task: JoinHandle<()>,
    _tempdir: TempDir,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_in_process_server() -> TestServer {
    let tempdir = TempDir::new().unwrap();
    let token_path = tempdir.path().join("tokens.json");

    let fleet_cfg = FleetServerConfig {
        token_store_path: Some(token_path),
        heartbeat: Duration::from_secs(30),
        ping_timeout: Duration::from_secs(5),
        ..Default::default()
    };
    let state = Arc::new(FleetState::try_new(fleet_cfg.clone(), None).unwrap());
    let admin = state.admin_core();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_cfg = ServerConfig {
        listen: addr.to_string(),
        token: None,
        default_backend: BackendPreset::Custom,
        custom_cmd: Some("cat".to_string()),
        allow_agent_tools: false,
        fleet: fleet_cfg,
        tls: None,
        idle_release: std::time::Duration::ZERO,
        remote_use_accounts: true,
        remote_allow_account_pin: true,
        ..Default::default()
    };

    let task = tokio::spawn(async move {
        let _ = serve_with_listener(listener, srv_cfg, state).await;
    });

    TestServer {
        addr,
        admin,
        task,
        _tempdir: tempdir,
    }
}

async fn send_worker_hello(
    addr: SocketAddr,
    id: &str,
    token: Option<&str>,
) -> (
    Welcome,
    BufReader<tokio::net::tcp::OwnedReadHalf>,
    tokio::net::tcp::OwnedWriteHalf,
) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let hello = WorkerHello {
        msg_type: "worker_hello".to_string(),
        proto: FLEET_PROTO_VERSION,
        token: token.map(ToString::to_string),
        id: id.to_string(),
        nonce: format!("nonce-{id}"),
        version: "0.1.0".to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        hostname: "test-host".to_string(),
        cwd: "/tmp".to_string(),
        tags: vec!["e2e".to_string()],
        permission: "auto-read".to_string(),
        allow_outside_workspace: false,
        caps: WorkerCaps {
            tools: vec!["read".into()],
            prompt: true,
            max_tasks: 2,
            max_inflight: 4,
            control: false,
            exec_stream: false,
            shell_pty: false,
            shell_reattach: false,
            introspect: false,
            configure: false,
            remote_approval: false,
            sessions: false,
            files: false,
            upload: false,
            ed25519_auth: false,
            subdir: false,
            scope: false,
            skills: false,
            backends: Vec::new(),
            ..WorkerCaps::default()
        },
        auth_mode: None,
        pubkey: None,
        new_pubkey: None,
        worker_name: None,
    };
    let mut line = serde_json::to_string(&hello).unwrap();
    line.push('\n');
    w.write_all(line.as_bytes()).await.unwrap();
    w.flush().await.unwrap();

    let mut reader = BufReader::new(r);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).await.unwrap();
    let welcome: Welcome = serde_json::from_str(resp_line.trim()).unwrap();
    (welcome, reader, w)
}

async fn send_ctl_hello(
    addr: SocketAddr,
    token: Option<&str>,
) -> (
    Welcome,
    BufReader<tokio::net::tcp::OwnedReadHalf>,
    tokio::net::tcp::OwnedWriteHalf,
) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let hello = CtlHello {
        msg_type: "ctl_hello".to_string(),
        proto: FLEET_PROTO_VERSION,
        token: token.map(ToString::to_string),
        client: "e2e-ctl".to_string(),
    };
    let mut line = serde_json::to_string(&hello).unwrap();
    line.push('\n');
    w.write_all(line.as_bytes()).await.unwrap();
    w.flush().await.unwrap();

    let mut reader = BufReader::new(r);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).await.unwrap();
    let welcome: Welcome = serde_json::from_str(resp_line.trim()).unwrap();
    (welcome, reader, w)
}

async fn send_client_hello(
    addr: SocketAddr,
    token: Option<&str>,
) -> (
    Value,
    BufReader<tokio::net::tcp::OwnedReadHalf>,
    tokio::net::tcp::OwnedWriteHalf,
) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let hello = json!({
        "type": "hello",
        "token": token,
        "backend": "custom",
        "cwd": "/tmp",
    });
    let mut line = serde_json::to_string(&hello).unwrap();
    line.push('\n');
    w.write_all(line.as_bytes()).await.unwrap();
    w.flush().await.unwrap();

    let mut reader = BufReader::new(r);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).await.unwrap();
    let welcome: Value = serde_json::from_str(resp_line.trim()).unwrap();
    (welcome, reader, w)
}

async fn wait_for_eof(reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>) -> Duration {
    let start = Instant::now();
    let mut buf = String::new();
    let res = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            buf.clear();
            match reader.read_line(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    })
    .await;
    assert!(res.is_ok(), "connection was not kicked within 1s");
    start.elapsed()
}

#[tokio::test]
async fn managed_tokens_auth_attribution_and_cross_role_rejection() {
    let srv = spawn_in_process_server().await;
    let mut events_rx = srv.admin.subscribe_events();

    let wk_tok = srv
        .admin
        .create_token("gpu-worker-1", Role::Worker)
        .unwrap();
    let cli_tok = srv.admin.create_token("laptop-cli", Role::Client).unwrap();
    let ctl_tok = srv.admin.create_token("ops-ctl", Role::Ctl).unwrap();

    // 1. Connect worker + client with their managed tokens.
    let (wk_welcome, wk_r, mut wk_w) =
        send_worker_hello(srv.addr, "w-gpu-1", Some(&wk_tok.secret)).await;
    assert!(wk_welcome.ok, "worker welcome failed: {wk_welcome:?}");

    let (cli_welcome, cli_r, mut cli_w) = send_client_hello(srv.addr, Some(&cli_tok.secret)).await;
    assert_eq!(cli_welcome["ok"], json!(true));

    // Poll briefly until both connections are visible in registry.
    let mut conns = Vec::new();
    for _ in 0..20 {
        conns = srv.admin.list_connections();
        if conns.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(conns.len(), 2, "expected 2 connections, got {conns:?}");

    let wk_conn = conns.iter().find(|c| c.kind == "worker").unwrap();
    assert_eq!(wk_conn.token_id, wk_tok.view.id);
    assert_eq!(wk_conn.token_name, "gpu-worker-1");
    assert_eq!(wk_conn.worker_id.as_deref(), Some("w-gpu-1"));

    let cli_conn = conns.iter().find(|c| c.kind == "client").unwrap();
    assert_eq!(cli_conn.token_id, cli_tok.view.id);
    assert_eq!(cli_conn.token_name, "laptop-cli");

    let tokens = srv.admin.list_tokens();
    let wk_view = tokens.iter().find(|t| t.id == wk_tok.view.id).unwrap();
    assert_eq!(wk_view.active_connections, 1);
    assert_eq!(wk_view.connected_ids, vec!["w-gpu-1".to_string()]);

    let cli_view = tokens.iter().find(|t| t.id == cli_tok.view.id).unwrap();
    assert_eq!(cli_view.active_connections, 1);
    assert_eq!(cli_view.connected_ids.len(), 1);

    // 2. Verify fleet/list via ctl includes WorkerView token_id + token_name.
    let (ctl_welcome, mut ctl_r, mut ctl_w) = send_ctl_hello(srv.addr, Some(&ctl_tok.secret)).await;
    assert!(ctl_welcome.ok, "ctl welcome failed: {ctl_welcome:?}");
    let list_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "fleet/list",
        "params": { "selector": "all" }
    });
    let mut req_line = serde_json::to_string(&list_req).unwrap();
    req_line.push('\n');
    ctl_w.write_all(req_line.as_bytes()).await.unwrap();
    ctl_w.flush().await.unwrap();
    let mut list_resp_line = String::new();
    ctl_r.read_line(&mut list_resp_line).await.unwrap();
    let list_resp: Value = serde_json::from_str(list_resp_line.trim()).unwrap();
    let workers: Vec<WorkerView> =
        serde_json::from_value(list_resp["result"]["workers"].clone()).unwrap();
    assert_eq!(workers.len(), 1);
    assert_eq!(
        workers[0].token_id.as_deref(),
        Some(wk_tok.view.id.as_str())
    );
    assert_eq!(workers[0].token_name.as_deref(), Some("gpu-worker-1"));

    // 3. Cross-role rejection:
    // - managed worker token rejected on ctl_hello and hello
    let (bad_ctl, _, _) = send_ctl_hello(srv.addr, Some(&wk_tok.secret)).await;
    assert!(!bad_ctl.ok);
    assert_eq!(bad_ctl.error.as_deref(), Some("unauthorized"));

    let (bad_cli, _, _) = send_client_hello(srv.addr, Some(&wk_tok.secret)).await;
    assert_eq!(bad_cli["ok"], json!(false));
    assert_eq!(bad_cli["error"], json!("unauthorized"));

    // - managed ctl token rejected on worker_hello
    let (bad_wk, _, _) = send_worker_hello(srv.addr, "w-bad", Some(&ctl_tok.secret)).await;
    assert!(!bad_wk.ok);
    assert_eq!(bad_wk.error.as_deref(), Some("unauthorized"));

    // Verify overview + SSE events emitted.
    let ov = srv.admin.overview();
    assert_eq!(ov["workers"], json!(1));
    assert_eq!(ov["clients"], json!(1));
    assert_eq!(ov["controllers"], json!(1));
    assert_eq!(ov["tokens_active"], json!(3));

    let mut saw_connected = false;
    while let Ok(ev) = events_rx.try_recv() {
        if matches!(ev, ConnEvent::Connected(_)) {
            saw_connected = true;
        }
    }
    assert!(saw_connected);

    let _ = wk_w.shutdown().await;
    let _ = cli_w.shutdown().await;
    let _ = ctl_w.shutdown().await;
    drop((wk_r, cli_r, ctl_r));
}

#[tokio::test]
async fn freeze_unfreeze_revoke_kicks_within_1s_and_never_reopens_open_mode() {
    let srv = spawn_in_process_server().await;

    let wk_tok = srv.admin.create_token("wk", Role::Worker).unwrap();
    let cli_tok = srv.admin.create_token("cli", Role::Client).unwrap();

    // Connect worker + client.
    let (wk_welcome, mut wk_r, _wk_w) =
        send_worker_hello(srv.addr, "w-kick", Some(&wk_tok.secret)).await;
    assert!(wk_welcome.ok);
    let (cli_welcome, mut cli_r, _cli_w) = send_client_hello(srv.addr, Some(&cli_tok.secret)).await;
    assert_eq!(cli_welcome["ok"], json!(true));

    tokio::time::sleep(Duration::from_millis(30)).await;

    // Freeze worker token -> kicked in < 1s.
    let (wk_frozen_view, wk_kicked) = srv.admin.freeze_token(&wk_tok.view.id).unwrap();
    assert_eq!(wk_frozen_view.status, TokenStatus::Frozen);
    assert_eq!(wk_kicked, 1);
    let wk_kick_elapsed = wait_for_eof(&mut wk_r).await;
    assert!(wk_kick_elapsed < Duration::from_secs(1));

    // Freeze client token -> kicked in < 1s.
    let (cli_frozen_view, cli_kicked) = srv.admin.freeze_token(&cli_tok.view.id).unwrap();
    assert_eq!(cli_frozen_view.status, TokenStatus::Frozen);
    assert_eq!(cli_kicked, 1);
    let cli_kick_elapsed = wait_for_eof(&mut cli_r).await;
    assert!(cli_kick_elapsed < Duration::from_secs(1));

    // Reconnect while frozen -> `token_frozen`.
    let (wk_reconn, _, _) = send_worker_hello(srv.addr, "w-kick", Some(&wk_tok.secret)).await;
    assert!(!wk_reconn.ok);
    assert_eq!(wk_reconn.error.as_deref(), Some("token_frozen"));

    let (cli_reconn, _, _) = send_client_hello(srv.addr, Some(&cli_tok.secret)).await;
    assert_eq!(cli_reconn["ok"], json!(false));
    assert_eq!(cli_reconn["error"], json!("token_frozen"));

    // Freezing the last worker token MUST NOT reopen open mode!
    let (wk_no_tok, _, _) = send_worker_hello(srv.addr, "w-open", None).await;
    assert!(!wk_no_tok.ok);
    assert_eq!(wk_no_tok.error.as_deref(), Some("unauthorized"));

    // Unfreeze allows reconnect.
    let unfrozen = srv.admin.unfreeze_token(&wk_tok.view.id).unwrap();
    assert_eq!(unfrozen.status, TokenStatus::Active);

    let (wk_ok2, mut wk_r2, _wk_w2) =
        send_worker_hello(srv.addr, "w-kick", Some(&wk_tok.secret)).await;
    assert!(wk_ok2.ok);

    // Revoking kicks permanently and unfreeze fails.
    let (revoked_view, rev_kicked) = srv.admin.revoke_token(&wk_tok.view.id).unwrap();
    assert_eq!(revoked_view.status, TokenStatus::Revoked);
    assert_eq!(rev_kicked, 1);
    let rev_elapsed = wait_for_eof(&mut wk_r2).await;
    assert!(rev_elapsed < Duration::from_secs(1));

    assert!(srv.admin.unfreeze_token(&wk_tok.view.id).is_err());

    let (wk_after_rev, _, _) = send_worker_hello(srv.addr, "w-kick", Some(&wk_tok.secret)).await;
    assert!(!wk_after_rev.ok);
    assert_eq!(wk_after_rev.error.as_deref(), Some("unauthorized"));

    // Revoking last worker token still keeps open mode closed.
    let (wk_open_after_rev, _, _) = send_worker_hello(srv.addr, "w-open-2", None).await;
    assert!(!wk_open_after_rev.ok);
    assert_eq!(wk_open_after_rev.error.as_deref(), Some("unauthorized"));
}

#[tokio::test]
async fn run_server_with_state_shares_admin_core_and_disconnects_single_conn() {
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);

    let fleet_cfg = FleetServerConfig::default();
    let state = Arc::new(FleetState::new(fleet_cfg.clone(), None));
    let admin = state.admin_core();

    let srv_cfg = ServerConfig {
        listen: addr.to_string(),
        token: None,
        default_backend: BackendPreset::Custom,
        custom_cmd: Some("cat".to_string()),
        allow_agent_tools: false,
        fleet: fleet_cfg,
        tls: None,
        idle_release: std::time::Duration::ZERO,
        remote_use_accounts: true,
        remote_allow_account_pin: true,
        ..Default::default()
    };

    let task = tokio::spawn(async move {
        let _ = run_server_with_state(srv_cfg, state).await;
    });

    // Wait for TCP readiness.
    let mut ready = false;
    for _ in 0..40 {
        if TcpStream::connect(addr).await.is_ok() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ready, "run_server_with_state failed to listen on {addr}");

    let tok = admin.create_token("ctl-shared", Role::Ctl).unwrap();
    let (welcome, mut ctl_r, _ctl_w) = send_ctl_hello(addr, Some(&tok.secret)).await;
    assert!(welcome.ok);

    let mut conns = Vec::new();
    for _ in 0..20 {
        conns = admin.list_connections();
        if !conns.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(conns.len(), 1);
    let conn_id = conns[0].conn_id;

    assert!(admin.disconnect_connection(conn_id));
    let elapsed = wait_for_eof(&mut ctl_r).await;
    assert!(elapsed < Duration::from_secs(1));

    task.abort();
}

#[tokio::test]
async fn bad_handshake_tokens_are_audited_as_denied() {
    use mini_harness::fleet::audit::{AuditOutcome, AuditQuery};

    let srv = spawn_in_process_server().await;
    // Make sure token auth is enforced (managed store is non-empty).
    let _ = srv.admin.create_token("someone", Role::Worker).unwrap();

    let (w_welcome, _r1, _w1) =
        send_worker_hello(srv.addr, "w-bad", Some("mht_nope_wrongsecret")).await;
    assert!(!w_welcome.ok);
    let (c_welcome, _r2, _w2) = send_ctl_hello(srv.addr, Some("mht_nope_wrongsecret")).await;
    assert!(!c_welcome.ok);

    let q = AuditQuery {
        limit: 50,
        action_prefix: Some("auth.".to_string()),
        outcome: Some(AuditOutcome::Denied),
        ..AuditQuery::default()
    };
    let records = srv.admin.audit.recent(&q);
    let actions: Vec<&str> = records.iter().map(|r| r.action.as_str()).collect();
    assert!(actions.contains(&"auth.worker"), "got {actions:?}");
    assert!(actions.contains(&"auth.ctl"), "got {actions:?}");
    let dump = serde_json::to_string(&records).unwrap();
    assert!(!dump.contains("wrongsecret"), "secret leaked: {dump}");
}
