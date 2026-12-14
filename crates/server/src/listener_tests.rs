//! Listener-level tests: PROXY protocol on the real fleet and admin listeners (U11) and the
//! bearer-authenticated settings and token helper HTTP API (U2, U9, U10).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use harness_core::proxy_proto::{CidrAllowlist, ProxyProtocolConfig, V2_SIGNATURE};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::admin::AdminServerConfig;
use crate::admin::agent::{AdminAgent, AdminAgentConfig};
use crate::admin::api::serve_admin_with_listener;
use crate::config::BackendPreset;
use crate::fleet::audit::AuditQuery;
use crate::fleet::proto::{FLEET_PROTO_VERSION, FleetServerConfig};
use crate::fleet::server::FleetState;
use crate::remote::{ServerConfig, serve_with_listener};

const ADMIN_TOKEN: &str = "listener-test-admin-token-0123456789";

fn fleet_config(trusted: &[&str]) -> FleetServerConfig {
    let mut proxy = ProxyProtocolConfig::new(CidrAllowlist::from_cidrs(trusted).unwrap());
    proxy.header_timeout = Duration::from_millis(300);
    FleetServerConfig {
        proxy_protocol: proxy,
        ..FleetServerConfig::default()
    }
}

fn v1(source: &str) -> Vec<u8> {
    format!("PROXY TCP4 {source} 127.0.0.1 4242 443\r\n").into_bytes()
}

fn v2(source: [u8; 4]) -> Vec<u8> {
    let mut header = V2_SIGNATURE.to_vec();
    header.extend_from_slice(&[0x21, 0x11, 0, 12]);
    header.extend_from_slice(&source);
    header.extend_from_slice(&[127, 0, 0, 1]);
    header.extend_from_slice(&4242u16.to_be_bytes());
    header.extend_from_slice(&443u16.to_be_bytes());
    header
}

/// Sends `bytes` and returns whatever the server answers before closing or going quiet.
async fn exchange(addr: SocketAddr, bytes: &[u8]) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let _ = stream.write_all(bytes).await;
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match tokio::time::timeout(Duration::from_secs(2), stream.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => {
                out.extend_from_slice(&chunk[..n]);
                if out.ends_with(b"\n") && out.starts_with(b"{") {
                    break;
                }
            }
            _ => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn spawn_fleet(trusted: &[&str]) -> (SocketAddr, Arc<FleetState>) {
    let fleet = fleet_config(trusted);
    let state = Arc::new(FleetState::new(fleet.clone(), Some("legacy-token".into())));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cfg = ServerConfig {
        listen: addr.to_string(),
        token: Some("legacy-token".into()),
        default_backend: BackendPreset::Agy,
        custom_cmd: None,
        allow_agent_tools: false,
        fleet,
        tls: None,
        idle_release: Duration::ZERO,
        remote_use_accounts: true,
        remote_allow_account_pin: true,
        ..Default::default()
    };
    tokio::spawn(serve_with_listener(listener, cfg, Arc::clone(&state)));
    (addr, state)
}

fn bad_ctl_hello() -> Vec<u8> {
    let mut line = json!({
        "type": "ctl_hello", "proto": FLEET_PROTO_VERSION, "token": "wrong", "client": "t",
    })
    .to_string()
    .into_bytes();
    line.push(b'\n');
    line
}

fn audit_peers(state: &FleetState) -> Vec<String> {
    state
        .audit
        .recent(&AuditQuery {
            limit: 100,
            ..AuditQuery::default()
        })
        .into_iter()
        .filter_map(|r| r.actor.peer)
        .collect()
}

#[tokio::test]
async fn fleet_listener_uses_proxy_v1_and_v2_client_address() {
    let (addr, state) = spawn_fleet(&["127.0.0.1/32"]).await;
    for header in [v1("203.0.113.7"), v2([198, 51, 100, 9])] {
        let reply = exchange(addr, &[header, bad_ctl_hello()].concat()).await;
        assert!(reply.contains("\"ok\":false"), "{reply}");
    }
    let peers = audit_peers(&state);
    assert!(peers.contains(&"203.0.113.7:4242".to_string()), "{peers:?}");
    assert!(
        peers.contains(&"198.51.100.9:4242".to_string()),
        "{peers:?}"
    );
}

#[tokio::test]
async fn fleet_listener_fails_closed() {
    let (addr, state) = spawn_fleet(&["127.0.0.1/32"]).await;
    // Missing, malformed and truncated headers get no response at all.
    assert_eq!(exchange(addr, &bad_ctl_hello()).await, "");
    let bad = [b"PROXY TCP4 nope\r\n".to_vec(), bad_ctl_hello()].concat();
    assert_eq!(exchange(addr, &bad).await, "");
    assert_eq!(exchange(addr, b"PROXY TCP4 1.2.").await, "");
    assert!(audit_peers(&state).is_empty());

    // Headers from a peer outside the allowlist are spoofing.
    let (addr, state) = spawn_fleet(&["10.0.0.0/8"]).await;
    for header in [v1("203.0.113.7"), v2([203, 0, 113, 7])] {
        assert_eq!(
            exchange(addr, &[header, bad_ctl_hello()].concat()).await,
            ""
        );
    }
    assert!(audit_peers(&state).is_empty());
    // Direct clients outside the allowlist keep their socket address.
    assert!(
        exchange(addr, &bad_ctl_hello())
            .await
            .contains("\"ok\":false")
    );
    assert!(audit_peers(&state)[0].starts_with("127.0.0.1:"));
}

struct Admin {
    addr: SocketAddr,
    state: Arc<FleetState>,
}

async fn spawn_admin(trusted: &[&str]) -> Admin {
    let state = Arc::new(FleetState::new(fleet_config(trusted), None));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let agent_cfg = AdminAgentConfig {
        default_backend: BackendPreset::Agy,
        custom_cmd: None,
        fleet_addr: "127.0.0.1:1".to_string(),
        fleet_tls: None,
        autoapprove: false,
        ..AdminAgentConfig::default()
    };
    let cfg = AdminServerConfig {
        listen: addr.to_string(),
        admin_token: Some(ADMIN_TOKEN.to_string()),
        extra_hosts: Vec::new(),
        tls: None,
        insecure_non_loopback: false,
        agent_cfg: agent_cfg.clone(),
        rate_limit_rpm: None,
    };
    let core = state.admin_core();
    let agent = AdminAgent::new(core.clone(), agent_cfg);
    tokio::spawn(serve_admin_with_listener(listener, cfg, core, agent));
    Admin { addr, state }
}

struct Reply {
    status: u16,
    body: Value,
}

impl Admin {
    fn request(&self, method: &str, path: &str, headers: &str, body: &str) -> Vec<u8> {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.addr,
            body.len()
        )
        .into_bytes()
    }

    async fn send(&self, bytes: &[u8]) -> Reply {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(bytes).await.unwrap();
        let mut raw = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut raw))
            .await
            .unwrap()
            .unwrap();
        let text = String::from_utf8_lossy(&raw);
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        Reply {
            status: head
                .split(' ')
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            body: serde_json::from_str(body).unwrap_or(Value::Null),
        }
    }

    async fn call(&self, method: &str, path: &str, body: Value) -> Reply {
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let bearer = format!("Authorization: Bearer {ADMIN_TOKEN}\r\n");
        self.send(&self.request(method, path, &bearer, &body)).await
    }
}

#[tokio::test]
async fn admin_listener_applies_proxy_protocol_before_http() {
    let admin = spawn_admin(&["127.0.0.1/32"]).await;
    let bearer = format!("Authorization: Bearer {ADMIN_TOKEN}\r\n");
    let patch = admin.request("PATCH", "/api/settings", &bearer, "{}");

    for header in [v1("203.0.113.7"), v2([198, 51, 100, 9])] {
        let r = admin.send(&[header, patch.clone()].concat()).await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let peers = audit_peers(&admin.state);
    assert!(peers.contains(&"203.0.113.7:4242".to_string()), "{peers:?}");
    assert!(
        peers.contains(&"198.51.100.9:4242".to_string()),
        "{peers:?}"
    );

    // Missing header from a trusted source: dropped without a response.
    assert_eq!(exchange(admin.addr, &patch).await, "");

    // Bearer authentication failures are limited by the forwarded address.
    let wrong = admin.request(
        "GET",
        "/api/settings",
        "Authorization: Bearer wrong\r\n",
        "",
    );
    let from = |ip: &str| [v1(ip), wrong.clone()].concat();
    for _ in 0..5 {
        assert_eq!(admin.send(&from("192.0.2.1")).await.status, 401);
    }
    assert_eq!(admin.send(&from("192.0.2.1")).await.status, 429);
    assert_eq!(admin.send(&from("192.0.2.2")).await.status, 401);

    let untrusted = spawn_admin(&["10.0.0.0/8"]).await;
    let spoof = [v1("203.0.113.7"), patch].concat();
    assert_eq!(exchange(untrusted.addr, &spoof).await, "");
}

#[tokio::test]
async fn admin_listener_root_returns_json_not_found() {
    let admin = spawn_admin(&[]).await;
    let request = admin.request("GET", "/", "", "");
    let reply = admin.send(&request).await;
    assert_eq!(reply.status, 404);
    assert_eq!(reply.body, json!({ "error": "not found" }));
}

#[tokio::test]
async fn bearer_settings_patch_and_security_lowering_audit() {
    let admin = spawn_admin(&[]).await;
    let patch = |body| admin.call("PATCH", "/api/settings", body);

    let r = admin.call("GET", "/api/settings", Value::Null).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["settings"]["require_worker_approval"], false);
    assert_eq!(r.body["fields"]["max_acp"]["restart_required"], true);

    let r = patch(json!({ "require_worker_approval": true, "shell_recording": "required" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(admin.state.settings.get().require_worker_approval);
    assert_eq!(r.body["lowered"], json!([]));
    assert_eq!(patch(json!({ "unknown_key": 1 })).await.status, 400);

    let r = patch(json!({ "require_worker_approval": false })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!admin.state.settings.get().require_worker_approval);
    assert_eq!(r.body["lowered"], json!(["require_worker_approval"]));

    let r = admin
        .call(
            "GET",
            "/api/audit?action=settings.security_lowered",
            Value::Null,
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let records = r.body["records"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record["action"], "settings.security_lowered");
    assert_eq!(record["actor"]["role"], "admin_bearer");
    assert_eq!(record["outcome"], "ok");
    assert_eq!(
        record["detail"]["fields"],
        json!(["require_worker_approval"])
    );
    assert!(!r.body.to_string().contains(ADMIN_TOKEN));
}

#[tokio::test]
async fn token_presets_default_ttl_expiry_flag_and_renew() {
    let admin = spawn_admin(&[]).await;
    let r = admin.call("GET", "/api/tokens/presets", Value::Null).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let presets = r.body["presets"].as_array().unwrap().clone();
    let ids: Vec<_> = presets.iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["readonly-ctl", "full-ctl-24h", "ci-exec-tag"]);
    for preset in &presets {
        let r = admin
            .call("POST", "/api/tokens", preset["request"].clone())
            .await;
        assert_eq!(r.status, 201, "{}", r.body);
    }

    // A TTL is mandatory until a default is configured.
    let no_ttl = json!({ "name": "d", "role": "ctl" });
    let r = admin.call("POST", "/api/tokens", no_ttl.clone()).await;
    assert_eq!(r.status, 400, "{}", r.body);
    let r = admin
        .call(
            "PATCH",
            "/api/settings",
            json!({ "default_token_ttl_secs": 3600 }),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let created = admin.call("POST", "/api/tokens", no_ttl).await;
    assert_eq!(created.status, 201, "{}", created.body);
    assert_eq!(created.body["token"]["expiring_soon"], true);
    let id = created.body["token"]["id"].as_str().unwrap().to_string();
    let old_secret = created.body["secret"].as_str().unwrap().to_string();

    let list = admin.call("GET", "/api/tokens", Value::Null).await;
    assert_eq!(list.status, 200, "{}", list.body);
    let soon = |name: &str| {
        list.body["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap()["expiring_soon"]
            .clone()
    };
    assert_eq!(soon("full-ctl-24h"), true);
    assert_eq!(soon("ci-exec-tag"), false);

    let path = format!("/api/tokens/{id}/renew");
    let renewed = admin
        .call("POST", &path, json!({ "ttl_secs": 30 * 86_400 }))
        .await;
    assert_eq!(renewed.status, 200, "{}", renewed.body);
    assert_eq!(renewed.body["token"]["expiring_soon"], false);
    let new_secret = renewed.body["secret"].as_str().unwrap();
    assert_ne!(new_secret, old_secret);
    let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let auth = |s: &str| {
        admin
            .state
            .tokens
            .authenticate(crate::fleet::tokens::Role::Ctl, Some(s), peer)
    };
    assert!(auth(&old_secret).is_err());
    assert!(auth(new_secret).is_ok());

    let audit = admin.state.audit.recent(&AuditQuery {
        limit: 10,
        action_prefix: Some("token.renew".to_string()),
        ..AuditQuery::default()
    });
    assert_eq!(audit.len(), 1);
    assert!(!serde_json::to_string(&audit).unwrap().contains(new_secret));

    // Revoked tokens cannot be renewed.
    admin
        .state
        .tokens
        .set_status(&id, crate::fleet::tokens::TokenStatus::Revoked)
        .unwrap();
    assert!(admin.state.tokens.renew(&id, 3600, true).is_err());
}
