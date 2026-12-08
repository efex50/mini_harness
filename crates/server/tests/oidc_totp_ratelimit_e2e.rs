//! E2E integration tests for OIDC SSO (against a localhost HTTPS mock IdP),
//! step-up TOTP 2FA (token + SSO sessions), per-token rate limiting,
//! `GET /api/usage` scoped aggregates, and sanitized `/api/events` SSE alerts.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use server::admin::agent::{AdminAgent, AdminAgentConfig};
use server::admin::oidc::{OidcConfig, pkce_challenge};
use server::admin::totp::{base32_decode, totp_at_step};
use server::admin::{AdminServerConfig, ShellRecording, serve_admin_with_listener};
use server::config::BackendPreset;
use server::fleet::events::FleetEvent;
use server::fleet::proto::{FleetServerConfig, WorkerHello, WorkerInfo, b64_encode};
use server::fleet::server::FleetState;
use server::fleet::store_util::now_unix;
use server::fleet::tokens::AdminLevel;
use server::fleet::usage::{Counters, GroupBy};
use server::tls::{TlsServerOptions, build_tls_acceptor};

const ROOT_TOKEN: &str = "e2e-oidc-totp-root-secret-token";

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

    fn headers_all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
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

fn extract_cookie(resp: &RawResp, name: &str) -> Option<String> {
    for h in resp.headers_all("set-cookie") {
        let first = h.split(';').next().unwrap_or("").trim();
        if let Some(val) = first.strip_prefix(&format!("{name}="))
            && !val.is_empty()
        {
            return Some(val.to_string());
        }
    }
    None
}

fn url_query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                if let Some(b) = std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    out.push(b);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn b64url(data: &[u8]) -> String {
    b64_encode(data)
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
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

/// Spawns a localhost HTTPS mock OIDC IdP supporting:
/// - `GET /.well-known/openid-configuration`
/// - `POST /token` (verifying `code`, `client_id`, `client_secret`, and PKCE S256 `code_verifier`)
async fn spawn_mock_oidc_idp(
    dir: &std::path::Path,
) -> (
    String,
    std::path::PathBuf,
    Arc<Mutex<HashMap<String, (String, String)>>>,
    tokio::task::JoinHandle<()>,
) {
    let cert_path = dir.join("idp.crt");
    let key_path = dir.join("idp.key");
    let certified =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string(), "localhost".to_string()])
            .unwrap();
    std::fs::write(&cert_path, certified.cert.pem()).unwrap();
    std::fs::write(&key_path, certified.key_pair.serialize_pem()).unwrap();

    let acceptor = build_tls_acceptor(&TlsServerOptions {
        cert_path: cert_path.clone(),
        key_path,
    })
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let issuer = format!("https://127.0.0.1:{}", addr.port());

    // Issued authorization codes: code -> (expected_code_challenge, nonce)
    let codes: Arc<Mutex<HashMap<String, (String, String)>>> = Arc::new(Mutex::new(HashMap::new()));
    let codes_srv = Arc::clone(&codes);
    let issuer_srv = issuer.clone();

    let handle = tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acc = acceptor.clone();
            let codes = Arc::clone(&codes_srv);
            let issuer = issuer_srv.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acc.accept(tcp).await else {
                    return;
                };
                let mut buf = vec![0u8; 16 * 1024];
                let mut total = 0usize;
                loop {
                    let n = match tls.read(&mut buf[total..]).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    total += n;
                    if let Some(split) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..split]);
                        let cl: usize = head
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if total >= split + 4 + cl {
                            break;
                        }
                    }
                    if total == buf.len() {
                        break;
                    }
                }
                let raw = String::from_utf8_lossy(&buf[..total]);
                let Some((head, body)) = raw.split_once("\r\n\r\n") else {
                    return;
                };
                let first_line = head.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");

                let (status, resp_body) =
                    if method == "GET" && path == "/.well-known/openid-configuration" {
                        (
                            "200 OK",
                            json!({
                                "issuer": issuer,
                                "authorization_endpoint": format!("{issuer}/authorize"),
                                "token_endpoint": format!("{issuer}/token"),
                            })
                            .to_string(),
                        )
                    } else if method == "POST" && path == "/token" {
                        let mut form: HashMap<String, String> = HashMap::new();
                        for pair in body.split('&') {
                            if let Some((k, v)) = pair.split_once('=') {
                                form.insert(percent_decode(k), percent_decode(v));
                            }
                        }
                        let code = form.get("code").cloned().unwrap_or_default();
                        let verifier = form.get("code_verifier").cloned().unwrap_or_default();
                        let client_id = form.get("client_id").cloned().unwrap_or_default();
                        let client_secret = form.get("client_secret").cloned().unwrap_or_default();
                        let entry = codes.lock().unwrap().remove(&code);
                        match entry {
                            Some((expected_challenge, nonce))
                                if client_id == "mh-panel"
                                    && client_secret == "mock-idp-secret"
                                    && pkce_challenge(&verifier) == expected_challenge =>
                            {
                                let claims = json!({
                                    "iss": issuer,
                                    "aud": "mh-panel",
                                    "exp": now_unix() + 600,
                                    "nonce": nonce,
                                    "sub": "alice-sub-001",
                                    "email": "alice@example.com",
                                    "groups": ["platform-admins"],
                                });
                                let id_token = format!(
                                    "{}.{}.sig",
                                    b64url(br#"{"alg":"RS256","typ":"JWT"}"#),
                                    b64url(claims.to_string().as_bytes())
                                );
                                ("200 OK", json!({ "id_token": id_token }).to_string())
                            }
                            _ => (
                                "400 Bad Request",
                                json!({ "error": "invalid_grant" }).to_string(),
                            ),
                        }
                    } else {
                        ("404 Not Found", json!({ "error": "not found" }).to_string())
                    };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = tls.write_all(resp.as_bytes()).await;
                let _ = tls.flush().await;
                let _ = tls.shutdown().await;
            });
        }
    });

    (issuer, cert_path, codes, handle)
}

#[tokio::test]
async fn oidc_sso_flow_and_sso_totp_step_up_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let (issuer, ca_cert, idp_codes, idp_task) = spawn_mock_oidc_idp(dir.path()).await;

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();

    // Write oidc.json next to tokens.json.
    let oidc_cfg = OidcConfig {
        issuer: issuer.clone(),
        client_id: "mh-panel".to_string(),
        client_secret: "mock-idp-secret".to_string(),
        redirect_uri: format!("http://{admin_addr}/auth/oidc/callback"),
        scopes: vec!["openid".into(), "profile".into(), "email".into()],
        group_claim: "groups".to_string(),
        group_role_map: HashMap::from([("platform-admins".to_string(), AdminLevel::Admin)]),
        ca_cert: Some(ca_cert),
    };
    std::fs::write(
        dir.path().join("oidc.json"),
        serde_json::to_vec(&oidc_cfg).unwrap(),
    )
    .unwrap();

    let fleet_cfg = FleetServerConfig {
        token_store_path: Some(dir.path().join("tokens.json")),
        ..Default::default()
    };
    let state = Arc::new(FleetState::try_new(fleet_cfg, None).unwrap());
    let core = state.admin_core();

    let admin_cfg = AdminServerConfig {
        listen: admin_addr.to_string(),
        guacd_addr: None,
        admin_token: Some(ROOT_TOKEN.to_string()),
        extra_hosts: Vec::new(),
        tls: None,
        insecure_non_loopback: false,
        step_up_window: Some(Duration::from_millis(250)),
        agent_cfg: test_agent_cfg(),
        shell_recording: ShellRecording::Off,
        shell_record_input: false,
        rate_limit_rpm: None,
    };
    let agent = AdminAgent::new(core.clone(), admin_cfg.agent_cfg.clone());
    let srv_task = tokio::spawn(serve_admin_with_listener(
        admin_listener,
        admin_cfg,
        core.clone(),
        agent,
    ));

    // 1. Start OIDC login: discovery -> 302 redirect with PKCE S256 + state cookie.
    let login_resp = send_http(admin_addr, "GET", "/auth/oidc/login", &[], None).await;
    assert_eq!(login_resp.status, 302, "{}", login_resp.body);
    let location = login_resp.header("location").expect("Location header");
    assert!(location.starts_with(&format!("{issuer}/authorize?")));
    assert_eq!(
        url_query_param(location, "code_challenge_method").as_deref(),
        Some("S256")
    );
    let state_param = url_query_param(location, "state").expect("state param");
    let challenge = url_query_param(location, "code_challenge").expect("PKCE challenge");
    let nonce = url_query_param(location, "nonce").expect("nonce param");
    let state_cookie = extract_cookie(&login_resp, "mh_oidc_state").expect("state cookie");
    assert_eq!(state_param, state_cookie);

    // Mock IdP authorizes user and issues authorization code bound to PKCE challenge + nonce.
    let auth_code = "mock-auth-code-xyz";
    idp_codes
        .lock()
        .unwrap()
        .insert(auth_code.to_string(), (challenge, nonce));

    // 2. Callback: exchanges code over HTTPS + validates ID token claims -> SSO cookie session.
    let cb_target = format!("/auth/oidc/callback?code={auth_code}&state={state_param}");
    let cb_cookie_hdr = format!("mh_oidc_state={state_cookie}");
    let cb_resp = send_http(
        admin_addr,
        "GET",
        &cb_target,
        &[("Cookie", &cb_cookie_hdr)],
        None,
    )
    .await;
    assert_eq!(cb_resp.status, 200, "{}", cb_resp.body);
    let sid = extract_cookie(&cb_resp, "mh_admin").expect("mh_admin session cookie");
    let cookie_hdr = format!("mh_admin={sid}");
    let origin = format!("http://{admin_addr}");

    // 3. Check GET /api/session reports authenticated SSO user, totp_enrolled=false.
    let sess = send_http(
        admin_addr,
        "GET",
        "/api/session",
        &[("Cookie", &cookie_hdr)],
        None,
    )
    .await;
    assert_eq!(sess.status, 200);
    let sj = sess.json();
    assert_eq!(sj["authenticated"], true);
    assert_eq!(sj["is_sso"], true);
    assert_eq!(sj["sso_enabled"], true);
    assert_eq!(sj["totp_enrolled"], false);
    assert_eq!(sj["token_name"], "alice@example.com");
    let csrf = sj["csrf"].as_str().unwrap().to_string();

    // 4. Enroll TOTP for the SSO user (step-up is fresh right after login).
    let enroll = send_http(
        admin_addr,
        "POST",
        "/api/totp/enroll",
        &[
            ("Cookie", &cookie_hdr),
            ("Origin", &origin),
            ("X-MH-CSRF", &csrf),
        ],
        Some("{}"),
    )
    .await;
    assert_eq!(enroll.status, 200, "{}", enroll.body);
    let secret_b32 = enroll.json()["secret_b32"].as_str().unwrap().to_string();
    let otpauth = enroll.json()["otpauth_uri"].as_str().unwrap().to_string();
    assert!(otpauth.starts_with("otpauth://totp/mini_harness:"));
    let secret = base32_decode(&secret_b32).unwrap();

    // Confirm using step - 1 so current step remains unused for immediate reauth test.
    let confirm_code = totp_at_step(&secret, (now_unix() / 30) - 1);
    let confirm = send_http(
        admin_addr,
        "POST",
        "/api/totp/confirm",
        &[
            ("Cookie", &cookie_hdr),
            ("Origin", &origin),
            ("X-MH-CSRF", &csrf),
        ],
        Some(&json!({ "code": confirm_code }).to_string()),
    )
    .await;
    assert_eq!(confirm.status, 200, "{}", confirm.body);
    assert_eq!(confirm.json()["enrolled"], true);
    assert_eq!(
        confirm.json()["recovery_codes"].as_array().unwrap().len(),
        8
    );

    // /api/session now shows totp_enrolled: true, is_sso: true.
    let sess2 = send_http(
        admin_addr,
        "GET",
        "/api/session",
        &[("Cookie", &cookie_hdr)],
        None,
    )
    .await;
    assert_eq!(sess2.json()["totp_enrolled"], true);
    assert_eq!(sess2.json()["is_sso"], true);

    // 5. Wait for step-up window (250ms) to expire.
    tokio::time::sleep(Duration::from_millis(320)).await;
    let blocked = send_http(
        admin_addr,
        "POST",
        "/api/tokens",
        &[
            ("Cookie", &cookie_hdr),
            ("Origin", &origin),
            ("X-MH-CSRF", &csrf),
        ],
        Some(&json!({ "name": "t1", "role": "ctl", "ttl_secs": 60 }).to_string()),
    )
    .await;
    assert_eq!(blocked.status, 403, "{}", blocked.body);
    assert_eq!(blocked.json()["step_up_required"], true);

    // 6. SSO /api/reauth with TOTP ONLY (NO fleet token!) succeeds and forces remember_session=false.
    let reauth_code = totp_at_step(&secret, now_unix() / 30);
    let reauth = send_http(
        admin_addr,
        "POST",
        "/api/reauth",
        &[
            ("Cookie", &cookie_hdr),
            ("Origin", &origin),
            ("X-MH-CSRF", &csrf),
        ],
        Some(&json!({ "totp_code": reauth_code, "remember_session": true }).to_string()),
    )
    .await;
    assert_eq!(reauth.status, 200, "{}", reauth.body);
    assert_eq!(reauth.json()["ok"], true);
    assert_eq!(reauth.json()["remember_session"], false);
    assert!(reauth.json()["step_up_remaining_secs"].as_u64().unwrap() > 0);

    // Protected action now succeeds!
    let created = send_http(
        admin_addr,
        "POST",
        "/api/tokens",
        &[
            ("Cookie", &cookie_hdr),
            ("Origin", &origin),
            ("X-MH-CSRF", &csrf),
        ],
        Some(&json!({ "name": "t1", "role": "ctl", "ttl_secs": 60 }).to_string()),
    )
    .await;
    assert_eq!(created.status, 201, "{}", created.body);

    srv_task.abort();
    idp_task.abort();
}

#[tokio::test]
async fn token_cookie_totp_step_up_replay_recovery_and_admin_reset_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let fleet_cfg = FleetServerConfig {
        token_store_path: Some(dir.path().join("tokens.json")),
        ..Default::default()
    };
    let state = Arc::new(FleetState::try_new(fleet_cfg, None).unwrap());
    let core = state.admin_core();

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let admin_cfg = AdminServerConfig {
        listen: admin_addr.to_string(),
        guacd_addr: None,
        admin_token: Some(ROOT_TOKEN.to_string()),
        extra_hosts: Vec::new(),
        tls: None,
        insecure_non_loopback: false,
        step_up_window: Some(Duration::from_millis(300)),
        agent_cfg: test_agent_cfg(),
        shell_recording: ShellRecording::Off,
        shell_record_input: false,
        rate_limit_rpm: None,
    };
    let agent = AdminAgent::new(core.clone(), admin_cfg.agent_cfg.clone());
    let srv_task = tokio::spawn(serve_admin_with_listener(
        admin_listener,
        admin_cfg,
        core.clone(),
        agent,
    ));

    let origin = format!("http://{admin_addr}");

    // Login with CLI admin token cookie.
    let login = send_http(
        admin_addr,
        "POST",
        "/api/login",
        &[("Origin", &origin)],
        Some(&json!({ "token": ROOT_TOKEN }).to_string()),
    )
    .await;
    assert_eq!(login.status, 200);
    let sid = extract_cookie(&login, "mh_admin").unwrap();
    let csrf = login.json()["csrf"].as_str().unwrap().to_string();
    let cookie = format!("mh_admin={sid}");
    let auth_hdrs = [
        ("Cookie", cookie.as_str()),
        ("Origin", origin.as_str()),
        ("X-MH-CSRF", csrf.as_str()),
    ];

    // Status initially unenrolled.
    let st0 = send_http(
        admin_addr,
        "GET",
        "/api/totp/status",
        &[("Cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(st0.status, 200);
    assert_eq!(st0.json()["enrolled"], false);
    assert_eq!(st0.json()["recovery_remaining"], 0);

    // Enroll + confirm.
    let enroll = send_http(
        admin_addr,
        "POST",
        "/api/totp/enroll",
        &auth_hdrs,
        Some("{}"),
    )
    .await;
    assert_eq!(enroll.status, 200);
    let secret = base32_decode(enroll.json()["secret_b32"].as_str().unwrap()).unwrap();
    let code_prev = totp_at_step(&secret, (now_unix() / 30) - 1);
    let confirm = send_http(
        admin_addr,
        "POST",
        "/api/totp/confirm",
        &auth_hdrs,
        Some(&json!({ "code": code_prev }).to_string()),
    )
    .await;
    assert_eq!(confirm.status, 200, "{}", confirm.body);
    let recovery_codes: Vec<String> = confirm.json()["recovery_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(recovery_codes.len(), 8);

    // Duplicate enroll rejected with 409.
    let enroll_dup = send_http(
        admin_addr,
        "POST",
        "/api/totp/enroll",
        &auth_hdrs,
        Some("{}"),
    )
    .await;
    assert_eq!(enroll_dup.status, 409);

    // Wait for step-up window to expire.
    tokio::time::sleep(Duration::from_millis(360)).await;

    // Missing TOTP on /api/reauth returns 401 { totp_required: true }.
    let missing_totp = send_http(
        admin_addr,
        "POST",
        "/api/reauth",
        &auth_hdrs,
        Some(&json!({ "token": ROOT_TOKEN }).to_string()),
    )
    .await;
    assert_eq!(missing_totp.status, 401, "{}", missing_totp.body);
    assert_eq!(missing_totp.json()["totp_required"], true);

    // Valid token + current TOTP succeeds and forces remember_session=false.
    let code_curr = totp_at_step(&secret, now_unix() / 30);
    let ok_reauth = send_http(
        admin_addr,
        "POST",
        "/api/reauth",
        &auth_hdrs,
        Some(
            &json!({ "token": ROOT_TOKEN, "totp_code": code_curr, "remember_session": true })
                .to_string(),
        ),
    )
    .await;
    assert_eq!(ok_reauth.status, 200, "{}", ok_reauth.body);
    assert_eq!(ok_reauth.json()["remember_session"], false);

    // Replay of the exact same TOTP code fails with 401!
    let replay = send_http(
        admin_addr,
        "POST",
        "/api/reauth",
        &auth_hdrs,
        Some(&json!({ "token": ROOT_TOKEN, "totp_code": code_curr }).to_string()),
    )
    .await;
    assert_eq!(replay.status, 401, "{}", replay.body);

    // Recovery code works once for /api/reauth...
    let rec_reauth = send_http(
        admin_addr,
        "POST",
        "/api/reauth",
        &auth_hdrs,
        Some(&json!({ "token": ROOT_TOKEN, "recovery_code": recovery_codes[0] }).to_string()),
    )
    .await;
    assert_eq!(rec_reauth.status, 200, "{}", rec_reauth.body);
    // ...and second use of same recovery code is rejected!
    let rec_replay = send_http(
        admin_addr,
        "POST",
        "/api/reauth",
        &auth_hdrs,
        Some(&json!({ "token": ROOT_TOKEN, "recovery_code": recovery_codes[0] }).to_string()),
    )
    .await;
    assert_eq!(rec_replay.status, 401);

    let st1 = send_http(
        admin_addr,
        "GET",
        "/api/totp/status",
        &[("Cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(st1.json()["recovery_remaining"], 7);

    // Admin cannot DELETE their own TOTP (400).
    let self_del = send_http(
        admin_addr,
        "DELETE",
        "/api/totp/cli%3Aadmin",
        &auth_hdrs,
        None,
    )
    .await;
    assert_eq!(self_del.status, 400, "{}", self_del.body);

    // Create a second managed viewer token, enroll its TOTP, then have root admin reset it.
    let bearer_root = format!("Bearer {ROOT_TOKEN}");
    let mk_viewer = send_http(
        admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &bearer_root)],
        Some(
            &json!({ "name": "v1", "role": "admin", "admin_level": "viewer", "ttl_secs": 3600 })
                .to_string(),
        ),
    )
    .await;
    assert_eq!(mk_viewer.status, 201);
    let v_id = mk_viewer.json()["token"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let v_secret = mk_viewer.json()["secret"].as_str().unwrap().to_string();
    let v_bearer = format!("Bearer {v_secret}");

    let v_enroll = send_http(
        admin_addr,
        "POST",
        "/api/totp/enroll",
        &[("Authorization", &v_bearer)],
        Some("{}"),
    )
    .await;
    assert_eq!(v_enroll.status, 200);
    let v_totp_sec = base32_decode(v_enroll.json()["secret_b32"].as_str().unwrap()).unwrap();
    let v_code = totp_at_step(&v_totp_sec, now_unix() / 30);
    let v_confirm = send_http(
        admin_addr,
        "POST",
        "/api/totp/confirm",
        &[("Authorization", &v_bearer)],
        Some(&json!({ "code": v_code }).to_string()),
    )
    .await;
    assert_eq!(v_confirm.status, 200);

    // Root admin resets viewer's TOTP via DELETE /api/totp/:subject.
    let reset_resp = send_http(
        admin_addr,
        "DELETE",
        &format!("/api/totp/{v_id}"),
        &[("Authorization", &bearer_root)],
        None,
    )
    .await;
    assert_eq!(reset_resp.status, 200, "{}", reset_resp.body);
    let v_status = send_http(
        admin_addr,
        "GET",
        "/api/totp/status",
        &[("Authorization", &v_bearer)],
        None,
    )
    .await;
    assert_eq!(v_status.json()["enrolled"], false);

    // Disable root's own TOTP using recovery_codes[1].
    let disable = send_http(
        admin_addr,
        "POST",
        "/api/totp/disable",
        &auth_hdrs,
        Some(&json!({ "recovery_code": recovery_codes[1] }).to_string()),
    )
    .await;
    assert_eq!(disable.status, 200, "{}", disable.body);
    assert_eq!(disable.json()["enrolled"], false);

    // Verify per-IP rate limiting wraps TOTP failures on /api/reauth (>5 failures -> 429).
    let re_enroll = send_http(
        admin_addr,
        "POST",
        "/api/totp/enroll",
        &auth_hdrs,
        Some("{}"),
    )
    .await;
    assert_eq!(re_enroll.status, 200);
    let sec2 = base32_decode(re_enroll.json()["secret_b32"].as_str().unwrap()).unwrap();
    let c2 = totp_at_step(&sec2, now_unix() / 30);
    assert_eq!(
        send_http(
            admin_addr,
            "POST",
            "/api/totp/confirm",
            &auth_hdrs,
            Some(&json!({ "code": c2 }).to_string()),
        )
        .await
        .status,
        200
    );
    let mut saw_429 = false;
    for _ in 0..7 {
        let r = send_http(
            admin_addr,
            "POST",
            "/api/reauth",
            &auth_hdrs,
            Some(&json!({ "token": ROOT_TOKEN, "totp_code": "000000" }).to_string()),
        )
        .await;
        if r.status == 429 {
            saw_429 = true;
            break;
        }
        assert_eq!(r.status, 401);
    }
    assert!(saw_429, "expected 429 after >5 TOTP reauth failures");

    // Check audit records contain totp.enroll, totp.admin_reset, totp.disable.
    let audit = send_http(
        admin_addr,
        "GET",
        "/api/audit?limit=100",
        &[("Authorization", &bearer_root)],
        None,
    )
    .await;
    assert_eq!(audit.status, 200);
    for action in ["totp.enroll", "totp.admin_reset", "totp.disable"] {
        assert!(
            audit.body.contains(action),
            "missing audit action `{action}` in {}",
            audit.body
        );
    }

    srv_task.abort();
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
        guacd_addr: None,
        admin_token: Some(ROOT_TOKEN.to_string()),
        extra_hosts: Vec::new(),
        tls: None,
        insecure_non_loopback: false,
        step_up_window: None,
        agent_cfg: test_agent_cfg(),
        shell_recording: ShellRecording::Off,
        shell_record_input: false,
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
            "/api/overview",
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

    // Exempt GET /api/session still succeeds for `burst_bearer`.
    let sess = send_http(
        admin_addr,
        "GET",
        "/api/session",
        &[("Authorization", &burst_bearer)],
        None,
    )
    .await;
    assert_eq!(sess.status, 200);

    // Second independent token (`fin_bearer`) is NOT blocked!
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

#[tokio::test]
async fn totp_security_regressions_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let fleet_cfg = FleetServerConfig {
        token_store_path: Some(dir.path().join("tokens.json")),
        ..Default::default()
    };
    let state = Arc::new(FleetState::try_new(fleet_cfg, None).unwrap());
    let core = state.admin_core();

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let admin_cfg = AdminServerConfig {
        listen: admin_addr.to_string(),
        guacd_addr: None,
        admin_token: Some(ROOT_TOKEN.to_string()),
        extra_hosts: Vec::new(),
        tls: None,
        insecure_non_loopback: false,
        step_up_window: Some(Duration::from_millis(250)),
        agent_cfg: test_agent_cfg(),
        shell_recording: ShellRecording::Off,
        shell_record_input: false,
        rate_limit_rpm: None,
    };
    let agent = AdminAgent::new(core.clone(), admin_cfg.agent_cfg.clone());
    let srv_task = tokio::spawn(serve_admin_with_listener(
        admin_listener,
        admin_cfg,
        core.clone(),
        agent,
    ));

    let origin = format!("http://{admin_addr}");
    let bearer_root = format!("Bearer {ROOT_TOKEN}");

    // Open two concurrent cookie sessions (A and B) for cli:admin before TOTP enrollment.
    let login_a = send_http(
        admin_addr,
        "POST",
        "/api/login",
        &[("Origin", &origin)],
        Some(&json!({ "token": ROOT_TOKEN }).to_string()),
    )
    .await;
    assert_eq!(login_a.status, 200);
    let cookie_a = format!("mh_admin={}", extract_cookie(&login_a, "mh_admin").unwrap());
    let csrf_a = login_a.json()["csrf"].as_str().unwrap().to_string();
    let hdrs_a = [
        ("Cookie", cookie_a.as_str()),
        ("Origin", origin.as_str()),
        ("X-MH-CSRF", csrf_a.as_str()),
    ];

    let login_b = send_http(
        admin_addr,
        "POST",
        "/api/login",
        &[("Origin", &origin)],
        Some(&json!({ "token": ROOT_TOKEN }).to_string()),
    )
    .await;
    assert_eq!(login_b.status, 200);
    let cookie_b = format!("mh_admin={}", extract_cookie(&login_b, "mh_admin").unwrap());
    let csrf_b = login_b.json()["csrf"].as_str().unwrap().to_string();
    let hdrs_b = [
        ("Cookie", cookie_b.as_str()),
        ("Origin", origin.as_str()),
        ("X-MH-CSRF", csrf_b.as_str()),
    ];

    // Finding 4: Session B enables remember_session=true before TOTP is enrolled.
    let rem_b = send_http(
        admin_addr,
        "POST",
        "/api/reauth",
        &hdrs_b,
        Some(&json!({ "token": ROOT_TOKEN, "remember_session": true }).to_string()),
    )
    .await;
    assert_eq!(rem_b.status, 200, "{}", rem_b.body);
    assert_eq!(rem_b.json()["remember_session"], true);

    // Wait past the 250ms step-up window: Session B is still fresh via remember_session.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let sess_b_before = send_http(
        admin_addr,
        "GET",
        "/api/session",
        &[("Cookie", &cookie_b)],
        None,
    )
    .await;
    assert!(
        sess_b_before.json()["step_up_remaining_secs"]
            .as_u64()
            .unwrap()
            > 0
    );

    // Reauth Session A (still unenrolled) and enroll + confirm TOTP.
    let reauth_a = send_http(
        admin_addr,
        "POST",
        "/api/reauth",
        &hdrs_a,
        Some(&json!({ "token": ROOT_TOKEN }).to_string()),
    )
    .await;
    assert_eq!(reauth_a.status, 200, "{}", reauth_a.body);

    let enroll = send_http(admin_addr, "POST", "/api/totp/enroll", &hdrs_a, Some("{}")).await;
    assert_eq!(enroll.status, 200, "{}", enroll.body);
    let secret = base32_decode(enroll.json()["secret_b32"].as_str().unwrap()).unwrap();
    let confirm_code = totp_at_step(&secret, (now_unix() / 30) - 1);
    let confirm = send_http(
        admin_addr,
        "POST",
        "/api/totp/confirm",
        &hdrs_a,
        Some(&json!({ "code": confirm_code }).to_string()),
    )
    .await;
    assert_eq!(confirm.status, 200, "{}", confirm.body);

    // Concurrent Session B MUST immediately lose remember_step_up / step-up freshness.
    let sess_b_after = send_http(
        admin_addr,
        "GET",
        "/api/session",
        &[("Cookie", &cookie_b)],
        None,
    )
    .await;
    assert_eq!(sess_b_after.json()["step_up_remaining_secs"], 0);
    let tok_b = send_http(
        admin_addr,
        "POST",
        "/api/tokens",
        &hdrs_b,
        Some(&json!({ "name": "should-fail-b", "role": "ctl", "ttl_secs": 60 }).to_string()),
    )
    .await;
    assert_eq!(tok_b.status, 403, "{}", tok_b.body);
    assert_eq!(tok_b.json()["step_up_required"], true);

    // Finding 1: Fresh POST /api/login for TOTP-enrolled cli:admin does NOT get step-up freshness.
    let login_c = send_http(
        admin_addr,
        "POST",
        "/api/login",
        &[("Origin", &origin)],
        Some(&json!({ "token": ROOT_TOKEN }).to_string()),
    )
    .await;
    assert_eq!(login_c.status, 200, "{}", login_c.body);
    let cookie_c = format!("mh_admin={}", extract_cookie(&login_c, "mh_admin").unwrap());
    let csrf_c = login_c.json()["csrf"].as_str().unwrap().to_string();
    let hdrs_c = [
        ("Cookie", cookie_c.as_str()),
        ("Origin", origin.as_str()),
        ("X-MH-CSRF", csrf_c.as_str()),
    ];

    let sess_c = send_http(
        admin_addr,
        "GET",
        "/api/session",
        &[("Cookie", &cookie_c)],
        None,
    )
    .await;
    assert_eq!(sess_c.status, 200);
    assert_eq!(sess_c.json()["step_up_remaining_secs"], 0);

    // Immediately attempting a step-up-protected endpoint MUST return 403 step_up_required.
    let blocked_c = send_http(
        admin_addr,
        "POST",
        "/api/tokens",
        &hdrs_c,
        Some(&json!({ "name": "blocked-c", "role": "ctl", "ttl_secs": 60 }).to_string()),
    )
    .await;
    assert_eq!(blocked_c.status, 403, "{}", blocked_c.body);
    assert_eq!(blocked_c.json()["step_up_required"], true);

    // Completing /api/reauth with valid TOTP unlocks step-up on Session C.
    let valid_code = totp_at_step(&secret, now_unix() / 30);
    let reauth_c = send_http(
        admin_addr,
        "POST",
        "/api/reauth",
        &hdrs_c,
        Some(&json!({ "token": ROOT_TOKEN, "totp_code": valid_code }).to_string()),
    )
    .await;
    assert_eq!(reauth_c.status, 200, "{}", reauth_c.body);

    let created_c = send_http(
        admin_addr,
        "POST",
        "/api/tokens",
        &hdrs_c,
        Some(&json!({ "name": "ok-c", "role": "ctl", "ttl_secs": 60 }).to_string()),
    )
    .await;
    assert_eq!(created_c.status, 201, "{}", created_c.body);

    // Finding 3: Delegated group-scoped admin MUST be denied DELETE /api/totp/:subject.
    let mk_scoped_admin = send_http(
        admin_addr,
        "POST",
        "/api/tokens",
        &[("Authorization", &bearer_root)],
        Some(
            &json!({
                "name": "delegated-admin",
                "role": "admin",
                "admin_level": "admin",
                "ttl_secs": 3600
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(mk_scoped_admin.status, 201, "{}", mk_scoped_admin.body);
    let scoped_bearer = format!(
        "Bearer {}",
        mk_scoped_admin.json()["secret"].as_str().unwrap()
    );
    let grp = send_http(
        admin_addr,
        "POST",
        "/api/groups",
        &[("Authorization", &bearer_root)],
        Some(
            &json!({
                "subject": "token:delegated-admin",
                "role": "admin",
                "scope_tags": ["dept:finance"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(grp.status, 201, "{}", grp.body);

    let scoped_reset = send_http(
        admin_addr,
        "DELETE",
        "/api/totp/cli%3Aadmin",
        &[("Authorization", &scoped_bearer)],
        None,
    )
    .await;
    assert_eq!(scoped_reset.status, 403, "{}", scoped_reset.body);

    // Finding 2: 5 wrong TOTP attempts followed by valid POST /api/login MUST NOT clear TOTP rate limit.
    let cur_valid = totp_at_step(&secret, now_unix() / 30);
    let wrong_code = if cur_valid == "000000" {
        "111111"
    } else {
        "000000"
    };
    for i in 0..5 {
        let bad = send_http(
            admin_addr,
            "POST",
            "/api/reauth",
            &hdrs_c,
            Some(&json!({ "token": ROOT_TOKEN, "totp_code": wrong_code }).to_string()),
        )
        .await;
        assert_eq!(bad.status, 401, "attempt {i}: {}", bad.body);
    }

    // Valid POST /api/login succeeds (uses login rate_limits, not totp_rate_limits)...
    let login_d = send_http(
        admin_addr,
        "POST",
        "/api/login",
        &[("Origin", &origin)],
        Some(&json!({ "token": ROOT_TOKEN }).to_string()),
    )
    .await;
    assert_eq!(login_d.status, 200, "{}", login_d.body);

    // ...but the next TOTP attempt MUST still be rate limited with 429!
    let still_limited = send_http(
        admin_addr,
        "POST",
        "/api/reauth",
        &hdrs_c,
        Some(&json!({ "token": ROOT_TOKEN, "totp_code": wrong_code }).to_string()),
    )
    .await;
    assert_eq!(still_limited.status, 429, "{}", still_limited.body);

    // POST /api/totp/disable also uses the dedicated TOTP rate limiter -> 429.
    let disable_limited = send_http(
        admin_addr,
        "POST",
        "/api/totp/disable",
        &[("Authorization", &bearer_root)],
        Some(&json!({ "code": wrong_code }).to_string()),
    )
    .await;
    assert_eq!(disable_limited.status, 429, "{}", disable_limited.body);

    srv_task.abort();
}
