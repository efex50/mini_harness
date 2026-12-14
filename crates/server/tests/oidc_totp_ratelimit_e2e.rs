//! E2E coverage for bearer request budgets, scoped usage aggregates, and sanitized SSE alerts.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use server::admin::agent::{AdminAgent, AdminAgentConfig};
use server::admin::{AdminServerConfig, serve_admin_with_listener};
use server::config::BackendPreset;
use server::fleet::events::FleetEvent;
use server::fleet::proto::{FleetServerConfig, WorkerHello, WorkerInfo};
use server::fleet::server::FleetState;
use server::fleet::usage::{Counters, GroupBy};

const ROOT_TOKEN: &str = "e2e-rate-limit-root-secret-token";

struct RawResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl RawResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("invalid JSON body ({e}): {}", self.body))
    }
}

async fn send_http(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> RawResp {
    let payload = body.unwrap_or("");
    let mut raw = format!("{method} {target} HTTP/1.1\r\nHost: {addr}\r\n");
    for (k, v) in headers {
        raw.push_str(&format!("{k}: {v}\r\n"));
    }
    raw.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    ));
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).await.unwrap();
    let (head, body) = out.split_once("\r\n\r\n").expect("valid HTTP response");
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    RawResp {
        status,
        headers,
        body: body.to_string(),
    }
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

#[tokio::test]
async fn rate_limiting_usage_aggregates_and_sanitized_sse_alerts_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let fleet_cfg = FleetServerConfig {
        token_store_path: Some(dir.path().join("tokens.json")),
        ..Default::default()
    };
    let state = Arc::new(FleetState::try_new(fleet_cfg, None).unwrap());
    let core = state.admin_core();

    // Register two workers: `fin` (tagged dept:finance) and `eng`.
    for id in ["fin", "eng"] {
        let hello: WorkerHello = serde_json::from_value(json!({
            "type": "worker_hello", "proto": 1, "id": id, "nonce": "n", "version": "1",
            "os": "linux", "arch": "x86_64", "hostname": "h", "cwd": "/", "permission": "auto-read",
            "tags": [],
            "caps": { "tools": [], "prompt": true, "max_tasks": 1, "max_inflight": 1 },
        }))
        .unwrap();
        let info = WorkerInfo::from_hello(&hello, "127.0.0.1:1".to_string());
        core.inventory.record_connect(&info, 1).unwrap();
    }
    core.patch_worker("fin", Some(&["dept:finance".to_string()]), None, None)
        .unwrap();

    // Seed hourly usage buckets across two hours for both workers.
    core.fleet.rmm.usage.record(
        GroupBy::Worker,
        "fin",
        3_600,
        &Counters {
            rpc_count: 3,
            exec_secs: 10,
            bytes_in: 100,
            bytes_out: 250,
            ..Default::default()
        },
    );
    core.fleet.rmm.usage.record(
        GroupBy::Worker,
        "fin",
        7_200,
        &Counters {
            rpc_count: 2,
            exec_secs: 5,
            bytes_in: 50,
            bytes_out: 100,
            ..Default::default()
        },
    );
    core.fleet.rmm.usage.record(
        GroupBy::Worker,
        "eng",
        3_600,
        &Counters {
            rpc_count: 7,
            exec_secs: 40,
            bytes_in: 500,
            bytes_out: 1000,
            ..Default::default()
        },
    );

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    // Use small rate_limit_rpm=30 -> burst=15 tokens so burst test is fast and deterministic.
    let admin_cfg = AdminServerConfig {
        listen: admin_addr.to_string(),
        admin_token: Some(ROOT_TOKEN.to_string()),
        extra_hosts: Vec::new(),
        tls: None,
        insecure_non_loopback: false,
        agent_cfg: test_agent_cfg(),
        rate_limit_rpm: Some(30),
    };
    let agent = AdminAgent::new(core.clone(), admin_cfg.agent_cfg.clone());
    let srv_task = tokio::spawn(serve_admin_with_listener(
        admin_listener,
        admin_cfg,
        core.clone(),
        agent,
    ));

    let root_bearer = format!("Bearer {ROOT_TOKEN}");

    // Mint two independent managed admin tokens: `tok_fin` (scoped to dept:finance) and `tok_burst`.
    let mk_fin = send_http(
        admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &root_bearer)],
        Some(&json!({ "name": "fin-user", "role": "admin", "admin_level": "viewer", "ttl_secs": 3600 }).to_string()),
    )
    .await;
    assert_eq!(mk_fin.status, 201, "{}", mk_fin.body);
    let fin_bearer = format!("Bearer {}", mk_fin.json()["secret"].as_str().unwrap());

    let mk_burst = send_http(
        admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &root_bearer)],
        Some(&json!({ "name": "burst-user", "role": "admin", "admin_level": "admin", "ttl_secs": 3600 }).to_string()),
    )
    .await;
    assert_eq!(mk_burst.status, 201, "{}", mk_burst.body);
    let burst_bearer = format!("Bearer {}", mk_burst.json()["secret"].as_str().unwrap());

    // Scope `fin-user` to `dept:finance` via group binding.
    let grp = send_http(
        admin_addr,
        "POST",
        "/api/groups",
        &[("Authorization", &root_bearer)],
        Some(&json!({ "subject": "token:fin-user", "role": "viewer", "scope_tags": ["dept:finance"] }).to_string()),
    )
    .await;
    assert_eq!(grp.status, 201, "{}", grp.body);

    // 1. GET /api/usage aggregate total & timeline: unscoped vs scoped.
    let u_all = send_http(
        admin_addr,
        "GET",
        "/api/usage?group_by=worker",
        &[("Authorization", &burst_bearer)],
        None,
    )
    .await;
    assert_eq!(u_all.status, 200, "{}", u_all.body);
    assert_eq!(u_all.header("x-ratelimit-remaining"), Some("14"));
    let uj = u_all.json();
    assert_eq!(uj["group_by"], "worker");
    assert_eq!(uj["row_count"], 2);
    assert_eq!(uj["total"]["rpc_count"], 12); // 3 + 2 + 7
    assert_eq!(uj["total"]["exec_secs"], 55); // 10 + 5 + 40
    assert_eq!(uj["rate_limit"]["rpm"], 30);
    assert_eq!(uj["rate_limit"]["burst"], 15);
    let timeline = uj["timeline"].as_array().unwrap();
    assert_eq!(timeline.len(), 2);
    assert_eq!(timeline[0][0], 3_600);
    assert_eq!(timeline[0][1]["rpc_count"], 10); // fin(3) + eng(7)
    assert_eq!(timeline[1][0], 7_200);
    assert_eq!(timeline[1][1]["rpc_count"], 2); // fin(2)

    let u_scoped = send_http(
        admin_addr,
        "GET",
        "/api/usage?group_by=worker",
        &[("Authorization", &fin_bearer)],
        None,
    )
    .await;
    assert_eq!(u_scoped.status, 200, "{}", u_scoped.body);
    assert_eq!(u_scoped.header("x-ratelimit-remaining"), Some("14"));
    let usj = u_scoped.json();
    assert_eq!(usj["row_count"], 1);
    assert_eq!(usj["usage"][0]["id"], "fin");
    assert_eq!(usj["total"]["rpc_count"], 5); // ONLY fin (3 + 2), NOT eng!
    assert_eq!(usj["total"]["exec_secs"], 15);
    assert_eq!(usj["timeline"][0][1]["rpc_count"], 3);

    // 2. Per-token rate limiting: exhaust `burst_bearer` (1 token already spent -> 14 left).
    let mut hit_429 = None;
    for _ in 0..20 {
        let r = send_http(
            admin_addr,
            "GET",
            "/api/workers",
            &[("Authorization", &burst_bearer)],
            None,
        )
        .await;
        if r.status == 429 {
            hit_429 = Some(r);
            break;
        }
        assert_eq!(r.status, 200);
    }
    let limited = hit_429.expect("expected 429 on burst token");
    assert!(limited.header("retry-after").is_some());
    assert_eq!(limited.header("x-ratelimit-remaining"), Some("0"));
    assert!(limited.json()["retry_after"].as_u64().unwrap() >= 1);

    // The same endpoint remains available to a different bearer token.
    let other_ok = send_http(
        admin_addr,
        "GET",
        "/api/workers",
        &[("Authorization", &fin_bearer)],
        None,
    )
    .await;
    assert_eq!(other_ok.status, 200, "{}", other_ok.body);

    // Coalesced `admin.rate_limited` audit record was logged.
    let audit = send_http(
        admin_addr,
        "GET",
        "/api/audit?action=admin.rate_limited",
        &[("Authorization", &root_bearer)],
        None,
    )
    .await;
    assert_eq!(audit.status, 200, "{}", audit.body);
    assert!(
        audit.body.contains("admin.rate_limited"),
        "expected admin.rate_limited audit entry: {}",
        audit.body
    );

    // 3. /api/events SSE emits sanitized `event: alert` on FleetEvent::RmmAlert without leaking secrets.
    let mut sse_stream = TcpStream::connect(admin_addr).await.unwrap();
    let sse_req = format!(
        "GET /api/events HTTP/1.1\r\nHost: {admin_addr}\r\nAuthorization: {root_bearer}\r\n\r\n"
    );
    sse_stream.write_all(sse_req.as_bytes()).await.unwrap();
    let mut sse_reader = BufReader::new(sse_stream);

    // Read HTTP 200 SSE response headers.
    let mut status_line = String::new();
    sse_reader.read_line(&mut status_line).await.unwrap();
    assert!(status_line.contains("200 OK"), "{status_line}");
    loop {
        let mut hdr = String::new();
        sse_reader.read_line(&mut hdr).await.unwrap();
        if hdr == "\r\n" || hdr.is_empty() {
            break;
        }
    }

    // Emit an RmmAlert containing sensitive fields that MUST be stripped.
    core.emit_fleet_event(FleetEvent::RmmAlert {
        event: "task.failed".to_string(),
        data: json!({
            "worker": "fin",
            "task_id": "task-77",
            "command": "cat /etc/shadow && echo TOP_SECRET_CMD",
            "stderr": "password=SUPER_SECRET_STDERR",
            "secret": "mht_leaked_token_secret",
        }),
        ts_ms: 1_700_000_123_000,
    });

    // Read SSE frame lines with timeout.
    let mut event_name = String::new();
    let mut data_line = String::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let mut line = String::new();
            sse_reader.read_line(&mut line).await.unwrap();
            let trimmed = line.trim();
            if let Some(ev) = trimmed.strip_prefix("event: ") {
                event_name = ev.to_string();
            } else if let Some(d) = trimmed.strip_prefix("data: ") {
                data_line = d.to_string();
            } else if trimmed.is_empty() && !data_line.is_empty() {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for SSE alert");

    assert_eq!(event_name, "alert");
    let alert_json: Value = serde_json::from_str(&data_line).unwrap();
    assert_eq!(alert_json["kind"], "task.failed");
    assert_eq!(alert_json["worker_id"], "fin");
    assert_eq!(alert_json["ts_ms"], 1_700_000_123_000u64);
    for forbidden in [
        "/etc/shadow",
        "TOP_SECRET_CMD",
        "SUPER_SECRET_STDERR",
        "mht_leaked_token_secret",
    ] {
        assert!(
            !data_line.contains(forbidden),
            "SSE alert leaked `{forbidden}`: {data_line}"
        );
    }

    srv_task.abort();
}
