use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use mini_harness::admin::agent::{AdminAgent, AdminAgentConfig};
use mini_harness::admin::{AdminServerConfig, run_admin_server, serve_admin_with_listener};
use mini_harness::config::BackendPreset;
use mini_harness::fleet::AdminCore;
use mini_harness::fleet::proto::{
    CtlHello, FLEET_PROTO_VERSION, FleetServerConfig, Welcome, WorkerCaps, WorkerHello, b64_encode,
    digest_hex,
};
use mini_harness::fleet::server::FleetState;
use mini_harness::remote::{ServerConfig, serve_with_listener};

const ADMIN_TOKEN: &str = "e2e-admin-secret-token";

struct HttpTestHarness {
    admin_addr: SocketAddr,
    fleet_addr: SocketAddr,
    admin_task: JoinHandle<()>,
    fleet_task: JoinHandle<()>,
    _tempdir: TempDir,
}

impl Drop for HttpTestHarness {
    fn drop(&mut self) {
        self.admin_task.abort();
        self.fleet_task.abort();
    }
}

async fn spawn_harness() -> HttpTestHarness {
    spawn_harness_with_agent_cmd(TempDir::new().unwrap(), "cat".to_string()).await
}

async fn spawn_harness_with_agent_cmd(tempdir: TempDir, custom_cmd: String) -> HttpTestHarness {
    let token_path = tempdir.path().join("tokens.json");

    let fleet_cfg = FleetServerConfig {
        token_store_path: Some(token_path),
        heartbeat: Duration::from_secs(30),
        ping_timeout: Duration::from_secs(5),
        ..Default::default()
    };
    let state = Arc::new(FleetState::try_new(fleet_cfg.clone(), None).unwrap());
    let core: AdminCore = state.admin_core();

    let fleet_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fleet_addr = fleet_listener.local_addr().unwrap();
    let srv_cfg = ServerConfig {
        listen: fleet_addr.to_string(),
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
    let fleet_task = tokio::spawn(async move {
        let _ = serve_with_listener(fleet_listener, srv_cfg, state).await;
    });

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let admin_cfg = AdminServerConfig {
        listen: admin_addr.to_string(),
        admin_token: Some(ADMIN_TOKEN.to_string()),
        extra_hosts: Vec::new(),
        tls: None,
        insecure_non_loopback: false,
        agent_cfg: AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: Some(custom_cmd),
            fleet_addr: fleet_addr.to_string(),
            fleet_tls: None,
            autoapprove: false,
            ..AdminAgentConfig::default()
        },
        rate_limit_rpm: None,
    };
    let agent = AdminAgent::new(core.clone(), admin_cfg.agent_cfg.clone());
    let admin_task = tokio::spawn(async move {
        let _ = serve_admin_with_listener(admin_listener, admin_cfg, core, agent).await;
    });

    HttpTestHarness {
        admin_addr,
        fleet_addr,
        admin_task,
        fleet_task,
        _tempdir: tempdir,
    }
}

struct RawHttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl RawHttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("valid JSON response body")
    }
}

async fn send_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> RawHttpResponse {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let body_bytes = body.unwrap_or("").as_bytes();

    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    let mut has_host = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("host") {
            has_host = true;
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_host {
        req.push_str(&format!("Host: {addr}\r\n"));
    }
    if body.is_some() {
        req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    req.push_str("Connection: close\r\n\r\n");

    stream.write_all(req.as_bytes()).await.unwrap();
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes).await.unwrap();
    }
    stream.flush().await.unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();

    let split_pos = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header separator");
    let head = String::from_utf8(raw[..split_pos].to_vec()).unwrap();
    let body_str = String::from_utf8(raw[split_pos + 4..].to_vec()).unwrap();

    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();

    let mut parsed_headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            parsed_headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    RawHttpResponse {
        status,
        headers: parsed_headers,
        body: body_str,
    }
}

async fn connect_worker(
    fleet_addr: SocketAddr,
    id: &str,
    token: &str,
) -> (
    Welcome,
    BufReader<tokio::net::tcp::OwnedReadHalf>,
    tokio::net::tcp::OwnedWriteHalf,
) {
    connect_worker_with_caps(fleet_addr, id, token, false, false).await
}

async fn connect_worker_with_caps(
    fleet_addr: SocketAddr,
    id: &str,
    token: &str,
    shell_pty: bool,
    introspect: bool,
) -> (
    Welcome,
    BufReader<tokio::net::tcp::OwnedReadHalf>,
    tokio::net::tcp::OwnedWriteHalf,
) {
    let stream = TcpStream::connect(fleet_addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let hello = WorkerHello {
        msg_type: "worker_hello".to_string(),
        proto: FLEET_PROTO_VERSION,
        token: Some(token.to_string()),
        id: id.to_string(),
        nonce: format!("nonce-{id}"),
        version: "0.0.1-old".to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        hostname: "worker-host".to_string(),
        cwd: "/tmp".to_string(),
        tags: vec!["gpu".to_string()],
        permission: "auto-read".to_string(),
        allow_outside_workspace: false,
        caps: WorkerCaps {
            tools: vec!["read".to_string()],
            prompt: true,
            max_tasks: 1,
            max_inflight: 4,
            control: false,
            exec_stream: false,
            shell_pty,
            shell_reattach: false,
            introspect,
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

#[tokio::test]
async fn root_returns_json_not_found_and_invalid_host_is_rejected() {
    let h = spawn_harness().await;

    let resp = send_http(h.admin_addr, "GET", "/", &[], None).await;
    assert_eq!(resp.status, 404);
    assert_eq!(
        resp.header("content-type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(resp.json(), json!({ "error": "not found" }));

    let bearer = format!("Bearer {ADMIN_TOKEN}");
    let bad_host = send_http(
        h.admin_addr,
        "GET",
        "/api/overview",
        &[("Host", "invalid.example:7879"), ("Authorization", &bearer)],
        None,
    )
    .await;
    assert_eq!(bad_host.status, 403);
    assert_eq!(bad_host.json()["error"], "invalid Host header");
}

#[tokio::test]
async fn bearer_token_manages_worker_tokens_and_kicks_live_worker() {
    let h = spawn_harness().await;
    let bearer = format!("Bearer {ADMIN_TOKEN}");

    // 1. Create a worker token using the admin bearer.
    let create_body = json!({ "name": "gpu-box", "role": "worker", "ttl_secs": 3600 }).to_string();
    let created_resp = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &bearer)],
        Some(&create_body),
    )
    .await;
    assert_eq!(created_resp.status, 201);
    let created_json = created_resp.json();
    let token_id = created_json["token"]["id"].as_str().unwrap().to_string();
    let secret = created_json["secret"].as_str().unwrap().to_string();
    assert!(secret.starts_with(&format!("mht_{token_id}_")));

    // 2. GET /api/tokens lists token without leaking secret.
    let list_resp = send_http(
        h.admin_addr,
        "GET",
        "/api/tokens",
        &[("Authorization", &bearer)],
        None,
    )
    .await;
    assert_eq!(list_resp.status, 200);
    assert!(!list_resp.body.contains(&secret));
    let tokens = list_resp.json()["tokens"].as_array().unwrap().clone();
    assert!(
        tokens
            .iter()
            .any(|t| t["id"] == token_id && t["status"] == "active")
    );

    // 3. Connect a worker using the managed token.
    let (welcome, mut worker_reader, _worker_writer) =
        connect_worker(h.fleet_addr, "w-e2e-1", &secret).await;
    assert!(welcome.ok);

    let conns_resp = send_http(
        h.admin_addr,
        "GET",
        "/api/connections",
        &[("Authorization", &bearer)],
        None,
    )
    .await;
    assert_eq!(conns_resp.status, 200);
    let conns = conns_resp.json()["connections"].as_array().unwrap().clone();
    assert!(
        conns
            .iter()
            .any(|c| c["label"] == "w-e2e-1" && c["token_id"] == token_id)
    );

    // 4. Freeze kicks the connected worker.
    let freeze_resp = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/tokens/{token_id}/freeze"),
        &[("Authorization", &bearer)],
        Some("{}"),
    )
    .await;
    assert_eq!(freeze_resp.status, 200);
    assert_eq!(freeze_resp.json()["token"]["status"], "frozen");
    assert_eq!(freeze_resp.json()["kicked"], 1);

    // Worker TCP stream should terminate promptly.
    let mut eof_line = String::new();
    let read_res = tokio::time::timeout(
        Duration::from_secs(3),
        worker_reader.read_line(&mut eof_line),
    )
    .await
    .expect("worker disconnect timeout")
    .unwrap();
    assert_eq!(read_res, 0);

    // 5. Revoke permanently revokes the token.
    let revoke_resp = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/tokens/{token_id}/revoke"),
        &[("Authorization", &bearer)],
        Some("{}"),
    )
    .await;
    assert_eq!(revoke_resp.status, 200);
    assert_eq!(revoke_resp.json()["token"]["status"], "revoked");

    // 6. Agent config endpoint works via Bearer auth.
    let agent_cfg = send_http(
        h.admin_addr,
        "GET",
        "/api/agent/config",
        &[("Authorization", &bearer)],
        None,
    )
    .await;
    assert_eq!(agent_cfg.status, 200);
    assert!(agent_cfg.json()["backends"].is_array());
}

#[tokio::test]
async fn refuses_non_loopback_bind_without_tls_or_insecure() {
    let fleet_cfg = FleetServerConfig::default();
    let state = Arc::new(FleetState::try_new(fleet_cfg, None).unwrap());
    let core = state.admin_core();
    let cfg = AdminServerConfig {
        listen: "0.0.0.0:7879".to_string(),
        admin_token: Some("tok".to_string()),
        extra_hosts: Vec::new(),
        tls: None,
        insecure_non_loopback: false,
        agent_cfg: AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: None,
            fleet_addr: "127.0.0.1:7878".to_string(),
            fleet_tls: None,
            autoapprove: false,
            ..AdminAgentConfig::default()
        },
        rate_limit_rpm: None,
    };
    let err = run_admin_server(cfg, core).await.unwrap_err();
    assert!(err.to_string().contains("non-loopback"));
}

#[tokio::test]
async fn audit_endpoint_records_bearer_token_actions_without_secrets() {
    let h = spawn_harness().await;
    let bearer = format!("Bearer {ADMIN_TOKEN}");

    let (created, viewer_id, viewer_secret) = api_create(
        h.admin_addr,
        &bearer,
        json!({ "name": "audit-viewer", "role": "admin", "admin_level": "viewer", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(created.status, 201);
    let denied = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &format!("Bearer {viewer_secret}"))],
        Some(&json!({ "name": "denied-box", "role": "worker", "ttl_secs": 3600 }).to_string()),
    )
    .await;
    assert_eq!(denied.status, 403);

    let created = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &bearer)],
        Some(&json!({ "name": "audited-box", "role": "worker", "ttl_secs": 3600 }).to_string()),
    )
    .await;
    assert_eq!(created.status, 201);
    let secret = created.json()["secret"].as_str().unwrap().to_string();

    // Unauthenticated access is rejected.
    let anon = send_http(h.admin_addr, "GET", "/api/audit", &[], None).await;
    assert_eq!(anon.status, 401);

    let all = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?limit=100",
        &[("Authorization", &bearer)],
        None,
    )
    .await;
    assert_eq!(all.status, 200);
    assert!(!all.body.contains(&secret), "worker token leaked in audit");
    assert!(
        !all.body.contains(&viewer_secret),
        "viewer token leaked in audit"
    );
    assert!(
        !all.body.contains(ADMIN_TOKEN),
        "bootstrap token leaked in audit"
    );
    let document = all.json();
    let records = document["records"].as_array().unwrap();
    assert!(records.iter().any(|r| {
        r["action"] == "token.create"
            && r["outcome"] == "denied"
            && r["actor"]["role"] == "admin_bearer"
            && r["actor"]["token_id"] == viewer_id
            && r["actor"]["admin_level"] == "viewer"
    }));
    assert!(records.iter().any(|r| {
        r["action"] == "token.create"
            && r["outcome"] == "ok"
            && r["actor"]["role"] == "admin_bearer"
            && r["detail"]["name"] == "audited-box"
    }));

    let filtered = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?action=token.",
        &[("Authorization", &bearer)],
        None,
    )
    .await;
    let frecs = filtered.json()["records"].as_array().unwrap().clone();
    assert!(!frecs.is_empty());
    assert!(
        frecs
            .iter()
            .all(|r| r["action"].as_str().unwrap().starts_with("token."))
    );

    let denied = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?outcome=denied",
        &[("Authorization", &bearer)],
        None,
    )
    .await;
    let drecs = denied.json()["records"].as_array().unwrap().clone();
    assert!(!drecs.is_empty());
    assert!(drecs.iter().all(|r| r["outcome"] == "denied"));
}

/// Creates a managed token through the admin API (Bearer) and returns `(id, secret)`.
async fn api_create(
    addr: SocketAddr,
    bearer: &str,
    body: Value,
) -> (RawHttpResponse, String, String) {
    let resp = send_http(
        addr,
        "POST",
        "/api/tokens",
        &[("Authorization", bearer)],
        Some(&body.to_string()),
    )
    .await;
    let (id, secret) = if resp.status == 201 {
        let j = resp.json();
        (
            j["token"]["id"].as_str().unwrap().to_string(),
            j["secret"].as_str().unwrap().to_string(),
        )
    } else {
        (String::new(), String::new())
    };
    (resp, id, secret)
}

#[tokio::test]
async fn admin_roles_viewer_operator_admin_are_enforced() {
    let h = spawn_harness().await;
    let root = format!("Bearer {ADMIN_TOKEN}");

    // The CLI --admin-token is admin and can mint lower-level admin-panel tokens.
    let (r, viewer_id, viewer_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "watcher", "role": "admin", "admin_level": "viewer", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["token"]["admin_level"], "viewer");
    let (r, _, operator_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "oncall", "role": "admin", "admin_level": "operator", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    // Admin-panel tokens must name a level.
    let (r, _, _) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "nolevel", "role": "admin", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.body);

    let viewer = format!("Bearer {viewer_secret}");
    let operator = format!("Bearer {operator_secret}");

    // Viewer: every GET works.
    for path in [
        "/api/overview",
        "/api/stats",
        "/api/connections",
        "/api/tokens",
        "/api/audit",
        "/api/agent/config",
    ] {
        let r = send_http(
            h.admin_addr,
            "GET",
            path,
            &[("Authorization", &viewer)],
            None,
        )
        .await;
        assert_eq!(r.status, 200, "{path}: {}", r.body);
    }
    // Viewer: mutations are 403 with the documented message.
    let r = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &viewer)],
        Some(&json!({ "name": "x", "role": "worker", "ttl_secs": 3600 }).to_string()),
    )
    .await;
    assert_eq!(r.status, 403);
    assert_eq!(r.json()["error"], "insufficient role: requires admin");
    let r = send_http(
        h.admin_addr,
        "POST",
        "/api/agent/prompt",
        &[("Authorization", &viewer)],
        Some(&json!({ "text": "hi" }).to_string()),
    )
    .await;
    assert_eq!(r.status, 403);
    assert_eq!(r.json()["error"], "insufficient role: requires operator");
    let r = send_http(
        h.admin_addr,
        "POST",
        "/api/connections/1/disconnect",
        &[("Authorization", &viewer)],
        Some("{}"),
    )
    .await;
    assert_eq!(r.status, 403);

    // Operator: may disconnect, may not manage tokens (incl. minting an admin-level one).
    let r = send_http(
        h.admin_addr,
        "POST",
        "/api/connections/999/disconnect",
        &[("Authorization", &operator)],
        Some("{}"),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (r, _, _) = api_create(
        h.admin_addr,
        &operator,
        json!({ "name": "w", "role": "worker", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(r.status, 403);
    let (r, _, _) = api_create(
        h.admin_addr,
        &operator,
        json!({ "name": "escalate", "role": "admin", "admin_level": "admin", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(r.status, 403);
    assert_eq!(r.json()["error"], "insufficient role: requires admin");
    let r = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/tokens/{viewer_id}/revoke"),
        &[("Authorization", &operator)],
        Some("{}"),
    )
    .await;
    assert_eq!(r.status, 403);

    // An admin-level managed token can create a viewer token (and cannot exceed itself).
    let (r, _, admin_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "boss", "role": "admin", "admin_level": "admin", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(r.status, 201);
    let admin = format!("Bearer {admin_secret}");
    let (r, _, _) = api_create(
        h.admin_addr,
        &admin,
        json!({ "name": "viewer2", "role": "admin", "admin_level": "viewer", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);

    // Denied attempts are audited with the actor's token id and level.
    let audit = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?outcome=denied&limit=50",
        &[("Authorization", &root)],
        None,
    )
    .await;
    let recs = audit.json()["records"].as_array().unwrap().clone();
    let denied_create = recs
        .iter()
        .find(|r| r["action"] == "token.create" && r["actor"]["admin_level"] == "operator")
        .expect("operator token.create denied record");
    assert_eq!(denied_create["outcome"], "denied");
    assert_eq!(denied_create["actor"]["token_name"], "oncall");
    assert!(
        recs.iter()
            .any(|r| r["action"] == "admin_agent.prompt" && r["actor"]["admin_level"] == "viewer")
    );
    assert!(!audit.body.contains(&viewer_secret));

    // The viewer bearer is denied agent reset and loses access on revocation.
    let r = send_http(
        h.admin_addr,
        "POST",
        "/api/agent/reset",
        &[("Authorization", &viewer)],
        Some("{}"),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/tokens/{viewer_id}/revoke"),
        &[("Authorization", &root)],
        Some("{}"),
    )
    .await;
    assert_eq!(r.status, 200);
    let r = send_http(
        h.admin_addr,
        "GET",
        "/api/overview",
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(r.status, 401);
}

#[tokio::test]
async fn admin_panel_tokens_and_fleet_tokens_are_not_interchangeable() {
    let h = spawn_harness().await;
    let root = format!("Bearer {ADMIN_TOKEN}");
    let (_, _, admin_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "panel", "role": "admin", "admin_level": "admin", "ttl_secs": 3600 }),
    )
    .await;
    let (_, _, ctl_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "c", "role": "ctl", "ttl_secs": 3600 }),
    )
    .await;

    // Admin-panel token on the fleet ctl handshake is rejected.
    let stream = TcpStream::connect(h.fleet_addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let hello = CtlHello {
        msg_type: "ctl_hello".to_string(),
        proto: FLEET_PROTO_VERSION,
        token: Some(admin_secret.clone()),
        client: "e2e".to_string(),
    };
    let mut line = serde_json::to_string(&hello).unwrap();
    line.push('\n');
    w.write_all(line.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(r);
    let mut resp = String::new();
    reader.read_line(&mut resp).await.unwrap();
    let welcome: Welcome = serde_json::from_str(resp.trim()).unwrap();
    assert!(!welcome.ok, "admin-panel token must not open a ctl session");

    // Admin-panel token on the worker handshake is rejected too.
    let (welcome, _, _) = connect_worker(h.fleet_addr, "w-x", &admin_secret).await;
    assert!(!welcome.ok);

    // Fleet controller credentials cannot authenticate to the admin API.
    let r = send_http(
        h.admin_addr,
        "GET",
        "/api/overview",
        &[("Authorization", &format!("Bearer {ctl_secret}"))],
        None,
    )
    .await;
    assert_eq!(r.status, 401);

    // The admin-panel token itself works on the panel.
    let r = send_http(
        h.admin_addr,
        "GET",
        "/api/overview",
        &[("Authorization", &format!("Bearer {admin_secret}"))],
        None,
    )
    .await;
    assert_eq!(r.status, 200);
}

/// Opens an SSE stream and returns the connected socket after the response headers arrived.
async fn open_sse(addr: SocketAddr, path: &str, bearer: &str) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: {bearer}\r\nAccept: text/event-stream\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut seen = Vec::new();
    let mut buf = [0u8; 512];
    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
            .await
            .expect("sse headers timed out")
            .unwrap();
        assert!(n > 0, "sse closed before headers");
        seen.extend_from_slice(&buf[..n]);
    }
    assert!(
        String::from_utf8_lossy(&seen).starts_with("HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&seen)
    );
    stream
}

/// Reads until EOF (stream closed by the server) or fails after `limit`.
async fn wait_sse_closed(stream: &mut TcpStream, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    let mut buf = [0u8; 512];
    loop {
        match tokio::time::timeout_at(deadline, stream.read(&mut buf)).await {
            Err(_) => return false,
            Ok(Ok(0)) | Ok(Err(_)) => return true,
            Ok(Ok(_)) => {}
        }
    }
}

#[tokio::test]
async fn revoking_admin_token_closes_open_sse_streams() {
    let h = spawn_harness().await;
    let root = format!("Bearer {ADMIN_TOKEN}");
    let (r, id, secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "watcher", "role": "admin", "admin_level": "viewer", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let bearer = format!("Bearer {secret}");

    let mut events = open_sse(h.admin_addr, "/api/events", &bearer).await;
    let mut agent_stream = open_sse(h.admin_addr, "/api/agent/stream", &bearer).await;
    // A CLI-token stream must stay open (control).
    let mut root_stream = open_sse(h.admin_addr, "/api/events", &root).await;

    let r = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/tokens/{id}/revoke"),
        &[("Authorization", &root)],
        Some("{}"),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);

    assert!(
        wait_sse_closed(&mut events, Duration::from_secs(8)).await,
        "/api/events stream stayed open after token revoke"
    );
    assert!(
        wait_sse_closed(&mut agent_stream, Duration::from_secs(8)).await,
        "/api/agent/stream stayed open after token revoke"
    );
    assert!(
        !wait_sse_closed(&mut root_stream, Duration::from_millis(500)).await,
        "unrelated CLI-token stream must stay open"
    );
}

async fn poll_worker_status(addr: SocketAddr, bearer: &str, id: &str, want: &str) -> Option<Value> {
    for _ in 0..60 {
        let r = send_http(
            addr,
            "GET",
            "/api/workers",
            &[("Authorization", bearer)],
            None,
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
        if let Some(w) = r.json()["workers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["id"] == id && w["status"] == want)
        {
            return Some(w.clone());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

#[tokio::test]
async fn workers_inventory_patch_forget_and_control_guards() {
    let h = spawn_harness().await;
    let root = format!("Bearer {ADMIN_TOKEN}");

    let (_, _, wsecret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "w", "role": "worker", "ttl_secs": 3600 }),
    )
    .await;
    let (_, _, viewer_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "v", "role": "admin", "admin_level": "viewer", "ttl_secs": 3600 }),
    )
    .await;
    let (_, _, op_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "o", "role": "admin", "admin_level": "operator", "ttl_secs": 3600 }),
    )
    .await;
    let viewer = format!("Bearer {viewer_secret}");
    let operator = format!("Bearer {op_secret}");

    // Empty inventory; viewers may read it.
    let r = send_http(
        h.admin_addr,
        "GET",
        "/api/workers",
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["workers"].as_array().unwrap().len(), 0);

    let (welcome, reader, writer) = connect_worker(h.fleet_addr, "w-inv", &wsecret).await;
    assert!(welcome.ok);

    let online = poll_worker_status(h.admin_addr, &root, "w-inv", "online")
        .await
        .expect("online");
    assert_eq!(online["online"], true);
    assert_eq!(online["hostname"], "worker-host");
    assert_eq!(online["tags"], json!(["gpu"]));
    assert_eq!(online["version_mismatch"], true); // worker claims 0.0.1-old
    assert_eq!(online["control"], false);
    assert_eq!(online["draining"], false);

    let ov = send_http(
        h.admin_addr,
        "GET",
        "/api/overview",
        &[("Authorization", &root)],
        None,
    )
    .await;
    assert_eq!(ov.json()["workers_version_mismatch"], 1);
    assert_eq!(ov.json()["workers_known"], 1);

    // Viewer cannot PATCH; operator may only edit notes; tags need admin.
    let body =
        json!({ "extra_tags": ["prod"], "removed_tags": ["gpu"], "notes": "rack 4" }).to_string();
    let r = send_http(
        h.admin_addr,
        "PATCH",
        "/api/workers/w-inv",
        &[("Authorization", &viewer)],
        Some(&body),
    )
    .await;
    assert_eq!(r.status, 403);
    let r = send_http(
        h.admin_addr,
        "PATCH",
        "/api/workers/w-inv",
        &[("Authorization", &operator)],
        Some(&json!({ "notes": "op note" }).to_string()),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["worker"]["notes"], "op note");
    assert_eq!(r.json()["worker"]["tags"], json!(["gpu"]));
    let r = send_http(
        h.admin_addr,
        "PATCH",
        "/api/workers/w-inv",
        &[("Authorization", &operator)],
        Some(&body),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert!(r.body.contains("changing worker tags requires admin"));
    let au = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?outcome=denied&limit=50",
        &[("Authorization", &root)],
        None,
    )
    .await;
    assert!(
        au.json()["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["action"] == "worker.update" && r["outcome"] == "denied"),
        "{}",
        au.body
    );
    // Admin: effective tags = (hello - removed) U extra.
    let r = send_http(
        h.admin_addr,
        "PATCH",
        "/api/workers/w-inv",
        &[("Authorization", &root)],
        Some(&body),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["worker"]["tags"], json!(["prod"]));
    assert_eq!(r.json()["worker"]["notes"], "rack 4");
    let r = send_http(
        h.admin_addr,
        "PATCH",
        "/api/workers/w-inv",
        &[("Authorization", &root)],
        Some(&json!({"extra_tags": ["bad tag"]}).to_string()),
    )
    .await;
    assert_eq!(r.status, 400);
    let r = send_http(
        h.admin_addr,
        "PATCH",
        "/api/workers/w-inv",
        &[("Authorization", &operator)],
        Some(&json!({"notes": "x".repeat(2001)}).to_string()),
    )
    .await;
    assert_eq!(r.status, 400);
    let r = send_http(
        h.admin_addr,
        "PATCH",
        "/api/workers/nope",
        &[("Authorization", &root)],
        Some(&body),
    )
    .await;
    assert_eq!(r.status, 404);

    // Overrides are visible to selectors (fleet/list over ctl is covered by unit tests).
    // Control: worker did not advertise caps.control -> 409; terminal actions need admin.
    let ctl = |a: &str| json!({ "action": a }).to_string();
    let r = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-inv/control",
        &[("Authorization", &operator)],
        Some(&ctl("drain")),
    )
    .await;
    assert_eq!(r.status, 409, "{}", r.body);
    let r = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-inv/control",
        &[("Authorization", &operator)],
        Some(&ctl("shutdown")),
    )
    .await;
    assert_eq!(r.status, 403);
    let r = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-inv/control",
        &[("Authorization", &viewer)],
        Some(&ctl("drain")),
    )
    .await;
    assert_eq!(r.status, 403);
    let r = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-inv/control",
        &[("Authorization", &root)],
        Some(&ctl("explode")),
    )
    .await;
    assert_eq!(r.status, 400);

    // Online workers cannot be forgotten.
    let r = send_http(
        h.admin_addr,
        "DELETE",
        "/api/workers/w-inv",
        &[("Authorization", &root)],
        None,
    )
    .await;
    assert_eq!(r.status, 409);
    let r = send_http(
        h.admin_addr,
        "DELETE",
        "/api/workers/w-inv",
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(r.status, 403);

    // Disconnect: worker stays listed as offline with overrides and a reason.
    drop(reader);
    drop(writer);
    let off = poll_worker_status(h.admin_addr, &root, "w-inv", "offline")
        .await
        .expect("offline");
    assert_eq!(off["online"], false);
    assert!(off["offline_secs"].is_u64());
    assert_eq!(off["notes"], "rack 4");
    assert_eq!(off["tags"], json!(["prod"]));
    assert!(off["last_disconnect_reason"].is_string());
    assert!(off["first_seen"].as_u64().unwrap() > 0);
    let ov = send_http(
        h.admin_addr,
        "GET",
        "/api/overview",
        &[("Authorization", &root)],
        None,
    )
    .await;
    assert_eq!(ov.json()["workers_offline"], 1);

    // Mutations are audited.
    let au = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?limit=200",
        &[("Authorization", &root)],
        None,
    )
    .await;
    assert!(au.body.contains("worker.update"), "{}", au.body);
    assert!(au.body.contains("worker.control"));

    // Forget the offline worker.
    let r = send_http(
        h.admin_addr,
        "DELETE",
        "/api/workers/w-inv",
        &[("Authorization", &root)],
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = send_http(
        h.admin_addr,
        "DELETE",
        "/api/workers/w-inv",
        &[("Authorization", &root)],
        None,
    )
    .await;
    assert_eq!(r.status, 404);
    let r = send_http(
        h.admin_addr,
        "GET",
        "/api/workers",
        &[("Authorization", &root)],
        None,
    )
    .await;
    assert_eq!(r.json()["workers"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn worker_console_rbac_exec_stream_cancel_and_errors() {
    let h = spawn_harness().await;
    let root = format!("Bearer {ADMIN_TOKEN}");

    let (_, _, wsecret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "w", "role": "worker", "ttl_secs": 3600 }),
    )
    .await;
    let (_, _, viewer_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "v", "role": "admin", "admin_level": "viewer", "ttl_secs": 3600 }),
    )
    .await;
    let (_, _, op_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "oncall-op", "role": "admin", "admin_level": "operator", "ttl_secs": 3600 }),
    )
    .await;
    let viewer = format!("Bearer {viewer_secret}");
    let operator = format!("Bearer {op_secret}");

    // 1. Viewer is rejected (403) on POST /api/workers/:id/exec and GET /api/workers/:id/stream.
    let r = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w1/exec",
        &[("Authorization", &viewer)],
        Some(&json!({ "command": "echo hi" }).to_string()),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);

    let r = send_http(
        h.admin_addr,
        "GET",
        "/api/workers/w1/stream",
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);

    // 2. Unknown worker exec -> 404.
    let r = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/unknown-worker/exec",
        &[("Authorization", &operator)],
        Some(&json!({ "command": "echo hi" }).to_string()),
    )
    .await;
    assert_eq!(r.status, 404, "{}", r.body);

    // 3. Cancel with both task_id and exec_id -> 400.
    let r = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w1/cancel",
        &[("Authorization", &operator)],
        Some(&json!({ "task_id": "t-1", "exec_id": "x-1" }).to_string()),
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.body);

    // 4. Connect a fake worker (without exec_stream cap) answering harness/tool_call.
    let (welcome, reader, mut writer) = connect_worker(h.fleet_addr, "w-con", &wsecret).await;
    assert!(welcome.ok);
    let _online = poll_worker_status(h.admin_addr, &root, "w-con", "online")
        .await
        .expect("worker online");

    let fake_worker = tokio::spawn(async move {
        let mut lines = reader.lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let result = match msg.get("method").and_then(Value::as_str) {
                Some("ping") => json!({ "ok": true }),
                Some("harness/tool_call") => {
                    json!({ "output": "console-out\n", "isError": false, "exitCode": 0 })
                }
                _ => continue,
            };
            let mut s = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "result": result,
            }))
            .unwrap();
            s.push('\n');
            if writer.write_all(s.as_bytes()).await.is_err() {
                break;
            }
            let _ = writer.flush().await;
        }
    });

    // Open worker SSE stream as operator before running exec.
    let sse = open_sse(h.admin_addr, "/api/workers/w-con/stream", &operator).await;

    let exec_resp = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-con/exec",
        &[("Authorization", &operator)],
        Some(&json!({ "command": "echo console-out" }).to_string()),
    )
    .await;
    assert_eq!(exec_resp.status, 202, "{}", exec_resp.body);
    let exec_id = exec_resp.json()["exec_id"].as_str().unwrap().to_string();
    assert!(exec_id.starts_with("x-"), "{exec_id}");

    // Read SSE frames until exec_exit arrives.
    let mut sse_lines = BufReader::new(sse).lines();
    let mut seen_start = false;
    let mut seen_out = false;
    let mut seen_exit = false;
    let mut last_id = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !seen_exit {
        let Ok(Ok(Some(line))) =
            tokio::time::timeout(Duration::from_secs(2), sse_lines.next_line()).await
        else {
            break;
        };
        if let Some(id_val) = line.strip_prefix("id: ") {
            last_id = Some(id_val.to_string());
        } else if let Some(data) = line.strip_prefix("data: ") {
            let ev: Value = serde_json::from_str(data).unwrap();
            let payload = &ev["payload"];
            if payload["exec_id"] == exec_id {
                match payload["kind"].as_str() {
                    Some("exec_start") => {
                        assert_eq!(payload["actor"], "oncall-op");
                        assert_eq!(payload["command"], "echo console-out");
                        seen_start = true;
                    }
                    Some("exec_out") => {
                        assert_eq!(payload["stream"], "stdout");
                        // "console-out\n" in base64 is "Y29uc29sZS1vdXQK"
                        assert_eq!(payload["b64"], "Y29uc29sZS1vdXQK");
                        seen_out = true;
                    }
                    Some("exec_exit") => {
                        assert_eq!(payload["status"], "ok");
                        assert_eq!(payload["exit_code"], 0);
                        assert_eq!(payload["streamed"], false);
                        seen_exit = true;
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(
        seen_start && seen_out && seen_exit,
        "start={seen_start} out={seen_out} exit={seen_exit}"
    );
    assert!(
        last_id.as_deref().is_some_and(|id| id.contains(':')),
        "expected <epoch>:<seq> id, got {last_id:?}"
    );

    // Audit includes worker.exec and worker.exec.done.
    let au = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?action=worker.exec&limit=50",
        &[("Authorization", &root)],
        None,
    )
    .await;
    assert_eq!(au.status, 200);
    let recs = au.json()["records"].as_array().unwrap().clone();
    assert!(
        recs.iter()
            .any(|r| r["action"] == "worker.exec" && r["detail"]["exec_id"] == exec_id),
        "{}",
        au.body
    );
    assert!(
        recs.iter()
            .any(|r| r["action"] == "worker.exec.done" && r["detail"]["exec_id"] == exec_id),
        "{}",
        au.body
    );

    fake_worker.abort();
}

#[tokio::test]
async fn task_history_exec_output_rbac_filter_and_rerun() {
    let h = spawn_harness().await;
    let root = format!("Bearer {ADMIN_TOKEN}");

    let (_, _, wsecret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "w", "role": "worker", "ttl_secs": 3600 }),
    )
    .await;
    let (_, _, viewer_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "v", "role": "admin", "admin_level": "viewer", "ttl_secs": 3600 }),
    )
    .await;
    let (_, _, op_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "oncall-op", "role": "admin", "admin_level": "operator", "ttl_secs": 3600 }),
    )
    .await;
    let viewer = format!("Bearer {viewer_secret}");
    let operator = format!("Bearer {op_secret}");

    let (welcome, reader, mut writer) = connect_worker(h.fleet_addr, "w-hist", &wsecret).await;
    assert!(welcome.ok);
    let _online = poll_worker_status(h.admin_addr, &root, "w-hist", "online")
        .await
        .expect("worker online");

    let fake_worker = tokio::spawn(async move {
        let mut lines = reader.lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let result = match msg.get("method").and_then(Value::as_str) {
                Some("ping") => json!({ "ok": true }),
                Some("harness/tool_call") => {
                    json!({ "output": "hist-output-line\n", "isError": false, "exitCode": 0 })
                }
                _ => continue,
            };
            let mut s = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "result": result,
            }))
            .unwrap();
            s.push('\n');
            if writer.write_all(s.as_bytes()).await.is_err() {
                break;
            }
            let _ = writer.flush().await;
        }
    });

    // Run an admin exec on the fake worker.
    let exec_resp = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-hist/exec",
        &[("Authorization", &operator)],
        Some(&json!({ "command": "echo hist-output-line", "cwd": "/work" }).to_string()),
    )
    .await;
    assert_eq!(exec_resp.status, 202, "{}", exec_resp.body);
    let exec_id = exec_resp.json()["exec_id"].as_str().unwrap().to_string();

    // Poll GET /api/tasks until the record is finished.
    let mut finished_rec = Value::Null;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let list = send_http(
            h.admin_addr,
            "GET",
            "/api/tasks?kind=exec",
            &[("Authorization", &viewer)],
            None,
        )
        .await;
        assert_eq!(list.status, 200, "{}", list.body);
        if let Some(rec) = list.json()["tasks"]
            .as_array()
            .and_then(|arr| arr.iter().find(|r| r["id"] == exec_id).cloned())
            && rec["status"] != "running"
        {
            finished_rec = rec;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(finished_rec["status"], "ok", "{finished_rec}");
    assert_eq!(finished_rec["exit_code"], 0, "{finished_rec}");
    // G9: the Viewer must not see command output summaries.
    assert_eq!(
        finished_rec["summary"], "[redacted: viewer]",
        "{finished_rec}"
    );
    assert_eq!(finished_rec["text"], "[redacted: viewer]", "{finished_rec}");
    assert_eq!(finished_rec["workers"], json!(["w-hist"]), "{finished_rec}");
    assert_eq!(finished_rec["actor"]["channel"], "admin");
    assert_eq!(finished_rec["actor"]["token_name"], "oncall-op");

    // GET /api/tasks/:id works as viewer; non-existent returns 404.
    let get_one = send_http(
        h.admin_addr,
        "GET",
        &format!("/api/tasks/{exec_id}"),
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(get_one.status, 200);
    assert_eq!(get_one.json()["task"]["id"], exec_id);

    let missing = send_http(
        h.admin_addr,
        "GET",
        "/api/tasks/does-not-exist",
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(missing.status, 404);

    // Filter out with ?kind=prompt returns empty.
    let prompts = send_http(
        h.admin_addr,
        "GET",
        "/api/tasks?kind=prompt",
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(prompts.status, 200);
    assert!(prompts.json()["tasks"].as_array().unwrap().is_empty());

    // Output endpoint: viewer -> 403, operator -> 200 text/plain + nosniff.
    let out_viewer = send_http(
        h.admin_addr,
        "GET",
        &format!("/api/tasks/{exec_id}/output"),
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(out_viewer.status, 403, "{}", out_viewer.body);

    let out_op = send_http(
        h.admin_addr,
        "GET",
        &format!("/api/tasks/{exec_id}/output"),
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(out_op.status, 200, "{}", out_op.body);
    assert_eq!(out_op.body, "hist-output-line\n");
    assert_eq!(
        out_op.header("content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(out_op.header("x-content-type-options"), Some("nosniff"));

    // Unknown task sub-route stays admin-only (403 for operator).
    let unknown_sub = send_http(
        h.admin_addr,
        "GET",
        &format!("/api/tasks/{exec_id}/unknown"),
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(unknown_sub.status, 403);

    // Rerun: viewer -> 403, operator -> 202 with new exec_id + kind and rerun_of set.
    let rerun_viewer = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/tasks/{exec_id}/rerun"),
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(rerun_viewer.status, 403);

    let rerun_op = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/tasks/{exec_id}/rerun"),
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(rerun_op.status, 202, "{}", rerun_op.body);
    let rerun_json = rerun_op.json();
    assert_eq!(rerun_json["kind"], "exec");
    let rerun_id = rerun_json["exec_id"].as_str().unwrap().to_string();
    assert_ne!(rerun_id, exec_id);

    let mut rerun_rec = Value::Null;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let r = send_http(
            h.admin_addr,
            "GET",
            &format!("/api/tasks/{rerun_id}"),
            &[("Authorization", &viewer)],
            None,
        )
        .await;
        if r.status == 200 {
            let rec = r.json()["task"].clone();
            if rec["status"] != "running" {
                rerun_rec = rec;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(rerun_rec["status"], "ok", "{rerun_rec}");
    assert_eq!(rerun_rec["rerun_of"], exec_id, "{rerun_rec}");
    // G9: the Viewer must not see the command text.
    assert_eq!(rerun_rec["text"], "[redacted: viewer]", "{rerun_rec}");
    // G9 (neon review): `params` can carry cwd/tool arguments — hidden from Viewers…
    assert_eq!(
        rerun_rec["params"],
        json!({ "redacted": true }),
        "{rerun_rec}"
    );
    // …but still recorded for admins.
    let rerun_rec_admin = send_http(
        h.admin_addr,
        "GET",
        &format!("/api/tasks/{rerun_id}"),
        &[("Authorization", &format!("Bearer {ADMIN_TOKEN}"))],
        None,
    )
    .await;
    assert_eq!(rerun_rec_admin.status, 200, "{}", rerun_rec_admin.body);
    assert_eq!(
        rerun_rec_admin.json()["task"]["params"]["cwd"],
        "/work",
        "{}",
        rerun_rec_admin.body
    );

    // G9: audit records shown to a Viewer must not carry command detail or error text.
    let au_v = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?action=worker.exec&limit=10",
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(au_v.status, 200);
    let au_recs_v = au_v.json()["records"].as_array().unwrap().clone();
    assert!(
        au_recs_v.iter().any(|r| r["target"] == "w-hist"),
        "expected worker.exec audit records: {:?}",
        au_recs_v
    );
    for r in &au_recs_v {
        assert_eq!(r["detail"], json!({ "redacted": true }), "{r}");
    }

    // Audit recorded task.rerun with target = old exec_id.
    let au = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?action=task.rerun&limit=10",
        &[("Authorization", &root)],
        None,
    )
    .await;
    assert_eq!(au.status, 200);
    let au_recs = au.json()["records"].as_array().unwrap().clone();
    assert!(
        au_recs
            .iter()
            .any(|r| r["action"] == "task.rerun" && r["target"] == exec_id),
        "{}",
        au.body
    );

    fake_worker.abort();
}

#[tokio::test]
async fn bulk_exec_grouping_rbac_sse_history_and_rerun() {
    let h = spawn_harness().await;
    let root = format!("Bearer {ADMIN_TOKEN}");

    let (_, _, wsecret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "w", "role": "worker", "ttl_secs": 3600 }),
    )
    .await;
    let (_, _, viewer_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "v", "role": "admin", "admin_level": "viewer", "ttl_secs": 3600 }),
    )
    .await;
    let (_, _, op_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "bulk-op", "role": "admin", "admin_level": "operator", "ttl_secs": 3600 }),
    )
    .await;
    let viewer = format!("Bearer {viewer_secret}");
    let operator = format!("Bearer {op_secret}");

    // Connect 3 fake workers: w-a and w-b return identical output/exit, w-c fails with exit 2.
    let mut fake_workers = Vec::new();
    for (id, output, is_err, exit_code) in [
        ("w-a", "cluster-ok\n", false, 0),
        ("w-b", "cluster-ok\n", false, 0),
        ("w-c", "disk-full\n", true, 2),
    ] {
        let (welcome, reader, mut writer) = connect_worker(h.fleet_addr, id, &wsecret).await;
        assert!(welcome.ok);
        let _online = poll_worker_status(h.admin_addr, &root, id, "online")
            .await
            .expect("worker online");
        fake_workers.push(tokio::spawn(async move {
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let result = match msg.get("method").and_then(Value::as_str) {
                    Some("ping") => json!({ "ok": true }),
                    Some("harness/tool_call") => {
                        json!({ "output": output, "isError": is_err, "exitCode": exit_code })
                    }
                    _ => continue,
                };
                let mut s = serde_json::to_string(&json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": result,
                }))
                .unwrap();
                s.push('\n');
                if writer.write_all(s.as_bytes()).await.is_err() {
                    break;
                }
                let _ = writer.flush().await;
            }
        }));
    }

    // Viewer gets 403 on bulk exec endpoints.
    for (method, path, body) in [
        (
            "POST",
            "/api/exec",
            Some(json!({ "selector": "all", "command": "uname" }).to_string()),
        ),
        ("GET", "/api/exec", None),
        ("GET", "/api/exec/b-1", None),
        ("GET", "/api/exec/b-1/stream", None),
        ("POST", "/api/exec/b-1/cancel", Some("{}".to_string())),
    ] {
        let r = send_http(
            h.admin_addr,
            method,
            path,
            &[("Authorization", &viewer)],
            body.as_deref(),
        )
        .await;
        assert_eq!(r.status, 403, "{method} {path}: {}", r.body);
    }

    // 0-matched selector -> 404; invalid selector -> 400.
    let no_match = send_http(
        h.admin_addr,
        "POST",
        "/api/exec",
        &[("Authorization", &operator)],
        Some(&json!({ "selector": "tag:nonexistent", "command": "uname" }).to_string()),
    )
    .await;
    assert_eq!(no_match.status, 404, "{}", no_match.body);

    let bad_sel = send_http(
        h.admin_addr,
        "POST",
        "/api/exec",
        &[("Authorization", &operator)],
        Some(&json!({ "selector": "tag:", "command": "uname" }).to_string()),
    )
    .await;
    assert_eq!(bad_sel.status, 400, "{}", bad_sel.body);

    // Unknown bulk SSE stream returns 404 before SSE headers.
    let unknown_sse = send_http(
        h.admin_addr,
        "GET",
        "/api/exec/b-does-not-exist/stream",
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(unknown_sse.status, 404, "{}", unknown_sse.body);

    // Start bulk exec with selector "all".
    let start = send_http(
        h.admin_addr,
        "POST",
        "/api/exec",
        &[("Authorization", &operator)],
        Some(
            &json!({
                "selector": "all",
                "command": "check-health",
                "cwd": "/srv",
                "max_parallel": 2,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(start.status, 202, "{}", start.body);
    let start_json = start.json();
    let bulk_id = start_json["bulk_id"].as_str().unwrap().to_string();
    assert!(bulk_id.starts_with("b-"), "{bulk_id}");
    assert_eq!(start_json["workers"], json!(["w-a", "w-b", "w-c"]));

    // Poll GET /api/exec/:id until done.
    let mut snap = Value::Null;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let r = send_http(
            h.admin_addr,
            "GET",
            &format!("/api/exec/{bulk_id}"),
            &[("Authorization", &operator)],
            None,
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
        let body = r.json();
        if body["done"] == true {
            snap = body;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(snap["done"], true, "{snap}");
    assert_eq!(snap["counts"]["ok"], 2, "{snap}");
    assert_eq!(snap["counts"]["failed"], 1, "{snap}");
    assert_eq!(snap["counts"]["timeout"], 0, "{snap}");
    assert_eq!(snap["counts"]["cancelled"], 0, "{snap}");

    let groups = snap["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 2, "{snap}");
    assert_eq!(groups[0]["workers"], json!(["w-a", "w-b"]));
    assert_eq!(groups[0]["status"], "ok");
    assert_eq!(groups[0]["exit_code"], 0);
    assert_eq!(groups[0]["sample"], "cluster-ok\n");
    assert_eq!(groups[1]["workers"], json!(["w-c"]));
    assert_eq!(groups[1]["status"], "failed");
    assert_eq!(groups[1]["exit_code"], 2);
    assert_eq!(groups[1]["sample"], "disk-full\n");

    // GET /api/exec lists the bulk run.
    let list_resp = send_http(
        h.admin_addr,
        "GET",
        "/api/exec",
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(list_resp.status, 200, "{}", list_resp.body);
    let bulks = list_resp.json()["bulks"].as_array().unwrap().clone();
    assert!(
        bulks
            .iter()
            .any(|b| b["id"] == bulk_id && b["done"] == true)
    );

    // SSE stream replays backlog with numeric seq id and includes bulk_done.
    let mut sse_stream = TcpStream::connect(h.admin_addr).await.unwrap();
    let sse_req = format!(
        "GET /api/exec/{bulk_id}/stream HTTP/1.1\r\nHost: {}\r\nAuthorization: {operator}\r\nAccept: text/event-stream\r\n\r\n",
        h.admin_addr
    );
    sse_stream.write_all(sse_req.as_bytes()).await.unwrap();
    let mut sse_reader = BufReader::new(sse_stream);
    let mut header_buf = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = tokio::time::timeout(Duration::from_secs(5), sse_reader.read_line(&mut line))
            .await
            .expect("sse headers timed out")
            .unwrap();
        assert!(n > 0, "sse closed before headers");
        header_buf.extend_from_slice(line.as_bytes());
        if line == "\r\n" || line == "\n" {
            break;
        }
    }
    assert!(
        String::from_utf8_lossy(&header_buf).starts_with("HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&header_buf)
    );

    let mut seen_start = false;
    let mut seen_done = false;
    let mut first_seq_id: Option<String> = None;
    let mut last_seq_id = None;
    let sse_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < sse_deadline && !seen_done {
        line.clear();
        let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_secs(2), sse_reader.read_line(&mut line)).await
        else {
            break;
        };
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if let Some(id_val) = trimmed.strip_prefix("id: ") {
            if first_seq_id.is_none() {
                first_seq_id = Some(id_val.to_string());
            }
            last_seq_id = Some(id_val.to_string());
        } else if let Some(data) = trimmed.strip_prefix("data: ") {
            let ev: Value = serde_json::from_str(data).unwrap();
            match ev["payload"]["kind"].as_str() {
                Some("bulk_start") => seen_start = true,
                Some("bulk_done") => seen_done = true,
                _ => {}
            }
        }
    }
    assert!(
        seen_start && seen_done,
        "start={seen_start} done={seen_done}"
    );
    assert!(
        last_seq_id
            .as_deref()
            .is_some_and(|s| s.parse::<u64>().is_ok()),
        "expected numeric seq id, got {last_seq_id:?}"
    );
    drop(sse_reader);

    // Resume via Last-Event-ID skips bulk_start and replays remaining events up to bulk_done.
    let mut res_stream = TcpStream::connect(h.admin_addr).await.unwrap();
    let res_req = format!(
        "GET /api/exec/{bulk_id}/stream HTTP/1.1\r\nHost: {}\r\nAuthorization: {operator}\r\nAccept: text/event-stream\r\nLast-Event-ID: {}\r\n\r\n",
        h.admin_addr,
        first_seq_id.as_deref().unwrap_or("1"),
    );
    res_stream.write_all(res_req.as_bytes()).await.unwrap();
    let mut res_reader = BufReader::new(res_stream);
    loop {
        line.clear();
        let n = res_reader.read_line(&mut line).await.unwrap();
        assert!(n > 0);
        if line == "\r\n" || line == "\n" {
            break;
        }
    }
    let mut resumed_start = false;
    let mut resumed_done = false;
    let res_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < res_deadline && !resumed_done {
        line.clear();
        let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_secs(2), res_reader.read_line(&mut line)).await
        else {
            break;
        };
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if let Some(data) = trimmed.strip_prefix("data: ") {
            let ev: Value = serde_json::from_str(data).unwrap();
            match ev["payload"]["kind"].as_str() {
                Some("bulk_start") => resumed_start = true,
                Some("bulk_done") => resumed_done = true,
                _ => {}
            }
        }
    }
    assert!(
        !resumed_start && resumed_done,
        "resumed_start={resumed_start} resumed_done={resumed_done}"
    );
    drop(res_reader);

    // Task history record exists with partial status and combined output.
    let hist = send_http(
        h.admin_addr,
        "GET",
        &format!("/api/tasks/{bulk_id}"),
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(hist.status, 200, "{}", hist.body);
    let task = hist.json()["task"].clone();
    assert_eq!(task["status"], "partial");
    assert!(task["exit_code"].is_null());
    // G9 (neon review): Viewer gets `params` redacted; admin still sees the recorded ones.
    assert_eq!(task["params"], json!({ "redacted": true }), "{task}");
    let task_admin = send_http(
        h.admin_addr,
        "GET",
        &format!("/api/tasks/{bulk_id}"),
        &[("Authorization", &format!("Bearer {ADMIN_TOKEN}"))],
        None,
    )
    .await;
    assert_eq!(task_admin.status, 200, "{}", task_admin.body);
    assert_eq!(task_admin.json()["task"]["params"]["max_parallel"], 2);
    assert_eq!(task_admin.json()["task"]["params"]["cwd"], "/srv");

    let out = send_http(
        h.admin_addr,
        "GET",
        &format!("/api/tasks/{bulk_id}/output"),
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(out.status, 200, "{}", out.body);
    assert!(out.body.contains("=== w-a (ok, exit 0) ===\ncluster-ok\n"));
    assert!(
        out.body
            .contains("=== w-c (failed, exit 2) ===\ndisk-full\n")
    );

    // Rerun the history record -> returns 202 { kind: "bulk", bulk_id }.
    let rerun = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/tasks/{bulk_id}/rerun"),
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(rerun.status, 202, "{}", rerun.body);
    let rerun_json = rerun.json();
    assert_eq!(rerun_json["kind"], "bulk");
    let rerun_bulk_id = rerun_json["bulk_id"].as_str().unwrap().to_string();
    assert!(rerun_bulk_id.starts_with("b-"));
    assert_ne!(rerun_bulk_id, bulk_id);

    let mut rerun_snap = Value::Null;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let r = send_http(
            h.admin_addr,
            "GET",
            &format!("/api/exec/{rerun_bulk_id}"),
            &[("Authorization", &operator)],
            None,
        )
        .await;
        if r.status == 200 && r.json()["done"] == true {
            rerun_snap = r.json();
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(rerun_snap["done"], true, "{rerun_snap}");
    assert_eq!(rerun_snap["rerun_of"], bulk_id);
    assert_eq!(rerun_snap["counts"]["ok"], 2);
    assert_eq!(rerun_snap["counts"]["failed"], 1);

    // Audit recorded bulk.exec and bulk.exec.done.
    let au = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?action=bulk.&limit=50",
        &[("Authorization", &root)],
        None,
    )
    .await;
    assert_eq!(au.status, 200, "{}", au.body);
    let recs = au.json()["records"].as_array().unwrap().clone();
    assert!(
        recs.iter()
            .any(|r| r["action"] == "bulk.exec" && r["detail"]["bulk_id"] == bulk_id),
        "{}",
        au.body
    );
    assert!(
        recs.iter()
            .any(|r| r["action"] == "bulk.exec.done" && r["detail"]["bulk_id"] == bulk_id),
        "{}",
        au.body
    );

    for t in fake_workers {
        t.abort();
    }
}

#[tokio::test]
async fn runbooks_crud_rbac_quoting_and_bulk_execution() {
    let h = spawn_harness().await;
    let root = format!("Bearer {ADMIN_TOKEN}");

    let (_, _, wsecret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "w", "role": "worker", "ttl_secs": 3600 }),
    )
    .await;
    let (_, _, viewer_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "rb-viewer", "role": "admin", "admin_level": "viewer", "ttl_secs": 3600 }),
    )
    .await;
    let (_, _, op_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "rb-op", "role": "admin", "admin_level": "operator", "ttl_secs": 3600 }),
    )
    .await;
    let viewer = format!("Bearer {viewer_secret}");
    let operator = format!("Bearer {op_secret}");

    // Connect 2 fake workers that echo back the received shell command in tool_call output.
    let mut fake_workers = Vec::new();
    for id in ["w-rb-1", "w-rb-2"] {
        let (welcome, reader, mut writer) = connect_worker(h.fleet_addr, id, &wsecret).await;
        assert!(welcome.ok);
        let _online = poll_worker_status(h.admin_addr, &root, id, "online")
            .await
            .expect("worker online");
        fake_workers.push(tokio::spawn(async move {
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let result = match msg.get("method").and_then(Value::as_str) {
                    Some("ping") => json!({ "ok": true }),
                    Some("harness/tool_call") => {
                        let cmd = msg["params"]["arguments"]["command"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        json!({ "output": cmd, "isError": false, "exitCode": 0 })
                    }
                    _ => continue,
                };
                let mut s = serde_json::to_string(&json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": result,
                }))
                .unwrap();
                s.push('\n');
                if writer.write_all(s.as_bytes()).await.is_err() {
                    break;
                }
                let _ = writer.flush().await;
            }
        }));
    }

    let create_body = json!({
        "name": "Echo greeting",
        "description": "Echoes a quoted message",
        "command": "echo {{msg}}",
        "params": [
            {
                "name": "msg",
                "label": "Message",
                "required": true
            }
        ],
        "selector": "all",
        "allow_selector_override": false,
        "timeout_ms": 5000,
        "max_parallel": 2
    });

    // Operator and viewer cannot create runbooks (403).
    for auth in [&operator, &viewer] {
        let r = send_http(
            h.admin_addr,
            "POST",
            "/api/runbooks",
            &[("Authorization", auth)],
            Some(&create_body.to_string()),
        )
        .await;
        assert_eq!(r.status, 403, "{}", r.body);
    }

    // Invalid placeholder fails with 400.
    let bad = send_http(
        h.admin_addr,
        "POST",
        "/api/runbooks",
        &[("Authorization", &root)],
        Some(
            &json!({
                "name": "Bad",
                "command": "echo {{unknown}}",
                "params": [],
                "selector": "all",
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(bad.status, 400, "{}", bad.body);

    // Admin creates runbook -> 201.
    let created = send_http(
        h.admin_addr,
        "POST",
        "/api/runbooks",
        &[("Authorization", &root)],
        Some(&create_body.to_string()),
    )
    .await;
    assert_eq!(created.status, 201, "{}", created.body);
    let rb = created.json()["runbook"].clone();
    let rb_id = rb["id"].as_str().unwrap().to_string();
    assert!(rb_id.starts_with("rb_"), "{rb_id}");

    // Viewer can list and get runbooks.
    let list_r = send_http(
        h.admin_addr,
        "GET",
        "/api/runbooks",
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(list_r.status, 200, "{}", list_r.body);
    assert_eq!(list_r.json()["runbooks"].as_array().unwrap().len(), 1);

    let get_r = send_http(
        h.admin_addr,
        "GET",
        &format!("/api/runbooks/{rb_id}"),
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(get_r.status, 200, "{}", get_r.body);
    assert_eq!(get_r.json()["runbook"]["id"], rb_id);

    // Viewer cannot run (403); operator cannot edit or delete (403).
    let viewer_run = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/runbooks/{rb_id}/run"),
        &[("Authorization", &viewer)],
        Some(&json!({ "params": { "msg": "hi" } }).to_string()),
    )
    .await;
    assert_eq!(viewer_run.status, 403, "{}", viewer_run.body);

    let op_put = send_http(
        h.admin_addr,
        "PUT",
        &format!("/api/runbooks/{rb_id}"),
        &[("Authorization", &operator)],
        Some(&create_body.to_string()),
    )
    .await;
    assert_eq!(op_put.status, 403, "{}", op_put.body);

    let op_del = send_http(
        h.admin_addr,
        "DELETE",
        &format!("/api/runbooks/{rb_id}"),
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(op_del.status, 403, "{}", op_del.body);

    // Selector override when allow_selector_override=false -> 403.
    let bad_override = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/runbooks/{rb_id}/run"),
        &[("Authorization", &operator)],
        Some(&json!({ "params": { "msg": "hi" }, "selector": "w-rb-1" }).to_string()),
    )
    .await;
    assert_eq!(bad_override.status, 403, "{}", bad_override.body);

    // Operator runs with shell-injection payload; value is single-quoted safely.
    let payload = "a'; rm -rf / #";
    let expected_cmd = "echo 'a'\\''; rm -rf / #'";
    let run_resp = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/runbooks/{rb_id}/run"),
        &[("Authorization", &operator)],
        Some(&json!({ "params": { "msg": payload } }).to_string()),
    )
    .await;
    assert_eq!(run_resp.status, 202, "{}", run_resp.body);
    let run_json = run_resp.json();
    let bulk_id = run_json["bulk_id"].as_str().unwrap().to_string();
    assert_eq!(run_json["command"], expected_cmd);
    assert_eq!(run_json["workers"], json!(["w-rb-1", "w-rb-2"]));

    // Wait for bulk completion and verify fake workers received the quoted command.
    let mut snap = Value::Null;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let r = send_http(
            h.admin_addr,
            "GET",
            &format!("/api/exec/{bulk_id}"),
            &[("Authorization", &operator)],
            None,
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
        let body = r.json();
        if body["done"] == true {
            snap = body;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(snap["done"], true, "{snap}");
    assert_eq!(snap["counts"]["ok"], 2, "{snap}");
    assert_eq!(snap["groups"][0]["sample"], expected_cmd, "{snap}");

    // History record carries runbook_id and runbook_name.
    let hist = send_http(
        h.admin_addr,
        "GET",
        &format!("/api/tasks/{bulk_id}"),
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(hist.status, 200, "{}", hist.body);
    let task = hist.json()["task"].clone();
    // G9 (neon review): Viewer gets `params` redacted; admin still sees the recorded ones.
    assert_eq!(task["params"], json!({ "redacted": true }), "{task}");
    let task_admin = send_http(
        h.admin_addr,
        "GET",
        &format!("/api/tasks/{bulk_id}"),
        &[("Authorization", &format!("Bearer {ADMIN_TOKEN}"))],
        None,
    )
    .await;
    assert_eq!(task_admin.status, 200, "{}", task_admin.body);
    assert_eq!(task_admin.json()["task"]["params"]["runbook_id"], rb_id);
    assert_eq!(
        task_admin.json()["task"]["params"]["runbook_name"],
        "Echo greeting"
    );

    // Runbook recorded last_bulk_id & last_run_ms.
    let after_run = send_http(
        h.admin_addr,
        "GET",
        &format!("/api/runbooks/{rb_id}"),
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(after_run.status, 200);
    assert_eq!(after_run.json()["runbook"]["last_bulk_id"], bulk_id);
    assert!(after_run.json()["runbook"]["last_run_ms"].is_u64());

    // Audit recorded runbook.create and runbook.run with target id & truncated details.
    let au = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?action=runbook.&limit=50",
        &[("Authorization", &root)],
        None,
    )
    .await;
    assert_eq!(au.status, 200, "{}", au.body);
    let recs = au.json()["records"].as_array().unwrap().clone();
    assert!(
        recs.iter()
            .any(|r| r["action"] == "runbook.create" && r["target"] == rb_id),
        "{}",
        au.body
    );
    assert!(
        recs.iter().any(|r| {
            r["action"] == "runbook.run"
                && r["target"] == rb_id
                && r["detail"]["command"] == expected_cmd
                && r["detail"]["params"]["msg"] == payload
        }),
        "{}",
        au.body
    );

    // Admin can update and delete the runbook.
    let mut updated_body = create_body.clone();
    updated_body["name"] = json!("Echo v2");
    let upd = send_http(
        h.admin_addr,
        "PUT",
        &format!("/api/runbooks/{rb_id}"),
        &[("Authorization", &root)],
        Some(&updated_body.to_string()),
    )
    .await;
    assert_eq!(upd.status, 200, "{}", upd.body);
    assert_eq!(upd.json()["runbook"]["name"], "Echo v2");

    let del = send_http(
        h.admin_addr,
        "DELETE",
        &format!("/api/runbooks/{rb_id}"),
        &[("Authorization", &root)],
        None,
    )
    .await;
    assert_eq!(del.status, 200, "{}", del.body);
    assert_eq!(del.json()["deleted"], true);

    let gone = send_http(
        h.admin_addr,
        "GET",
        &format!("/api/runbooks/{rb_id}"),
        &[("Authorization", &viewer)],
        None,
    )
    .await;
    assert_eq!(gone.status, 404, "{}", gone.body);

    for t in fake_workers {
        t.abort();
    }
}

#[tokio::test]
async fn enroll_endpoint_rbac_command_binding_and_no_secret_in_audit() {
    let h = spawn_harness().await;
    let admin = format!("Bearer {ADMIN_TOKEN}");

    let op_tok = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &admin)],
        Some(
            &json!({ "name": "op", "role": "admin", "admin_level": "operator", "ttl_secs": 3600 })
                .to_string(),
        ),
    )
    .await;
    assert_eq!(op_tok.status, 201);
    let operator = format!("Bearer {}", op_tok.json()["secret"].as_str().unwrap());

    // Operator cannot create enrollment tokens.
    let forbidden = send_http(
        h.admin_addr,
        "POST",
        "/api/enroll",
        &[("Authorization", &operator)],
        Some(&json!({ "name": "edge-1", "tags": ["edge", "gpu"] }).to_string()),
    )
    .await;
    assert_eq!(forbidden.status, 403, "{}", forbidden.body);

    // Invalid tag is rejected like PATCH /api/workers/:id.
    let bad_tag = send_http(
        h.admin_addr,
        "POST",
        "/api/enroll",
        &[("Authorization", &admin)],
        Some(&json!({ "name": "bad-tag", "tags": ["bad tag"] }).to_string()),
    )
    .await;
    assert_eq!(bad_tag.status, 400, "{}", bad_tag.body);

    // Admin creates enrollment/activation token -> 201 with secret, one-line --activation-token command, expires_at.
    let created = send_http(
        h.admin_addr,
        "POST",
        "/api/enroll",
        &[("Authorization", &admin)],
        Some(&json!({ "name": "edge-1", "ttl_secs": 300, "tags": ["edge", "gpu"] }).to_string()),
    )
    .await;
    assert_eq!(created.status, 201, "{}", created.body);
    let body = created.json();
    let token_id = body["token"]["id"].as_str().unwrap().to_string();
    let secret = body["secret"].as_str().unwrap().to_string();
    let command = body["command"].as_str().unwrap().to_string();
    assert!(secret.starts_with("mht_"), "{secret}");
    assert_eq!(body["token"]["enroll"], true);
    assert_eq!(body["token"]["activation"], true);
    assert_eq!(body["token"]["max_uses"], 1);
    assert_eq!(body["token"]["remaining_uses"], 1);
    assert!(body["token"]["bound_worker"].is_null());
    assert!(body["expires_at"].is_u64());
    assert_eq!(body["expires_at"], body["token"]["expires_at"]);
    assert!(
        command.starts_with(&format!(
            "mini_harness worker --server {} --activation-token {secret}",
            h.fleet_addr
        )),
        "{command}"
    );
    assert!(command.contains(" --tag edge --tag gpu"), "{command}");
    assert!(!command.contains('\n'), "{command}");

    // Legacy worker connects using the enrollment secret -> binds bound_worker and clears expires_at.
    let (welcome, _r, _w) = connect_worker(h.fleet_addr, "edge-node-1", &secret).await;
    assert!(welcome.ok, "{welcome:?}");

    let tokens = send_http(
        h.admin_addr,
        "GET",
        "/api/tokens",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    assert_eq!(tokens.status, 200);
    let tok_entry = tokens.json()["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == token_id)
        .unwrap()
        .clone();
    assert_eq!(tok_entry["enroll"], true);
    assert_eq!(tok_entry["bound_worker"], "edge-node-1");
    assert!(tok_entry["expires_at"].is_null());

    // A second worker id using the same enrollment token is rejected.
    let (welcome2, _r2, _w2) = connect_worker(h.fleet_addr, "edge-node-2", &secret).await;
    assert!(!welcome2.ok);
    assert_eq!(welcome2.error.as_deref(), Some("unauthorized"));

    // G13 Ed25519 activation via POST /api/enroll consumes 1 use and audits worker.activated without secret.
    let created_act = send_http(
        h.admin_addr,
        "POST",
        "/api/enroll",
        &[("Authorization", &admin)],
        Some(&json!({ "name": "edge-act", "ttl_secs": 300, "tags": ["edge"] }).to_string()),
    )
    .await;
    assert_eq!(created_act.status, 201, "{}", created_act.body);
    let act_body = created_act.json();
    let act_token_id = act_body["token"]["id"].as_str().unwrap().to_string();
    let act_secret = act_body["secret"].as_str().unwrap().to_string();
    assert_eq!(act_body["token"]["activation"], true);
    assert_eq!(act_body["token"]["max_uses"], 1);
    assert_eq!(act_body["token"]["remaining_uses"], 1);

    let (pkcs8, pubkey) = mini_harness::fleet::identity::generate_ed25519_keypair().unwrap();
    let pkcs8_b64 = b64_encode(&pkcs8);
    let pubkey_b64 = b64_encode(&pubkey);
    let (act_welcome, _act_r, _act_w) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: mini_harness::fleet::proto::WORKER_AUTH_ACTIVATE,
            worker_id: "temp",
            worker_name: Some("edge-act"),
            hostname: "edgehost",
            token: Some(&act_secret),
            pubkey_b64: &pubkey_b64,
            pkcs8_b64: &pkcs8_b64,
            new_pubkey_b64: None,
            tags: vec!["edge".to_string()],
            nonce: "n-enroll-act",
        },
    )
    .await;
    assert!(act_welcome.ok, "{act_welcome:?}");
    let act_wid = act_welcome.worker_id.unwrap();

    // Audit contains token.enroll, worker.enrolled, and worker.activated, and NEVER any secret.
    let audit = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?limit=100",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    assert_eq!(audit.status, 200);
    assert!(
        !audit.body.contains(&secret) && !audit.body.contains(&act_secret),
        "secret leaked in audit: {}",
        audit.body
    );
    assert!(
        !audit.body.contains("mht_"),
        "mht_ prefix leaked in audit: {}",
        audit.body
    );
    let recs = audit.json()["records"].as_array().unwrap().clone();
    assert!(
        recs.iter()
            .any(|r| r["action"] == "token.enroll" && r["detail"]["token_id"] == token_id)
    );
    assert!(recs.iter().any(|r| {
        r["action"] == "worker.enrolled"
            && r["detail"]["token_id"] == token_id
            && r["detail"]["worker"] == "edge-node-1"
    }));
    assert!(recs.iter().any(|r| {
        r["action"] == "worker.activated"
            && r["detail"]["token_id"] == act_token_id
            && r["detail"]["worker"] == act_wid
    }));
}

#[tokio::test]
async fn pending_approval_admin_endpoints_and_rbac() {
    let tempdir = TempDir::new().unwrap();
    let token_path = tempdir.path().join("tokens.json");
    let fleet_cfg = FleetServerConfig {
        token_store_path: Some(token_path),
        heartbeat: Duration::from_secs(30),
        ping_timeout: Duration::from_secs(5),
        require_worker_approval: true,
        ..Default::default()
    };
    let state = Arc::new(FleetState::try_new(fleet_cfg.clone(), None).unwrap());
    let core: AdminCore = state.admin_core();

    let fleet_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fleet_addr = fleet_listener.local_addr().unwrap();
    let srv_cfg = ServerConfig {
        listen: fleet_addr.to_string(),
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
    let fleet_task = tokio::spawn(async move {
        let _ = serve_with_listener(fleet_listener, srv_cfg, state).await;
    });

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let admin_cfg = AdminServerConfig {
        listen: admin_addr.to_string(),
        admin_token: Some(ADMIN_TOKEN.to_string()),
        extra_hosts: Vec::new(),
        tls: None,
        insecure_non_loopback: false,
        agent_cfg: AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: Some("cat".to_string()),
            fleet_addr: fleet_addr.to_string(),
            fleet_tls: None,
            autoapprove: false,
            ..AdminAgentConfig::default()
        },
        rate_limit_rpm: None,
    };
    let agent = AdminAgent::new(core.clone(), admin_cfg.agent_cfg.clone());
    let admin_task = tokio::spawn(async move {
        let _ = serve_admin_with_listener(admin_listener, admin_cfg, core, agent).await;
    });

    let admin = format!("Bearer {ADMIN_TOKEN}");
    let op_tok = send_http(
        admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &admin)],
        Some(
            &json!({ "name": "op", "role": "admin", "admin_level": "operator", "ttl_secs": 3600 })
                .to_string(),
        ),
    )
    .await;
    let operator = format!("Bearer {}", op_tok.json()["secret"].as_str().unwrap());
    let wk_tok = send_http(
        admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &admin)],
        Some(&json!({ "name": "wk", "role": "worker", "ttl_secs": 3600 }).to_string()),
    )
    .await;
    let wk_secret = wk_tok.json()["secret"].as_str().unwrap().to_string();

    // Unknown worker gets pending_approval.
    let (w1, _r1, _w1) = connect_worker(fleet_addr, "pend-1", &wk_secret).await;
    assert!(!w1.ok);
    assert_eq!(w1.error.as_deref(), Some("pending_approval"));

    // Operator cannot approve or reject.
    let op_app = send_http(
        admin_addr,
        "POST",
        "/api/workers/pend-1/approve",
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(op_app.status, 403);
    let op_rej = send_http(
        admin_addr,
        "POST",
        "/api/workers/pend-1/reject",
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(op_rej.status, 403);

    // Admin approves pend-1 -> worker connects.
    let app_resp = send_http(
        admin_addr,
        "POST",
        "/api/workers/pend-1/approve",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    assert_eq!(app_resp.status, 200, "{}", app_resp.body);
    assert_eq!(app_resp.json()["worker"]["approved"], true);
    let (w1_ok, _r1b, _w1b) = connect_worker(fleet_addr, "pend-1", &wk_secret).await;
    assert!(w1_ok.ok, "{w1_ok:?}");

    // Another pending worker -> admin rejects it -> removed from inventory.
    let (w2, _r2, _w2) = connect_worker(fleet_addr, "pend-2", &wk_secret).await;
    assert_eq!(w2.error.as_deref(), Some("pending_approval"));
    let rej_resp = send_http(
        admin_addr,
        "POST",
        "/api/workers/pend-2/reject",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    assert_eq!(rej_resp.status, 200, "{}", rej_resp.body);
    assert_eq!(rej_resp.json()["rejected"], true);

    let workers_resp = send_http(
        admin_addr,
        "GET",
        "/api/workers",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    let ids: Vec<String> = workers_resp.json()["workers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].as_str().unwrap().to_string())
        .collect();
    assert!(ids.contains(&"pend-1".to_string()));
    assert!(!ids.contains(&"pend-2".to_string()));

    let audit = send_http(
        admin_addr,
        "GET",
        "/api/audit?action=worker.",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    let recs = audit.json()["records"].as_array().unwrap().clone();
    assert!(
        recs.iter()
            .any(|r| r["action"] == "worker.approve" && r["target"] == "pend-1")
    );
    assert!(
        recs.iter()
            .any(|r| r["action"] == "worker.reject" && r["target"] == "pend-2")
    );

    admin_task.abort();
    fleet_task.abort();
}

#[tokio::test]
async fn lists_and_downloads_archived_recording_with_admin_bearer() {
    let tempdir = TempDir::new().unwrap();
    let recordings_dir = tempdir.path().join("recordings");
    std::fs::create_dir(&recordings_dir).unwrap();

    let rec_id = "shell-fixture-1";
    let filename = format!("{rec_id}.cast");
    let cast = concat!(
        "{\"version\":2,\"width\":100,\"height\":35}\n",
        "[0.1,\"o\",\"recorded output\\n\"]\n",
    );
    std::fs::write(recordings_dir.join(&filename), cast).unwrap();
    let record = json!({
        "id": rec_id,
        "shell_id": "shell-fixture",
        "worker": "w-rec-a",
        "actor": "legacy-admin",
        "started_ms": 1700000000000_u64,
        "duration_ms": 100,
        "bytes": cast.len(),
        "width": 100,
        "height": 35,
        "file": filename,
        "truncated": false,
        "input_recorded": false,
    });
    std::fs::write(recordings_dir.join("index.jsonl"), format!("{record}\n")).unwrap();

    let h = spawn_harness_with_agent_cmd(tempdir, "cat".to_string()).await;
    let admin = format!("Bearer {ADMIN_TOKEN}");
    let admin_headers = [("Authorization", admin.as_str())];
    let (created, _, operator_secret) = api_create(
        h.admin_addr,
        &admin,
        json!({ "name": "recordings-operator", "role": "admin", "admin_level": "operator", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(created.status, 201);
    let operator = format!("Bearer {operator_secret}");

    let list = send_http(
        h.admin_addr,
        "GET",
        "/api/recordings?worker=w-rec-a&limit=10",
        &admin_headers,
        None,
    )
    .await;
    assert_eq!(list.status, 200, "{}", list.body);
    let document = list.json();
    let recordings = document["recordings"].as_array().unwrap();
    assert_eq!(recordings.len(), 1);
    assert_eq!(recordings[0]["id"], rec_id);
    assert_eq!(recordings[0]["shell_id"], "shell-fixture");
    assert_eq!(recordings[0]["worker"], "w-rec-a");
    assert_eq!(recordings[0]["width"], 100);
    assert_eq!(recordings[0]["height"], 35);
    assert_eq!(recordings[0]["truncated"], false);
    assert_eq!(recordings[0]["input_recorded"], false);

    let download_path = format!("/api/recordings/{rec_id}");
    for path in ["/api/recordings", download_path.as_str()] {
        let anon = send_http(h.admin_addr, "GET", path, &[], None).await;
        assert_eq!(anon.status, 401);
        let denied = send_http(
            h.admin_addr,
            "GET",
            path,
            &[("Authorization", &operator)],
            None,
        )
        .await;
        assert_eq!(denied.status, 403);
    }

    let dl = send_http(h.admin_addr, "GET", &download_path, &admin_headers, None).await;
    assert_eq!(dl.status, 200, "{}", dl.body);
    assert_eq!(dl.header("content-type"), Some("application/x-asciicast"));
    assert_eq!(
        dl.header("content-disposition"),
        Some(format!("attachment; filename=\"{filename}\"").as_str())
    );
    assert_eq!(dl.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(dl.body, cast);

    for path in [
        "/api/recordings/..%2fetc%2fpasswd",
        "/api/recordings/../etc/passwd",
        "/api/recordings/..",
    ] {
        let invalid = send_http(h.admin_addr, "GET", path, &admin_headers, None).await;
        assert!(
            matches!(invalid.status, 400 | 404),
            "{path} -> {}",
            invalid.status
        );
    }
    let missing = send_http(
        h.admin_addr,
        "GET",
        "/api/recordings/missing",
        &admin_headers,
        None,
    )
    .await;
    assert_eq!(missing.status, 404);

    let audit = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?action=recording.download",
        &admin_headers,
        None,
    )
    .await;
    assert_eq!(audit.status, 200);
    assert!(!audit.body.contains("recorded output"));
    let document = audit.json();
    let records = document["records"].as_array().unwrap();
    assert!(records.iter().any(|r| {
        r["action"] == "recording.download"
            && r["outcome"] == "ok"
            && r["target"] == rec_id
            && r["actor"]["role"] == "admin_bearer"
            && r["detail"]["bytes"] == cast.len()
    }));
}

#[tokio::test]
async fn worker_introspect_logs_processes_and_kill_rbac_and_audit() {
    use std::sync::Mutex;

    let h = spawn_harness().await;
    let admin = format!("Bearer {ADMIN_TOKEN}");
    let viewer_tok = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &admin)],
        Some(
            &json!({ "name": "viewer-intro", "role": "admin", "admin_level": "viewer", "ttl_secs": 3600 })
                .to_string(),
        ),
    )
    .await;
    let viewer = format!("Bearer {}", viewer_tok.json()["secret"].as_str().unwrap());
    let op_tok = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &admin)],
        Some(
            &json!({ "name": "op-intro", "role": "admin", "admin_level": "operator", "ttl_secs": 3600 }).to_string(),
        ),
    )
    .await;
    let operator = format!("Bearer {}", op_tok.json()["secret"].as_str().unwrap());

    let wk_tok = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &admin)],
        Some(&json!({ "name": "wk", "role": "worker", "ttl_secs": 3600 }).to_string()),
    )
    .await;
    let wk_secret = wk_tok.json()["secret"].as_str().unwrap().to_string();

    // w-intro advertises introspect=true; w-old advertises introspect=false.
    let (w_intro, reader_intro, mut writer_intro) =
        connect_worker_with_caps(h.fleet_addr, "w-intro", &wk_secret, true, true).await;
    assert!(w_intro.ok);
    let (w_old, reader_old, mut writer_old) =
        connect_worker_with_caps(h.fleet_addr, "w-old", &wk_secret, false, false).await;
    assert!(w_old.ok);

    let kill_calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let kill_calls_c = Arc::clone(&kill_calls);
    let intro_task = tokio::spawn(async move {
        let mut lines = reader_intro.lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let method = msg.get("method").and_then(Value::as_str);
            let id = msg.get("id").cloned();
            let Some(id) = id else { continue };
            let result = match method {
                Some("ping") => json!({ "ok": true }),
                Some("worker/logs") => {
                    let since = msg.pointer("/params/since_ts_ms").and_then(Value::as_u64);
                    let mut all = vec![
                        json!({ "ts_ms": 100, "level": "info", "msg": "connected" }),
                        json!({ "ts_ms": 200, "level": "warn", "msg": "slow ping" }),
                    ];
                    if let Some(s) = since {
                        all.retain(|l| l["ts_ms"].as_u64().unwrap() > s);
                    }
                    json!({ "lines": all })
                }
                Some("worker/processes") => json!({
                    "processes": [
                        {
                            "kind": "exec",
                            "id": "e-1",
                            "started_ms": 1000,
                            "pid": null,
                            "summary": "sleep 30"
                        },
                        {
                            "kind": "shell",
                            "id": "s-1",
                            "started_ms": 2000,
                            "pid": 4321,
                            "summary": "bwrap"
                        }
                    ]
                }),
                Some("worker/kill") => {
                    let kind = msg["params"]["kind"].as_str().unwrap_or("").to_string();
                    let pid = msg["params"]["id"].as_str().unwrap_or("").to_string();
                    kill_calls_c.lock().unwrap().push((kind, pid));
                    json!({ "killed": true })
                }
                _ => continue,
            };
            let mut s = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            }))
            .unwrap();
            s.push('\n');
            if writer_intro.write_all(s.as_bytes()).await.is_err() {
                break;
            }
            let _ = writer_intro.flush().await;
        }
    });

    let old_task = tokio::spawn(async move {
        let mut lines = reader_old.lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("method").and_then(Value::as_str) == Some("ping")
                && let Some(id) = msg.get("id").cloned()
            {
                let mut s = serde_json::to_string(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "ok": true },
                }))
                .unwrap();
                s.push('\n');
                if writer_old.write_all(s.as_bytes()).await.is_err() {
                    break;
                }
                let _ = writer_old.flush().await;
            }
        }
    });

    poll_worker_status(h.admin_addr, &admin, "w-intro", "online")
        .await
        .unwrap();
    poll_worker_status(h.admin_addr, &admin, "w-old", "online")
        .await
        .unwrap();

    // Inventory exposes introspect accurately.
    let inv = send_http(
        h.admin_addr,
        "GET",
        "/api/workers",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    assert_eq!(inv.status, 200);
    let workers_arr = inv.json()["workers"].as_array().unwrap().clone();
    assert_eq!(
        workers_arr.iter().find(|w| w["id"] == "w-intro").unwrap()["introspect"],
        true
    );
    assert_eq!(
        workers_arr.iter().find(|w| w["id"] == "w-old").unwrap()["introspect"],
        false
    );

    // Offline worker -> 404.
    for (method, path, body) in [
        ("GET", "/api/workers/w-offline/logs", None),
        ("GET", "/api/workers/w-offline/processes", None),
        (
            "POST",
            "/api/workers/w-offline/processes/kill",
            Some(r#"{"kind":"exec","id":"e-1"}"#),
        ),
    ] {
        let r = send_http(
            h.admin_addr,
            method,
            path,
            &[("Authorization", &admin)],
            body,
        )
        .await;
        assert_eq!(r.status, 404, "{method} {path}: {}", r.body);
    }

    // Old worker lacking caps.introspect -> 409.
    for (method, path, body) in [
        ("GET", "/api/workers/w-old/logs", None),
        ("GET", "/api/workers/w-old/processes", None),
        (
            "POST",
            "/api/workers/w-old/processes/kill",
            Some(r#"{"kind":"exec","id":"e-1"}"#),
        ),
    ] {
        let r = send_http(
            h.admin_addr,
            method,
            path,
            &[("Authorization", &admin)],
            body,
        )
        .await;
        assert_eq!(r.status, 409, "{method} {path}: {}", r.body);
    }

    // Viewer -> 403 for all three endpoints.
    for (method, path, body) in [
        ("GET", "/api/workers/w-intro/logs", None),
        ("GET", "/api/workers/w-intro/processes", None),
        (
            "POST",
            "/api/workers/w-intro/processes/kill",
            Some(r#"{"kind":"exec","id":"e-1"}"#),
        ),
    ] {
        let r = send_http(
            h.admin_addr,
            method,
            path,
            &[("Authorization", &viewer)],
            body,
        )
        .await;
        assert_eq!(r.status, 403, "{method} {path}: {}", r.body);
    }

    // Operator can read logs (with since/limit), list processes, and kill exec.
    let logs = send_http(
        h.admin_addr,
        "GET",
        "/api/workers/w-intro/logs?since=100&limit=50",
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(logs.status, 200, "{}", logs.body);
    let lines = logs.json()["lines"].as_array().unwrap().clone();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["msg"], "slow ping");

    let procs = send_http(
        h.admin_addr,
        "GET",
        "/api/workers/w-intro/processes",
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(procs.status, 200, "{}", procs.body);
    assert_eq!(procs.json()["processes"].as_array().unwrap().len(), 2);

    let op_kill_exec = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-intro/processes/kill",
        &[("Authorization", &operator)],
        Some(r#"{"kind":"exec","id":"e-1"}"#),
    )
    .await;
    assert_eq!(op_kill_exec.status, 200, "{}", op_kill_exec.body);
    assert_eq!(op_kill_exec.json()["killed"], true);

    // Operator killing a shell -> 403 (worker never called).
    let op_kill_shell = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-intro/processes/kill",
        &[("Authorization", &operator)],
        Some(r#"{"kind":"shell","id":"s-1"}"#),
    )
    .await;
    assert_eq!(op_kill_shell.status, 403, "{}", op_kill_shell.body);

    // Admin killing a shell -> 200.
    let admin_kill_shell = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-intro/processes/kill",
        &[("Authorization", &admin)],
        Some(r#"{"kind":"shell","id":"s-1"}"#),
    )
    .await;
    assert_eq!(admin_kill_shell.status, 200, "{}", admin_kill_shell.body);
    assert_eq!(admin_kill_shell.json()["killed"], true);

    assert_eq!(
        *kill_calls.lock().unwrap(),
        vec![
            ("exec".to_string(), "e-1".to_string()),
            ("shell".to_string(), "s-1".to_string()),
        ]
    );

    // Audit recorded worker.process.kill with kind and id.
    let audit = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?action=worker.process.kill&limit=20",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    assert_eq!(audit.status, 200);
    let recs = audit.json()["records"].as_array().unwrap().clone();
    assert!(recs.iter().any(|r| {
        r["action"] == "worker.process.kill"
            && r["target"] == "w-intro"
            && r["outcome"] == "ok"
            && r["detail"]["kind"] == "exec"
            && r["detail"]["id"] == "e-1"
            && r["detail"]["killed"] == true
    }));
    assert!(recs.iter().any(|r| {
        r["action"] == "worker.process.kill"
            && r["target"] == "w-intro"
            && r["outcome"] == "denied"
            && r["detail"]["kind"] == "shell"
            && r["detail"]["id"] == "s-1"
    }));
    assert!(recs.iter().any(|r| {
        r["action"] == "worker.process.kill"
            && r["target"] == "w-intro"
            && r["outcome"] == "ok"
            && r["detail"]["kind"] == "shell"
            && r["detail"]["id"] == "s-1"
            && r["detail"]["killed"] == true
    }));

    intro_task.abort();
    old_task.abort();
    drop(h);
}

#[tokio::test]
async fn worker_sessions_http_endpoints_bearer_and_audit() {
    let h = spawn_harness().await;
    let admin = format!("Bearer {ADMIN_TOKEN}");

    let tok_resp = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(&json!({ "name": "sess-worker", "role": "worker", "ttl_secs": 3600 }).to_string()),
    )
    .await;
    assert_eq!(tok_resp.status, 201);
    let w_secret = tok_resp.json()["secret"].as_str().unwrap().to_string();

    // Connect a worker with sessions=true (using RpcClient after handshake).
    let stream = TcpStream::connect(h.fleet_addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let hello = WorkerHello {
        msg_type: "worker_hello".to_string(),
        proto: FLEET_PROTO_VERSION,
        token: Some(w_secret),
        id: "w-sess-e2e".to_string(),
        nonce: "n-sess-e2e".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        hostname: "h".to_string(),
        cwd: "/tmp".to_string(),
        tags: vec![],
        permission: "auto-read".to_string(),
        allow_outside_workspace: true,
        caps: WorkerCaps {
            tools: vec!["read".to_string()],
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
            sessions: true,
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
    let mut welcome_line = String::new();
    reader.read_line(&mut welcome_line).await.unwrap();
    let welcome: Welcome = serde_json::from_str(welcome_line.trim()).unwrap();
    assert!(welcome.ok);

    let active_tid = Arc::new(std::sync::Mutex::new(Option::<String>::None));
    let active_tid_clone = Arc::clone(&active_tid);
    let cancelled_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancelled_clone = Arc::clone(&cancelled_flag);
    let (rpc, mut req_rx, _notif_rx) =
        mini_harness::rpc::RpcClient::spawn_with_limit(reader, w, 4 * 1024 * 1024);
    let rpc_clone = rpc.clone();
    let worker_task = tokio::spawn(async move {
        while let Some(req) = req_rx.recv().await {
            match req.method.as_str() {
                "sessions/list" => {
                    let tid = active_tid_clone.lock().unwrap().clone();
                    let _ = req
                        .responder
                        .ok(json!({
                            "sessions": [{
                                "session_id": "sess:abc",
                                "backend": "agy",
                                "agent_name": "Agy",
                                "model": "gemini-4",
                                "updated_at_secs": 1700000000u64,
                                "turn_count": 2,
                                "preview": "hello",
                                "active_task_id": tid,
                            }]
                        }))
                        .await;
                }
                "sessions/history" => {
                    let _ = req
                        .responder
                        .ok(json!({
                            "session_id": "sess:abc",
                            "entries": [
                                { "kind": "meta", "backend": "agy", "agent_name": "Agy", "model": "gemini-4", "created_at_secs": 1 },
                                { "kind": "turn", "role": "user", "text": "SECRET_SENTINEL_DO_NOT_AUDIT", "ts_secs": 2 }
                            ],
                            "truncated": false,
                            "total_entries": 2
                        }))
                        .await;
                }
                "fleet/run_task" => {
                    let tid = req.params["task_id"].as_str().unwrap().to_string();
                    *active_tid_clone.lock().unwrap() = Some(tid);
                    let _ = req.responder.ok(json!({ "accepted": true })).await;
                }
                "fleet/cancel" => {
                    cancelled_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                    let tid = req.params["task_id"].as_str().unwrap().to_string();
                    *active_tid_clone.lock().unwrap() = None;
                    let _ = req.responder.ok(json!({})).await;
                    let _ = rpc_clone
                        .notify(
                            "fleet/task_done",
                            json!({
                                "task_id": tid,
                                "stop_reason": "cancelled",
                                "error": "task cancelled",
                                "duration_ms": 5
                            }),
                        )
                        .await;
                }
                _ => {
                    let _ = req.responder.ok(json!({})).await;
                }
            }
        }
    });

    // Inventory exposes sessions: true.
    let inv = send_http(
        h.admin_addr,
        "GET",
        "/api/workers",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    assert_eq!(inv.status, 200);
    let w_view = inv.json()["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == "w-sess-e2e")
        .unwrap()
        .clone();
    assert_eq!(w_view["sessions"], true);

    // GET /api/workers/:id/sessions
    let list = send_http(
        h.admin_addr,
        "GET",
        "/api/workers/w-sess-e2e/sessions",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    assert_eq!(list.status, 200);
    assert_eq!(list.json()["sessions"][0]["session_id"], "sess:abc");

    // GET /api/workers/:id/sessions/:sid (percent-decoded, invalid rejected with 400)
    let bad = send_http(
        h.admin_addr,
        "GET",
        "/api/workers/w-sess-e2e/sessions/a..b",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    assert_eq!(bad.status, 400);

    let hist = send_http(
        h.admin_addr,
        "GET",
        "/api/workers/w-sess-e2e/sessions/sess%3Aabc",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    assert_eq!(hist.status, 200);
    assert_eq!(hist.json()["entries"].as_array().unwrap().len(), 2);

    let anon = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-sess-e2e/sessions/sess%3Aabc/terminate",
        &[],
        Some("{}"),
    )
    .await;
    assert_eq!(anon.status, 401);

    // Bearer terminate before resume -> 404 session is not running.
    let term_404 = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-sess-e2e/sessions/sess%3Aabc/terminate",
        &[("Authorization", &admin)],
        Some("{}"),
    )
    .await;
    assert_eq!(term_404.status, 404);

    // Resume via bearer -> 202 task_id, then terminate -> 200 cancelled=true.
    let resumed = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-sess-e2e/sessions/sess%3Aabc/resume",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(&json!({ "text": "continue work" }).to_string()),
    )
    .await;
    assert_eq!(resumed.status, 202);
    let task_id = resumed.json()["task_id"].as_str().unwrap().to_string();

    let terminated = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-sess-e2e/sessions/sess%3Aabc/terminate",
        &[("Authorization", &admin)],
        Some("{}"),
    )
    .await;
    assert_eq!(terminated.status, 200);
    assert_eq!(terminated.json()["cancelled"], true);
    assert_eq!(terminated.json()["task_id"], task_id);

    // Audit includes session.history.view (without transcript contents), session.resume, session.terminate.
    let audit = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?limit=50",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    let audit_str = serde_json::to_string(&audit.json()).unwrap();
    assert!(!audit_str.contains("SECRET_SENTINEL_DO_NOT_AUDIT"));
    let recs = audit.json()["records"].as_array().unwrap().clone();
    let hv = recs
        .iter()
        .find(|r| r["action"] == "session.history.view" && r["outcome"] == "ok")
        .expect("session.history.view audit");
    assert_eq!(hv["target"], "w-sess-e2e");
    assert_eq!(hv["detail"]["session_id"], "sess:abc");
    assert_eq!(hv["detail"]["entries"], 2);
    assert_eq!(hv["detail"]["truncated"], false);
    assert!(
        recs.iter()
            .any(|r| r["action"] == "session.resume" && r["detail"]["session_id"] == "sess:abc")
    );
    assert!(
        recs.iter()
            .any(|r| r["action"] == "session.terminate" && r["detail"]["session_id"] == "sess:abc")
    );

    worker_task.abort();
    drop(rpc);
    drop(h);
}

#[tokio::test]
async fn worker_files_http_endpoints_rbac_and_audit() {
    let h = spawn_harness().await;
    let admin = format!("Bearer {ADMIN_TOKEN}");

    // Create an operator token and a worker token.
    let op_resp = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(
            &json!({ "name": "op", "role": "admin", "admin_level": "operator", "ttl_secs": 3600 })
                .to_string(),
        ),
    )
    .await;
    assert_eq!(op_resp.status, 201);
    let operator = format!("Bearer {}", op_resp.json()["secret"].as_str().unwrap());

    let tok_resp = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(&json!({ "name": "file-worker", "role": "worker", "ttl_secs": 3600 }).to_string()),
    )
    .await;
    assert_eq!(tok_resp.status, 201);
    let w_secret = tok_resp.json()["secret"].as_str().unwrap().to_string();

    // Connect worker with files=true and upload=true.
    let stream = TcpStream::connect(h.fleet_addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let hello = WorkerHello {
        msg_type: "worker_hello".to_string(),
        proto: FLEET_PROTO_VERSION,
        token: Some(w_secret),
        id: "w-files-e2e".to_string(),
        nonce: "n-files-e2e".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        hostname: "h".to_string(),
        cwd: "/tmp".to_string(),
        tags: vec![],
        permission: "auto-read".to_string(),
        allow_outside_workspace: false,
        caps: WorkerCaps {
            tools: vec!["ls".to_string(), "read".to_string(), "edit".to_string()],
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
            files: true,
            upload: true,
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
    let mut welcome_line = String::new();
    reader.read_line(&mut welcome_line).await.unwrap();
    let welcome: Welcome = serde_json::from_str(welcome_line.trim()).unwrap();
    assert!(welcome.ok);

    let (rpc, mut req_rx, _notif_rx) =
        mini_harness::rpc::RpcClient::spawn_with_limit(reader, w, 4 * 1024 * 1024);
    let download_payload = b"downloaded-file-bytes".to_vec();
    let download_sha = digest_hex(&ring::digest::digest(
        &ring::digest::SHA256,
        &download_payload,
    ));
    let dl_bytes_clone = download_payload.clone();
    let dl_sha_clone = download_sha.clone();
    let worker_task = tokio::spawn(async move {
        while let Some(req) = req_rx.recv().await {
            match req.method.as_str() {
                "files/list" => {
                    let p = req.params["path"].as_str().unwrap_or("");
                    let _ = req
                        .responder
                        .ok(json!({
                            "path": p,
                            "entries": [{ "name": "hello\"bad.txt", "kind": "file", "size": 21, "mtime_secs": 100 }],
                            "truncated": false
                        }))
                        .await;
                }
                "files/stat" => {
                    let _ = req
                        .responder
                        .ok(json!({
                            "path": "sub/hello\"bad.txt",
                            "kind": "file",
                            "size": dl_bytes_clone.len(),
                            "mtime_secs": 100,
                            "sha256": dl_sha_clone,
                        }))
                        .await;
                }
                "files/read" => {
                    let _ = req
                        .responder
                        .ok(json!({
                            "b64": b64_encode(&dl_bytes_clone),
                            "offset": 0,
                            "len": dl_bytes_clone.len(),
                            "eof": true,
                            "size": dl_bytes_clone.len(),
                        }))
                        .await;
                }
                "files/write" => {
                    let final_chunk = req.params["final_chunk"].as_bool().unwrap_or(false);
                    if final_chunk {
                        let _ = req
                            .responder
                            .ok(json!({
                                "path": req.params["path"],
                                "size": req.params["total_size"],
                                "sha256": req.params["sha256"],
                            }))
                            .await;
                    } else {
                        let _ = req.responder.ok(json!({ "ok": true, "offset": 4 })).await;
                    }
                }
                _ => {
                    let _ = req.responder.ok(json!({})).await;
                }
            }
        }
    });

    // Inventory exposes files=true, upload=true.
    let inv = send_http(
        h.admin_addr,
        "GET",
        "/api/workers",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    let w_view = inv.json()["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == "w-files-e2e")
        .unwrap()
        .clone();
    assert_eq!(w_view["files"], true);
    assert_eq!(w_view["upload"], true);

    // Operator can list & download.
    let list = send_http(
        h.admin_addr,
        "GET",
        "/api/workers/w-files-e2e/files?path=sub%2Fdir",
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(list.status, 200);
    assert_eq!(list.json()["path"], "sub/dir");

    let dl = send_http(
        h.admin_addr,
        "GET",
        "/api/workers/w-files-e2e/files/download?path=sub%2Fhello%22bad.txt",
        &[("Authorization", &operator)],
        None,
    )
    .await;
    assert_eq!(dl.status, 200);
    assert_eq!(dl.body.as_bytes(), download_payload.as_slice());
    assert_eq!(dl.header("x-content-sha256"), Some(download_sha.as_str()));
    assert_eq!(dl.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(
        dl.header("content-disposition"),
        Some("attachment; filename=\"hellobad.txt\"")
    );

    // Operator is denied upload (RBAC 403).
    let op_up = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-files-e2e/files/upload",
        &[
            ("Authorization", &operator),
            ("Content-Type", "application/json"),
        ],
        Some(
            &json!({
                "upload_id": "up1",
                "path": "a.txt",
                "offset": 0,
                "b64": b64_encode(b"hi"),
                "final_chunk": true,
                "sha256": "0".repeat(64),
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(op_up.status, 403);

    // Bearer admin multi-chunk upload: intermediate chunk NOT audited, final chunk IS audited without b64.
    let b64_secret = b64_encode(b"CHUNK_SECRET_DATA");
    let up1 = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-files-e2e/files/upload",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(
            &json!({
                "upload_id": "up3",
                "path": "out.txt",
                "offset": 0,
                "b64": b64_secret,
                "final_chunk": false,
                "total_size": 10,
                "overwrite": true,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(up1.status, 200);

    let up2 = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/w-files-e2e/files/upload",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(
            &json!({
                "upload_id": "up3",
                "path": "out.txt",
                "offset": 4,
                "b64": b64_secret,
                "final_chunk": true,
                "sha256": "deadbeef",
                "total_size": 10,
                "overwrite": true,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(up2.status, 200);

    let audit = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?limit=50",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    let audit_str = serde_json::to_string(&audit.json()).unwrap();
    assert!(!audit_str.contains(&b64_secret));
    let recs = audit.json()["records"].as_array().unwrap().clone();
    assert!(recs.iter().any(|r| {
        r["action"] == "file.download"
            && r["outcome"] == "ok"
            && r["target"] == "w-files-e2e"
            && r["detail"]["size"] == download_payload.len()
            && r["detail"]["sha256"] == download_sha
    }));
    let ok_uploads: Vec<_> = recs
        .iter()
        .filter(|r| r["action"] == "file.upload" && r["outcome"] == "ok")
        .collect();
    assert_eq!(ok_uploads.len(), 1);
    assert_eq!(ok_uploads[0]["detail"]["upload_id"], "up3");
    assert_eq!(ok_uploads[0]["detail"]["size"], 10);

    worker_task.abort();
    drop(rpc);
    drop(h);
}

struct Ed25519HelloOpts<'a> {
    auth_mode: &'a str,
    worker_id: &'a str,
    worker_name: Option<&'a str>,
    hostname: &'a str,
    token: Option<&'a str>,
    pubkey_b64: &'a str,
    pkcs8_b64: &'a str,
    new_pubkey_b64: Option<&'a str>,
    tags: Vec<String>,
    nonce: &'a str,
}

async fn connect_worker_ed25519(
    fleet_addr: SocketAddr,
    opts: Ed25519HelloOpts<'_>,
) -> (
    Welcome,
    BufReader<tokio::net::tcp::OwnedReadHalf>,
    tokio::net::tcp::OwnedWriteHalf,
) {
    use mini_harness::fleet::identity;
    use mini_harness::fleet::proto::{AuthChallenge, AuthResponse, WORKER_AUTH_ACTIVATE};

    let stream = TcpStream::connect(fleet_addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let hello = WorkerHello {
        msg_type: "worker_hello".to_string(),
        proto: FLEET_PROTO_VERSION,
        token: opts.token.map(ToString::to_string),
        id: opts.worker_id.to_string(),
        nonce: opts.nonce.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        hostname: opts.hostname.to_string(),
        cwd: "/tmp".to_string(),
        tags: opts.tags,
        permission: "auto-read".to_string(),
        allow_outside_workspace: false,
        caps: WorkerCaps {
            tools: vec!["read".to_string()],
            prompt: true,
            max_tasks: 1,
            max_inflight: 4,
            ed25519_auth: true,
            ..Default::default()
        },
        auth_mode: Some(opts.auth_mode.to_string()),
        pubkey: Some(opts.pubkey_b64.to_string()),
        new_pubkey: opts.new_pubkey_b64.map(ToString::to_string),
        worker_name: opts.worker_name.map(ToString::to_string),
    };
    let mut line = serde_json::to_string(&hello).unwrap();
    line.push('\n');
    w.write_all(line.as_bytes()).await.unwrap();
    w.flush().await.unwrap();

    let mut reader = BufReader::new(r);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).await.unwrap();

    if let Ok(chal) = serde_json::from_str::<AuthChallenge>(resp_line.trim())
        && chal.msg_type == "auth_challenge"
    {
        let transcript_wid = if opts.auth_mode == WORKER_AUTH_ACTIVATE {
            "__activate__"
        } else {
            opts.worker_id
        };
        let sig = identity::sign_auth_challenge(
            opts.pkcs8_b64,
            transcript_wid,
            &chal.challenge,
            opts.nonce,
            opts.new_pubkey_b64,
        )
        .unwrap();
        let auth_resp = AuthResponse {
            msg_type: "auth_response".to_string(),
            signature: sig,
        };
        let mut sig_line = serde_json::to_string(&auth_resp).unwrap();
        sig_line.push('\n');
        w.write_all(sig_line.as_bytes()).await.unwrap();
        w.flush().await.unwrap();

        resp_line.clear();
        reader.read_line(&mut resp_line).await.unwrap();
    }

    let welcome: Welcome = serde_json::from_str(resp_line.trim()).unwrap();
    (welcome, reader, w)
}

#[tokio::test]
async fn g1_agent_sse_never_exposes_plaintext_token_secrets() {
    let tempdir = TempDir::new().unwrap();
    let script_path = tempdir.path().join("mock_agent_g1.py");
    let script = r#"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def recv_line():
    line = sys.stdin.readline()
    return json.loads(line) if line else None

session_id = "sess_g1_1"

while True:
    msg = recv_line()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "MockG1", "version": "0.1.0"},
                "agentCapabilities": {},
            },
        })
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": session_id}})
    elif method == "session/prompt":
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {
                        "type": "text",
                        "text": "SSE fixture mht_testfixture_0123456789abcdef",
                    },
                },
            },
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#;
    std::fs::write(&script_path, script).unwrap();

    let h =
        spawn_harness_with_agent_cmd(tempdir, format!("python3 {}", script_path.display())).await;
    let root = format!("Bearer {ADMIN_TOKEN}");

    let (vr, _, viewer_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "g1-viewer", "role": "admin", "admin_level": "viewer", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(vr.status, 201, "{}", vr.body);
    let (ar, _, admin_secret) = api_create(
        h.admin_addr,
        &root,
        json!({ "name": "g1-admin", "role": "admin", "admin_level": "admin", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(ar.status, 201, "{}", ar.body);

    let viewer = format!("Bearer {viewer_secret}");
    let admin = format!("Bearer {admin_secret}");

    // Open /api/agent/stream SSE for BOTH Viewer and Admin.
    let viewer_sse = open_sse(h.admin_addr, "/api/agent/stream", &viewer).await;
    let admin_sse = open_sse(h.admin_addr, "/api/agent/stream", &admin).await;

    // Trigger agent prompt as Admin.
    let prompt_resp = send_http(
        h.admin_addr,
        "POST",
        "/api/agent/prompt",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(&json!({ "text": "check SSE output redaction" }).to_string()),
    )
    .await;
    assert_eq!(prompt_resp.status, 202, "{}", prompt_resp.body);

    // Each stream must receive the redacted chunk and the successful turn result.
    for (role, sse) in [("admin", admin_sse), ("viewer", viewer_sse)] {
        let mut lines = BufReader::new(sse).lines();
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut saw_chunk = false;
            let mut saw_turn_done = false;
            while !(saw_chunk && saw_turn_done) {
                let line = lines.next_line().await.unwrap().expect("SSE closed early");
                assert!(!line.contains("mht_"), "{role} SSE exposed a token");
                let Some(data) = line.strip_prefix("data: ") else {
                    continue;
                };
                let event: Value = serde_json::from_str(data).unwrap();
                let payload = &event["payload"];
                match payload["kind"].as_str() {
                    Some("agent") => {
                        let expected = if role == "admin" {
                            "SSE fixture [REDACTED]"
                        } else {
                            "[redacted: viewer]"
                        };
                        assert_eq!(payload["text"], expected, "{role} SSE");
                        saw_chunk = true;
                    }
                    Some("token_secret") => panic!("{role} SSE emitted a token-secret event"),
                    Some("turn_done") => {
                        assert_eq!(payload["ok"], true, "{role} agent turn failed");
                        saw_turn_done = true;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("agent SSE did not receive the redacted chunk and turn result");
    }

    let _ = send_http(
        h.admin_addr,
        "POST",
        "/api/agent/reset",
        &[("Authorization", &admin)],
        Some("{}"),
    )
    .await;
}

#[tokio::test]
async fn g16_unlimited_debug_token_requires_explicit_flag_and_audit() {
    let h = spawn_harness().await;
    let admin = format!("Bearer {ADMIN_TOKEN}");

    // 1. Human Admin calling POST /api/tokens without ttl_secs and without debug_unlimited -> 400.
    let no_ttl = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(&json!({ "name": "missing-ttl", "role": "worker" }).to_string()),
    )
    .await;
    assert_eq!(no_ttl.status, 400, "{}", no_ttl.body);

    // 2. Human Admin calling POST /api/enroll with max_uses: null or ttl_secs: null without debug_unlimited -> 400.
    let enroll_unlim_uses = send_http(
        h.admin_addr,
        "POST",
        "/api/enroll",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(&json!({ "name": "unlim-uses", "ttl_secs": 600, "max_uses": null }).to_string()),
    )
    .await;
    assert_eq!(enroll_unlim_uses.status, 400, "{}", enroll_unlim_uses.body);

    let enroll_no_exp = send_http(
        h.admin_addr,
        "POST",
        "/api/enroll",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(&json!({ "name": "no-exp", "ttl_secs": null, "max_uses": 1 }).to_string()),
    )
    .await;
    assert_eq!(enroll_no_exp.status, 400, "{}", enroll_no_exp.body);

    // 3. Human Admin calling POST /api/tokens with ttl_secs omitted and debug_unlimited: true -> 201 + audited.
    let dbg_resp = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(&json!({ "name": "dbg-tok", "role": "worker", "debug_unlimited": true }).to_string()),
    )
    .await;
    assert_eq!(dbg_resp.status, 201, "{}", dbg_resp.body);
    let dbg_json = dbg_resp.json();
    let dbg_id = dbg_json["token"]["id"].as_str().unwrap().to_string();
    let dbg_secret = dbg_json["secret"].as_str().unwrap().to_string();
    assert_eq!(dbg_json["token"]["debug_unlimited"], true);
    assert!(dbg_json["token"]["expires_at"].is_null());

    let audit = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?action=token.create&limit=50",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    assert_eq!(audit.status, 200, "{}", audit.body);
    assert!(
        !audit.body.contains(&dbg_secret) && !audit.body.contains("mht_"),
        "secret leaked in audit: {}",
        audit.body
    );
    let recs = audit.json()["records"].as_array().unwrap().clone();
    assert!(recs.iter().any(|r| {
        r["action"] == "token.create"
            && r["outcome"] == "ok"
            && r["detail"]["token_id"] == dbg_id
            && r["detail"]["debug_unlimited"] == true
    }));

    // 3b. Human-created unlimited non-worker token carries the DEBUG flag too.
    let ctl_resp = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(&json!({ "name": "dbg-ctl", "role": "ctl", "debug_unlimited": true }).to_string()),
    )
    .await;
    assert_eq!(ctl_resp.status, 201, "{}", ctl_resp.body);
    let ctl_json = ctl_resp.json();
    let ctl_id = ctl_json["token"]["id"].as_str().unwrap().to_string();
    assert_eq!(ctl_json["token"]["debug_unlimited"], true);
    assert!(ctl_json["token"]["expires_at"].is_null());
    let listed = send_http(
        h.admin_addr,
        "GET",
        "/api/tokens",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    assert_eq!(listed.status, 200, "{}", listed.body);
    let listed_json = listed.json();
    let arr = listed_json
        .get("tokens")
        .and_then(|t| t.as_array())
        .or_else(|| listed_json.as_array())
        .expect("tokens list");
    let entry = arr
        .iter()
        .find(|t| t["id"] == ctl_id)
        .expect("ctl token listed");
    assert_eq!(entry["debug_unlimited"], true);

    let unauthenticated = send_http(
        h.admin_addr,
        "POST",
        "/api/tokens",
        &[("Content-Type", "application/json")],
        Some(&json!({ "name": "dbg-anon", "role": "worker", "debug_unlimited": true }).to_string()),
    )
    .await;
    assert_eq!(unauthenticated.status, 401);
}

#[tokio::test]
async fn g13_activation_ed25519_identity_uses_limit_tags_hijack_and_lifecycle_e2e() {
    use mini_harness::fleet::identity;
    use mini_harness::fleet::proto::{
        WORKER_AUTH_ACTIVATE, WORKER_AUTH_ED25519, WORKER_AUTH_ROTATE,
    };

    let h = spawn_harness().await;
    let admin = format!("Bearer {ADMIN_TOKEN}");

    // 1. Create a 2-use activation token via POST /api/enroll.
    let enroll_resp = send_http(
        h.admin_addr,
        "POST",
        "/api/enroll",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(
            &json!({
                "name": "build",
                "ttl_secs": 600,
                "max_uses": 2,
                "tags": ["build", "gpu"],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(enroll_resp.status, 201, "{}", enroll_resp.body);
    let ej = enroll_resp.json();
    let act_id = ej["token"]["id"].as_str().unwrap().to_string();
    let act_secret = ej["secret"].as_str().unwrap().to_string();
    let act_cmd = ej["command"].as_str().unwrap().to_string();
    assert_eq!(ej["token"]["activation"], true);
    assert_eq!(ej["token"]["max_uses"], 2);
    assert_eq!(ej["token"]["remaining_uses"], 2);
    assert!(act_cmd.contains("--activation-token"), "{act_cmd}");

    // 2. Activate Worker 1 with Ed25519 handshake and an unapproved "evil-tag".
    let (pkcs8_1, pub_1) = identity::generate_ed25519_keypair().unwrap();
    let pkcs8_1_b64 = b64_encode(&pkcs8_1);
    let pub_1_b64 = b64_encode(&pub_1);

    let (w1_welcome, r1, w1_stream) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ACTIVATE,
            worker_id: "temp",
            worker_name: Some("build"),
            hostname: "efeserver",
            token: Some(&act_secret),
            pubkey_b64: &pub_1_b64,
            pkcs8_b64: &pkcs8_1_b64,
            new_pubkey_b64: None,
            tags: vec!["build".to_string(), "evil-tag".to_string()],
            nonce: "n-w1-act",
        },
    )
    .await;
    assert!(w1_welcome.ok, "{w1_welcome:?}");
    let w1_id = w1_welcome.worker_id.clone().unwrap();
    let suffix = w1_id
        .strip_prefix("build-efeserver-")
        .expect("worker_id should start with build-efeserver-");
    assert_eq!(suffix.len(), 6, "{w1_id}");
    assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()), "{w1_id}");

    // Verify GET /api/tokens shows uses_count=1, remaining_uses=1, exhausted=false.
    let toks = send_http(
        h.admin_addr,
        "GET",
        "/api/tokens",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    let tok_view = toks.json()["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == act_id)
        .unwrap()
        .clone();
    assert_eq!(tok_view["uses_count"], 1);
    assert_eq!(tok_view["remaining_uses"], 1);
    assert_eq!(tok_view["exhausted"], false);

    // Verify GET /api/workers shows Worker 1 with has_identity=true, identity_status="active", and tags=["build"] (no evil-tag).
    let w1_view = poll_worker_status(h.admin_addr, &admin, &w1_id, "online")
        .await
        .expect("w1 online");
    assert_eq!(w1_view["has_identity"], true);
    assert_eq!(w1_view["identity_status"], "active");
    let tags1: Vec<String> = w1_view["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(tags1.contains(&"build".to_string()), "{tags1:?}");
    assert!(!tags1.contains(&"evil-tag".to_string()), "{tags1:?}");

    // 3. Disconnect Worker 1 and reconnect using auth_mode: "ed25519" (NO token).
    drop(w1_stream);
    drop(r1);
    poll_worker_status(h.admin_addr, &admin, &w1_id, "offline")
        .await
        .expect("w1 offline");

    let (w1_ed, r1_ed, w1_ed_stream) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ED25519,
            worker_id: &w1_id,
            worker_name: None,
            hostname: "efeserver",
            token: None,
            pubkey_b64: &pub_1_b64,
            pkcs8_b64: &pkcs8_1_b64,
            new_pubkey_b64: None,
            tags: vec!["build".to_string(), "evil-tag".to_string()],
            nonce: "n-w1-ed1",
        },
    )
    .await;
    assert!(w1_ed.ok, "{w1_ed:?}");
    poll_worker_status(h.admin_addr, &admin, &w1_id, "online")
        .await
        .expect("w1 online after ed25519");

    // 4. G4 hijack attempt: legacy token auth claiming Worker 1's worker_id -> rejected (unauthorized).
    let (_, _, legacy_secret) = api_create(
        h.admin_addr,
        &admin,
        json!({ "name": "legacy-hijack", "role": "worker", "ttl_secs": 600 }),
    )
    .await;
    let (hj_welcome, _hj_r, _hj_w) = connect_worker(h.fleet_addr, &w1_id, &legacy_secret).await;
    assert!(!hj_welcome.ok);
    assert_eq!(hj_welcome.error.as_deref(), Some("unauthorized"));

    // 5. Activate Worker 2 using the same activation token -> different worker_id, uses_count=2, remaining_uses=0, exhausted=true.
    let (pkcs8_w2, pub_w2) = identity::generate_ed25519_keypair().unwrap();
    let pkcs8_w2_b64 = b64_encode(&pkcs8_w2);
    let pub_w2_b64 = b64_encode(&pub_w2);
    let (w2_welcome, _r2, _w2) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ACTIVATE,
            worker_id: "temp2",
            worker_name: Some("build"),
            hostname: "efeserver2",
            token: Some(&act_secret),
            pubkey_b64: &pub_w2_b64,
            pkcs8_b64: &pkcs8_w2_b64,
            new_pubkey_b64: None,
            tags: vec!["gpu".to_string()],
            nonce: "n-w2-act",
        },
    )
    .await;
    assert!(w2_welcome.ok, "{w2_welcome:?}");
    let w2_id = w2_welcome.worker_id.clone().unwrap();
    assert_ne!(w2_id, w1_id);
    assert!(w2_id.starts_with("build-"), "{w2_id}");

    let toks2 = send_http(
        h.admin_addr,
        "GET",
        "/api/tokens",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    let tok_view2 = toks2.json()["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == act_id)
        .unwrap()
        .clone();
    assert_eq!(tok_view2["uses_count"], 2);
    assert_eq!(tok_view2["remaining_uses"], 0);
    assert_eq!(tok_view2["exhausted"], true);

    // 6. Activate Worker 3 using the exhausted token -> rejected with token_exhausted.
    let (pkcs8_w3, pub_w3) = identity::generate_ed25519_keypair().unwrap();
    let pkcs8_w3_b64 = b64_encode(&pkcs8_w3);
    let pub_w3_b64 = b64_encode(&pub_w3);
    let (w3_welcome, _r3, _w3) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ACTIVATE,
            worker_id: "temp3",
            worker_name: Some("build"),
            hostname: "efeserver3",
            token: Some(&act_secret),
            pubkey_b64: &pub_w3_b64,
            pkcs8_b64: &pkcs8_w3_b64,
            new_pubkey_b64: None,
            tags: vec!["build".to_string()],
            nonce: "n-w3-act",
        },
    )
    .await;
    assert!(!w3_welcome.ok);
    assert_eq!(w3_welcome.error.as_deref(), Some("token_exhausted"));

    // 7. Per-worker lifecycle via HTTP API:
    // Set notes so we verify preservation across revoke + reactivate.
    let patch_resp = send_http(
        h.admin_addr,
        "PATCH",
        &format!("/api/workers/{w1_id}"),
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(&json!({ "notes": "keep-this-note" }).to_string()),
    )
    .await;
    assert_eq!(patch_resp.status, 200, "{}", patch_resp.body);

    // Freeze kicks live Worker 1 and rejects Ed25519 reconnect with worker_frozen.
    let freeze_resp = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/workers/{w1_id}/freeze"),
        &[("Authorization", &admin)],
        Some("{}"),
    )
    .await;
    assert_eq!(freeze_resp.status, 200, "{}", freeze_resp.body);
    assert_eq!(freeze_resp.json()["kicked"], 1);
    assert_eq!(freeze_resp.json()["worker"]["identity_status"], "frozen");
    let mut r1_ed = r1_ed;
    let mut eof_buf = String::new();
    let eof_n = tokio::time::timeout(Duration::from_secs(3), r1_ed.read_line(&mut eof_buf))
        .await
        .expect("freeze kick timeout")
        .unwrap();
    assert_eq!(eof_n, 0);
    drop(w1_ed_stream);

    let (w1_frozen, _, _) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ED25519,
            worker_id: &w1_id,
            worker_name: None,
            hostname: "efeserver",
            token: None,
            pubkey_b64: &pub_1_b64,
            pkcs8_b64: &pkcs8_1_b64,
            new_pubkey_b64: None,
            tags: vec![],
            nonce: "n-w1-frozen",
        },
    )
    .await;
    assert!(!w1_frozen.ok);
    assert_eq!(w1_frozen.error.as_deref(), Some("worker_frozen"));

    // Unfreeze restores active status and allows Ed25519 reconnect.
    let unfreeze_resp = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/workers/{w1_id}/unfreeze"),
        &[("Authorization", &admin)],
        Some("{}"),
    )
    .await;
    assert_eq!(unfreeze_resp.status, 200, "{}", unfreeze_resp.body);
    assert_eq!(unfreeze_resp.json()["worker"]["identity_status"], "active");

    let (w1_unfr, r1_unfr, w1_unfr_stream) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ED25519,
            worker_id: &w1_id,
            worker_name: None,
            hostname: "efeserver",
            token: None,
            pubkey_b64: &pub_1_b64,
            pkcs8_b64: &pkcs8_1_b64,
            new_pubkey_b64: None,
            tags: vec![],
            nonce: "n-w1-unfr",
        },
    )
    .await;
    assert!(w1_unfr.ok, "{w1_unfr:?}");
    drop(w1_unfr_stream);
    drop(r1_unfr);
    poll_worker_status(h.admin_addr, &admin, &w1_id, "offline")
        .await
        .expect("w1 offline before rotate");

    // Key rotation: rotate key1 -> key2; old key1 rejected, new key2 accepted.
    let (pkcs8_2, pub_2) = identity::generate_ed25519_keypair().unwrap();
    let pkcs8_2_b64 = b64_encode(&pkcs8_2);
    let pub_2_b64 = b64_encode(&pub_2);
    let (w1_rot, r1_rot, w1_rot_stream) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ROTATE,
            worker_id: &w1_id,
            worker_name: None,
            hostname: "efeserver",
            token: None,
            pubkey_b64: &pub_1_b64,
            pkcs8_b64: &pkcs8_1_b64,
            new_pubkey_b64: Some(&pub_2_b64),
            tags: vec![],
            nonce: "n-w1-rot",
        },
    )
    .await;
    assert!(w1_rot.ok, "{w1_rot:?}");
    drop(w1_rot_stream);
    drop(r1_rot);
    poll_worker_status(h.admin_addr, &admin, &w1_id, "offline")
        .await
        .expect("w1 offline after rotate");

    let (w1_old_rej, _, _) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ED25519,
            worker_id: &w1_id,
            worker_name: None,
            hostname: "efeserver",
            token: None,
            pubkey_b64: &pub_1_b64,
            pkcs8_b64: &pkcs8_1_b64,
            new_pubkey_b64: None,
            tags: vec![],
            nonce: "n-w1-old",
        },
    )
    .await;
    assert!(!w1_old_rej.ok);
    assert_eq!(w1_old_rej.error.as_deref(), Some("unauthorized"));

    let (w1_new_ok, mut r1_new, w1_new_stream) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ED25519,
            worker_id: &w1_id,
            worker_name: None,
            hostname: "efeserver",
            token: None,
            pubkey_b64: &pub_2_b64,
            pkcs8_b64: &pkcs8_2_b64,
            new_pubkey_b64: None,
            tags: vec![],
            nonce: "n-w1-new",
        },
    )
    .await;
    assert!(w1_new_ok.ok, "{w1_new_ok:?}");
    poll_worker_status(h.admin_addr, &admin, &w1_id, "online")
        .await
        .expect("w1 online with key2");

    // Revoke kicks live Worker 1 and rejects Ed25519 reconnect with unauthorized.
    let revoke_resp = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/workers/{w1_id}/revoke"),
        &[("Authorization", &admin)],
        Some("{}"),
    )
    .await;
    assert_eq!(revoke_resp.status, 200, "{}", revoke_resp.body);
    assert_eq!(revoke_resp.json()["kicked"], 1);
    assert_eq!(revoke_resp.json()["worker"]["identity_status"], "revoked");
    eof_buf.clear();
    let rev_eof = tokio::time::timeout(Duration::from_secs(3), r1_new.read_line(&mut eof_buf))
        .await
        .expect("revoke kick timeout")
        .unwrap();
    assert_eq!(rev_eof, 0);
    drop(w1_new_stream);

    let (w1_rev_rej, _, _) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ED25519,
            worker_id: &w1_id,
            worker_name: None,
            hostname: "efeserver",
            token: None,
            pubkey_b64: &pub_2_b64,
            pkcs8_b64: &pkcs8_2_b64,
            new_pubkey_b64: None,
            tags: vec![],
            nonce: "n-w1-rev",
        },
    )
    .await;
    assert!(!w1_rev_rej.ok);
    assert_eq!(w1_rev_rej.error.as_deref(), Some("unauthorized"));

    // Reactivate returns 1-use reactivation token & --reactivate command; activating with key3 restores same worker_id, active status, notes, tags.
    let react_resp = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/workers/{w1_id}/reactivate"),
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some("{}"),
    )
    .await;
    assert_eq!(react_resp.status, 201, "{}", react_resp.body);
    let rj = react_resp.json();
    let react_secret = rj["secret"].as_str().unwrap().to_string();
    let react_cmd = rj["command"].as_str().unwrap().to_string();
    assert_eq!(rj["token"]["max_uses"], 1);
    assert_eq!(rj["token"]["reactivate_worker_id"], w1_id);
    assert!(react_cmd.contains("--activation-token"), "{react_cmd}");
    assert!(react_cmd.contains("--reactivate"), "{react_cmd}");

    let (pkcs8_3, pub_3) = identity::generate_ed25519_keypair().unwrap();
    let pkcs8_3_b64 = b64_encode(&pkcs8_3);
    let pub_3_b64 = b64_encode(&pub_3);
    let (w1_react, _r1_react, _w1_react_stream) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ACTIVATE,
            worker_id: "temp-react",
            worker_name: Some("ignored"),
            hostname: "efeserver",
            token: Some(&react_secret),
            pubkey_b64: &pub_3_b64,
            pkcs8_b64: &pkcs8_3_b64,
            new_pubkey_b64: None,
            tags: vec!["build".to_string(), "evil-tag".to_string()],
            nonce: "n-w1-react",
        },
    )
    .await;
    assert!(w1_react.ok, "{w1_react:?}");
    assert_eq!(w1_react.worker_id.as_deref(), Some(w1_id.as_str()));

    let w1_after = poll_worker_status(h.admin_addr, &admin, &w1_id, "online")
        .await
        .expect("w1 online after reactivate");
    assert_eq!(w1_after["identity_status"], "active");
    assert_eq!(w1_after["notes"], "keep-this-note");
    assert_eq!(w1_after["approved_tags"], json!(["build", "gpu"]));
    assert_eq!(w1_after["tags"], json!(["build"]));
}

#[tokio::test]
async fn g13_activation_with_pending_approval_saves_identity_without_reconsuming_token() {
    use mini_harness::fleet::identity;
    use mini_harness::fleet::proto::{WORKER_AUTH_ACTIVATE, WORKER_AUTH_ED25519};

    let h = spawn_harness().await;
    let admin = format!("Bearer {ADMIN_TOKEN}");

    let enroll_resp = send_http(
        h.admin_addr,
        "POST",
        "/api/enroll",
        &[
            ("Authorization", &admin),
            ("Content-Type", "application/json"),
        ],
        Some(
            &json!({
                "name": "pending-act",
                "ttl_secs": 600,
                "max_uses": 1,
                "require_approval": true,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(enroll_resp.status, 201, "{}", enroll_resp.body);
    let ej = enroll_resp.json();
    let tok_id = ej["token"]["id"].as_str().unwrap().to_string();
    let secret = ej["secret"].as_str().unwrap().to_string();

    let (pkcs8, pubkey) = identity::generate_ed25519_keypair().unwrap();
    let pkcs8_b64 = b64_encode(&pkcs8);
    let pub_b64 = b64_encode(&pubkey);

    // 1. Worker activates with Ed25519 -> pending_approval with assigned worker_id; 1-use token is consumed.
    let (w_act, _r1, _w1) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ACTIVATE,
            worker_id: "temp",
            worker_name: Some("pending-act"),
            hostname: "pendhost",
            token: Some(&secret),
            pubkey_b64: &pub_b64,
            pkcs8_b64: &pkcs8_b64,
            new_pubkey_b64: None,
            tags: vec![],
            nonce: "n-pend-act",
        },
    )
    .await;
    assert!(!w_act.ok);
    assert_eq!(w_act.error.as_deref(), Some("pending_approval"));
    let assigned_id = w_act
        .worker_id
        .clone()
        .expect("pending_approval welcome must include assigned worker_id");

    let toks = send_http(
        h.admin_addr,
        "GET",
        "/api/tokens",
        &[("Authorization", &admin)],
        None,
    )
    .await;
    let tok_view = toks.json()["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == tok_id)
        .unwrap()
        .clone();
    assert_eq!(tok_view["uses_count"], 1);
    assert_eq!(tok_view["remaining_uses"], 0);
    assert_eq!(tok_view["exhausted"], true);

    // 2. Worker retries using auth_mode: "ed25519" (NO token) -> still pending_approval.
    let (w_retry1, _r2, _w2) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ED25519,
            worker_id: &assigned_id,
            worker_name: None,
            hostname: "pendhost",
            token: None,
            pubkey_b64: &pub_b64,
            pkcs8_b64: &pkcs8_b64,
            new_pubkey_b64: None,
            tags: vec![],
            nonce: "n-pend-retry1",
        },
    )
    .await;
    assert!(!w_retry1.ok);
    assert_eq!(w_retry1.error.as_deref(), Some("pending_approval"));

    // 3. Admin approves via POST /api/workers/<assigned_id>/approve.
    let app_resp = send_http(
        h.admin_addr,
        "POST",
        &format!("/api/workers/{assigned_id}/approve"),
        &[("Authorization", &admin)],
        None,
    )
    .await;
    assert_eq!(app_resp.status, 200, "{}", app_resp.body);
    assert_eq!(app_resp.json()["worker"]["approved"], true);

    // 4. Worker retries via auth_mode: "ed25519" -> Welcome { ok: true }.
    let (w_retry2, _r3, _w3) = connect_worker_ed25519(
        h.fleet_addr,
        Ed25519HelloOpts {
            auth_mode: WORKER_AUTH_ED25519,
            worker_id: &assigned_id,
            worker_name: None,
            hostname: "pendhost",
            token: None,
            pubkey_b64: &pub_b64,
            pkcs8_b64: &pkcs8_b64,
            new_pubkey_b64: None,
            tags: vec![],
            nonce: "n-pend-retry2",
        },
    )
    .await;
    assert!(w_retry2.ok, "{w_retry2:?}");
    assert_eq!(w_retry2.worker_id.as_deref(), Some(assigned_id.as_str()));
}

#[tokio::test]
async fn task_lease_grant_and_revoke_are_signed_admin_only_and_audited() {
    let h = spawn_harness().await;
    let auth = format!("Bearer {ADMIN_TOKEN}");
    let hdrs = [
        ("Authorization", auth.as_str()),
        ("Content-Type", "application/json"),
    ];
    let body = json!({ "task_id": "t1", "capability": "shell", "ttl_secs": 60 }).to_string();
    let post = |path: &'static str, body: String| {
        let addr = h.admin_addr;
        async move { send_http(addr, "POST", path, &hdrs, Some(&body)).await }
    };

    let offline = post("/api/workers/nope/leases", body.clone()).await;
    assert_eq!(offline.status, 404, "{}", offline.body);
    let anon = send_http(
        h.admin_addr,
        "POST",
        "/api/workers/lw/leases",
        &[],
        Some(&body),
    )
    .await;
    assert_eq!(anon.status, 401);

    let created = post(
        "/api/tokens",
        json!({ "name": "lw", "role": "worker", "ttl_secs": 600 }).to_string(),
    )
    .await;
    assert_eq!(created.status, 201, "{}", created.body);
    let secret = created.json()["secret"].as_str().unwrap().to_string();
    let (welcome, mut reader, mut writer) = connect_worker(h.fleet_addr, "lw", &secret).await;
    assert!(welcome.ok, "{welcome:?}");
    // Minimal fake worker: record lease RPCs and acknowledge everything.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let worker = tokio::spawn(async move {
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                break;
            }
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(id) = msg.get("id") else { continue };
            if msg["method"]
                .as_str()
                .is_some_and(|m| m.starts_with("worker/"))
            {
                let _ = tx.send(msg.clone());
            }
            let reply = json!({ "jsonrpc": "2.0", "id": id, "result": { "revoked": true } });
            if writer
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
        }
    });
    for _ in 0..50 {
        let list = send_http(h.admin_addr, "GET", "/api/workers", &hdrs, None).await;
        if list.body.contains("\"lw\"") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let bad = post(
        "/api/workers/lw/leases",
        json!({ "task_id": "t1", "capability": "root" }).to_string(),
    )
    .await;
    assert_eq!(bad.status, 400, "{}", bad.body);
    let spoofed = post(
        "/api/workers/lw/leases",
        json!({ "task_id": "t1", "capability": "shell", "principal": "x" }).to_string(),
    )
    .await;
    assert_eq!(spoofed.status, 400, "{}", spoofed.body);

    let granted = post("/api/workers/lw/leases", body.clone()).await;
    assert_eq!(granted.status, 201, "{}", granted.body);
    let lease_id = granted.json()["lease_id"].as_str().unwrap().to_string();
    let sent = rx.recv().await.unwrap();
    assert_eq!(sent["method"], "worker/lease_grant");
    let lease: harness_core::lease::TaskLease =
        serde_json::from_value(sent["params"].clone()).unwrap();
    assert!(lease.verify(granted.json()["lease_pubkey"].as_str().unwrap()));
    assert!(lease.principal.starts_with("admin:"));
    assert_eq!(lease.worker_id, "lw");

    let path = format!("/api/workers/lw/leases/{lease_id}");
    let revoked = send_http(h.admin_addr, "DELETE", &path, &hdrs, None).await;
    assert_eq!(revoked.status, 200, "{}", revoked.body);
    let sent = rx.recv().await.unwrap();
    assert_eq!(sent["method"], "worker/lease_revoke");
    assert_eq!(sent["params"]["lease_id"], lease_id.as_str());

    let audit = send_http(h.admin_addr, "GET", "/api/audit?limit=100", &hdrs, None).await;
    assert!(audit.body.contains("worker.lease.grant"), "{}", audit.body);
    assert!(audit.body.contains("worker.lease.revoke"), "{}", audit.body);
    worker.abort();
}

struct SettingsEnvGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    prev_cfg: Option<std::ffi::OsString>,
    prev_accounts: Option<std::ffi::OsString>,
}

impl SettingsEnvGuard {
    async fn enter(config_dir: &std::path::Path, accounts_dir: &std::path::Path) -> Self {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let lock = LOCK.lock().await;
        let prev_cfg = std::env::var_os("MINI_HARNESS_CONFIG_DIR");
        let prev_accounts = std::env::var_os("MINI_HARNESS_ACCOUNTS_DIR");
        // SAFETY: serialized via LOCK across env-mutating tests and restored on Drop.
        unsafe {
            std::env::set_var("MINI_HARNESS_CONFIG_DIR", config_dir);
            std::env::set_var("MINI_HARNESS_ACCOUNTS_DIR", accounts_dir);
        }
        Self {
            _lock: lock,
            prev_cfg,
            prev_accounts,
        }
    }
}

impl Drop for SettingsEnvGuard {
    fn drop(&mut self) {
        // SAFETY: restores original environment values on exit/panic.
        unsafe {
            match &self.prev_cfg {
                Some(v) => std::env::set_var("MINI_HARNESS_CONFIG_DIR", v),
                None => std::env::remove_var("MINI_HARNESS_CONFIG_DIR"),
            }
            match &self.prev_accounts {
                Some(v) => std::env::set_var("MINI_HARNESS_ACCOUNTS_DIR", v),
                None => std::env::remove_var("MINI_HARNESS_ACCOUNTS_DIR"),
            }
        }
    }
}

#[tokio::test]
async fn accounts_strategy_rbac_and_audit() {
    let env_dir = TempDir::new().unwrap();
    let config_dir = env_dir.path().join("config");
    let accounts_dir = env_dir.path().join("accounts");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&accounts_dir).unwrap();
    let settings_file = config_dir.join("settings.json");
    std::fs::write(
        &settings_file,
        r#"{"compact_model":"haiku","show_thoughts":true,"design":{"panels":{}}}"#,
    )
    .unwrap();
    let _env = SettingsEnvGuard::enter(&config_dir, &accounts_dir).await;

    let h = spawn_harness().await;
    let bearer = format!("Bearer {ADMIN_TOKEN}");
    let auth_hdrs = [
        ("Authorization", bearer.as_str()),
        ("Content-Type", "application/json"),
    ];

    let initial = send_http(h.admin_addr, "GET", "/api/accounts", &auth_hdrs[..1], None).await;
    assert_eq!(initial.status, 200, "{}", initial.body);
    let initial_json = initial.json();
    // `cache_robin` is the default strategy.
    assert_eq!(initial_json["account_strategy"], "cache_robin");
    let strategies = initial_json["account_strategies"].as_array().unwrap();
    assert!(strategies.contains(&json!("cache_robin")), "{strategies:?}");

    // Switch away from the default first so the PATCHes below are real changes.
    {
        let body = json!({ "strategy": "failover" }).to_string();
        let resp = send_http(
            h.admin_addr,
            "PATCH",
            "/api/accounts/strategy",
            &auth_hdrs,
            Some(&body),
        )
        .await;
        assert_eq!(resp.status, 200, "{}", resp.body);
        assert_eq!(resp.json()["account_strategy"], "failover");
    }

    for raw in ["cache_robin", "sticky_robin"] {
        let body = json!({ "strategy": raw }).to_string();
        let resp = send_http(
            h.admin_addr,
            "PATCH",
            "/api/accounts/strategy",
            &auth_hdrs,
            Some(&body),
        )
        .await;
        assert_eq!(resp.status, 200, "{raw}: {}", resp.body);
        assert_eq!(resp.json()["account_strategy"], "cache_robin");
    }

    for bad_body in [
        json!({ "strategy": "bogus" }),
        json!({ "strategy": "cache_robin", "extra": true }),
        json!({}),
    ] {
        let s = bad_body.to_string();
        let resp = send_http(
            h.admin_addr,
            "PATCH",
            "/api/accounts/strategy",
            &auth_hdrs,
            Some(&s),
        )
        .await;
        assert_eq!(resp.status, 400, "{s}: {}", resp.body);
    }

    // Existing settings keys remain intact.
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_file).unwrap()).unwrap();
    assert_eq!(saved["account_strategy"], "cache_robin");
    assert_eq!(saved["compact_model"], "haiku");
    assert_eq!(saved["show_thoughts"], true);
    assert_eq!(saved["design"], json!({"panels": {}}));

    // Non-admin callers (viewer, operator) and group-scoped admins are denied with 403.
    let mut denied_tokens = Vec::new();
    for (name, level) in [
        ("acct-viewer", "viewer"),
        ("acct-op", "operator"),
        ("acct-scoped", "admin"),
    ] {
        let tok_body = json!({
            "name": name,
            "role": "admin",
            "admin_level": level,
            "ttl_secs": 3600,
        })
        .to_string();
        let tok_resp = send_http(
            h.admin_addr,
            "POST",
            "/api/tokens",
            &auth_hdrs,
            Some(&tok_body),
        )
        .await;
        assert_eq!(tok_resp.status, 201, "{}", tok_resp.body);
        denied_tokens.push(tok_resp.json()["secret"].as_str().unwrap().to_string());
    }
    let grp_body = json!({
        "subject": "token:acct-scoped",
        "role": "admin",
        "scope_tags": ["dept:finance"],
    })
    .to_string();
    let grp_resp = send_http(
        h.admin_addr,
        "POST",
        "/api/groups",
        &auth_hdrs,
        Some(&grp_body),
    )
    .await;
    assert_eq!(grp_resp.status, 201, "{}", grp_resp.body);

    for secret in &denied_tokens {
        let b = format!("Bearer {secret}");
        let h_get = [("Authorization", b.as_str())];
        let g = send_http(h.admin_addr, "GET", "/api/accounts", &h_get, None).await;
        assert_eq!(g.status, 403, "GET /api/accounts: {}", g.body);

        let h_patch = [
            ("Authorization", b.as_str()),
            ("Content-Type", "application/json"),
        ];
        let p_body = json!({ "strategy": "failover" }).to_string();
        let p = send_http(
            h.admin_addr,
            "PATCH",
            "/api/accounts/strategy",
            &h_patch,
            Some(&p_body),
        )
        .await;
        assert_eq!(p.status, 403, "PATCH /api/accounts/strategy: {}", p.body);
    }

    let (created, admin_id, managed_secret) = api_create(
        h.admin_addr,
        &bearer,
        json!({ "name": "accounts-admin", "role": "admin", "admin_level": "admin", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(created.status, 201);
    let managed = format!("Bearer {managed_secret}");
    let patch_failover = json!({ "strategy": "failover" }).to_string();
    let updated = send_http(
        h.admin_addr,
        "PATCH",
        "/api/accounts/strategy",
        &[
            ("Authorization", &managed),
            ("Content-Type", "application/json"),
        ],
        Some(&patch_failover),
    )
    .await;
    assert_eq!(updated.status, 200, "{}", updated.body);
    assert_eq!(updated.json()["account_strategy"], "failover");

    let audit = send_http(
        h.admin_addr,
        "GET",
        "/api/audit?action=accounts.strategy.updated",
        &auth_hdrs[..1],
        None,
    )
    .await;
    assert_eq!(audit.status, 200);
    assert!(!audit.body.contains(&managed_secret));
    let document = audit.json();
    let records = document["records"].as_array().unwrap();
    assert!(records.iter().any(|r| {
        r["action"] == "accounts.strategy.updated"
            && r["outcome"] == "ok"
            && r["actor"]["role"] == "admin_bearer"
            && r["actor"]["token_id"] == admin_id
            && r["detail"]["strategy"] == "failover"
    }));
}
