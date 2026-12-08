//! HTTP wiring of the RMM routes: group scope, step-up-free bearer access, audit and RBAC.

use std::net::SocketAddr;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use mini_harness::admin::agent::{AdminAgent, AdminAgentConfig};
use mini_harness::admin::{AdminServerConfig, ShellRecording, serve_admin_with_listener};
use mini_harness::config::BackendPreset;
use mini_harness::fleet::proto::{FleetServerConfig, WorkerHello, WorkerInfo};
use mini_harness::fleet::server::FleetState;

const ROOT: &str = "rmm-e2e-admin-secret-token";

async fn call(
    addr: SocketAddr,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, String) {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, body.to_string())
}

fn parsed(body: &str) -> Value {
    serde_json::from_str(body).unwrap()
}

#[tokio::test]
async fn rmm_routes_and_group_scope_are_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let fleet_cfg = FleetServerConfig {
        token_store_path: Some(dir.path().join("tokens.json")),
        ..Default::default()
    };
    let state = Arc::new(FleetState::try_new(fleet_cfg, None).unwrap());
    let core = state.admin_core();
    for id in ["fin", "eng"] {
        let hello: WorkerHello = serde_json::from_value(json!({
            "type": "worker_hello", "proto": 1, "id": id, "nonce": "n", "version": "1",
            "os": "linux", "arch": "x", "hostname": "h", "cwd": "/", "permission": "auto-read",
            // Self-reported tag that must never grant scope.
            "tags": ["dept:finance"],
            "caps": { "tools": [], "prompt": true, "max_tasks": 1, "max_inflight": 1 },
        }))
        .unwrap();
        let info = WorkerInfo::from_hello(&hello, "127.0.0.1:1".to_string());
        core.inventory.record_connect(&info, 1).unwrap();
    }
    core.patch_worker("fin", Some(&["dept:finance".to_string()]), None, None)
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cfg = AdminServerConfig {
        guacd_addr: None,
        listen: addr.to_string(),
        admin_token: Some(ROOT.to_string()),
        extra_hosts: Vec::new(),
        tls: None,
        insecure_non_loopback: false,
        step_up_window: None,
        agent_cfg: AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: Some("cat".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            autoapprove: false,
            ..AdminAgentConfig::default()
        },
        shell_recording: ShellRecording::Optional,
        shell_record_input: false,
        rate_limit_rpm: None,
    };
    let agent = AdminAgent::new(core.clone(), cfg.agent_cfg.clone());
    let server = tokio::spawn(serve_admin_with_listener(
        listener,
        cfg,
        core.clone(),
        agent,
    ));

    let (status, body) = call(
        addr,
        ROOT,
        "POST",
        "/api/tokens",
        Some(
            json!({ "name": "support", "role": "admin", "admin_level": "admin", "ttl_secs": 3600 }),
        ),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let support = parsed(&body)["secret"].as_str().unwrap().to_string();

    let binding = json!({
        "subject": "token:support", "role": "admin", "scope_tags": ["dept:finance"],
    });
    let (status, body) = call(addr, ROOT, "POST", "/api/groups", Some(binding)).await;
    assert_eq!(status, 201, "{body}");

    // The list is filtered by admin tags only.
    let (status, body) = call(addr, &support, "GET", "/api/workers", None).await;
    assert_eq!(status, 200);
    let ids: Vec<Value> = parsed(&body)["workers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].clone())
        .collect();
    assert_eq!(ids, [json!("fin")]);

    for (method, path, body) in [
        ("PATCH", "/api/workers/eng", Some(json!({ "notes": "x" }))),
        ("GET", "/api/tokens", None),
        ("GET", "/api/audit", None),
        ("GET", "/api/events", None),
        ("GET", "/api/groups", None),
        ("POST", "/api/jobs", Some(json!({}))),
        (
            "POST",
            "/api/device-owners",
            Some(json!({ "worker_id": "eng" })),
        ),
        // Anti-escalation: cannot drop the worker out of the scope.
        (
            "PATCH",
            "/api/workers/fin",
            Some(json!({ "extra_tags": ["dept:eng"] })),
        ),
    ] {
        let (status, reply) = call(addr, &support, method, path, body).await;
        assert_eq!(status, 403, "{method} {path}: {reply}");
    }
    let (status, body) = call(
        addr,
        &support,
        "PATCH",
        "/api/workers/fin",
        Some(json!({ "extra_tags": ["dept:finance", "loc:ist"] })),
    )
    .await;
    assert_eq!(status, 200, "{body}");

    // Jobs: create is idempotent, listed, deletable.
    let job = json!({
        "selector": "all", "kind": { "Exec": { "command": "true" } },
        "schedule": { "Cron": "0 3 * * *" }, "idempotency_key": "nightly",
    });
    let (status, body) = call(addr, ROOT, "POST", "/api/jobs", Some(job.clone())).await;
    assert_eq!(status, 201, "{body}");
    let id = parsed(&body)["job"]["job"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        call(addr, ROOT, "POST", "/api/jobs", Some(job)).await.0,
        200
    );
    let path = format!("/api/jobs/{id}");
    assert_eq!(call(addr, ROOT, "DELETE", &path, None).await.0, 200);
    assert_eq!(call(addr, ROOT, "DELETE", &path, None).await.0, 404);

    for path in [
        "/api/inventory",
        "/api/inventory?format=csv&selector=all",
        "/api/usage?group_by=token",
        "/api/webhooks",
        "/api/device-owners",
    ] {
        let (status, body) = call(addr, ROOT, "GET", path, None).await;
        assert_eq!(status, 200, "{path}: {body}");
    }
    let hook = json!({ "url": "https://127.0.0.1/x" });
    let (status, body) = call(addr, ROOT, "POST", "/api/webhooks", Some(hook)).await;
    assert_eq!(status, 400);
    assert!(body.contains("non-public"), "{body}");
    assert_eq!(
        call(addr, ROOT, "GET", "/auth/oidc/login", None).await.0,
        404
    );

    let (_, audit) = call(addr, ROOT, "GET", "/api/audit?limit=100", None).await;
    for action in ["group.create", "job.create", "job.delete", "webhook.create"] {
        assert!(audit.contains(action), "missing audit action {action}");
    }
    server.abort();
}
