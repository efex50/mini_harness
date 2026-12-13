use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, broadcast};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::{Role as WsRole, WebSocketConfig};

use crate::admin::agent::{
    AdminAgent, AdminAgentConfig, AdminAgentEvent, AdminAgentStatus, ApproveOutcome,
};
use crate::admin::auth::{
    AdminAuth, AdminIdentity, AdminPrincipal, AuthFailure, AuthKind, LoginError, ReauthError,
    SESSION_COOKIE_NAME, extract_bearer_token, extract_session_cookie,
};
use crate::admin::bulk::{BulkExecBody, BulkExecManager, BulkStreamEvent};
use crate::admin::http::{
    HttpRequest, HttpResponse, ParseError, format_sse_event, format_sse_event_str,
    read_http_request, write_sse_headers,
};
use crate::admin::main_api;
use crate::admin::ratelimit::{COST_STANDARD, RateLimitDecision, TokenRateLimiter, request_cost};
use crate::admin::rbac::required_level;
use crate::admin::rdp::{RDP_PORT, run_rdp_session};
use crate::admin::recording::{
    RecordingStore, ShellRecording, default_recordings_dir_for, is_safe_recording_id,
};
use crate::admin::rmm_api;
use crate::admin::shell::{
    DEFAULT_SHELL_COLS, DEFAULT_SHELL_ROWS, MAX_WS_FRAME_BYTES, ShellTicketMode, ShellTicketStore,
    TicketGrant, TicketIssueError, clamp_shell_dim, clamp_shell_dim_u64, compute_websocket_accept,
    is_valid_shell_id, validate_ws_upgrade_headers,
};
use crate::admin::totp::TotpError;
use crate::admin::vnc::{
    TicketTarget, TunnelGrant, TunnelRecorder, TunnelTicketStore, relay_binary_ws,
};
use crate::admin::workers::{
    AdminWorkerHub, WorkerCancelBody, WorkerExecBody, WorkerPromptBody, WorkerStreamEvent,
    map_fleet_error,
};
use crate::config::BackendPreset;
use crate::fleet::AdminCore;
use crate::fleet::audit::{AuditActor, AuditOutcome, AuditQuery, truncate_detail};
use crate::fleet::events::FleetEvent;
use crate::fleet::proto::{
    ControlAction, ERR_DENIED, FileWriteParams, SESSION_HISTORY_MAX_BYTES, SESSIONS_LIST_MAX,
    is_desktop_port, random_hex_secure, validate_session_id, validate_worker_id,
};
use crate::fleet::registry::ConnEvent;
use crate::fleet::runbooks::{RunbookError, RunbookInput};
use crate::fleet::server::{ApprovalAuthority, CancelAuthority, ShellEvent, ShellHandle};
use crate::fleet::store_util::now_unix;
use crate::fleet::task_history::{TaskActor, TaskKind, TaskQuery, truncate_chars};
use crate::fleet::tokens::{ActivationTokenOpts, AdminLevel, CreateTokenOpts, Role, TokenScope};
use crate::fleet::tunnels::TunnelRequest;
use crate::profile::{ProfileDefaults, SecurityProfile};
use crate::provision::{InstallStyle, install_command};
use crate::server_settings::{SettingsError, SettingsPatch};
use crate::telegram::{TelegramRuntimePatch, WebhookIngestResult, disabled_status_view};
use crate::tls::TlsServerOptions;

mod audit;
#[cfg(test)]
mod audit_helper_tests;
mod handlers;

#[cfg(test)]
pub(super) fn test_app() -> Arc<AdminAppState> {
    audit_helper_tests::test_app()
}

#[cfg(test)]
pub(super) fn test_app_with_role_candidates_path(path: std::path::PathBuf) -> Arc<AdminAppState> {
    audit_helper_tests::test_app_with_role_candidates_path(path)
}

#[cfg(test)]
pub(super) fn test_req(method: &str, path: &str, body: Value) -> HttpRequest {
    audit_helper_tests::test_req(method, path, body)
}
mod helpers;
mod routes_access;
mod routes_admin;
mod routes_jobs;
mod routes_worker_ops;
mod routes_workers;
mod shell_ws;
mod sse;
#[cfg(test)]
mod tests;
mod tunnel_ws;

#[allow(unused_imports)]
use audit::*;
#[allow(unused_imports)]
use handlers::*;
#[allow(unused_imports)]
use helpers::*;
#[allow(unused_imports)]
use shell_ws::*;
pub(in crate::admin) use sse::authorize_sse;
#[allow(unused_imports)]
use sse::*;
#[allow(unused_imports)]
use tunnel_ws::*;

const ADMIN_HTML: &str = include_str!("../../../../web/dist/index.html");
pub(super) const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// How often an open SSE stream re-validates the credential behind it.
pub(super) const SSE_REVALIDATE_INTERVAL: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_HTTP_CONNS: usize = 256;
/// G12: separate (smaller) cap for connections that have not authenticated yet.
const MAX_PREAUTH_HTTP_CONNS: usize = 64;
const MAX_CONCURRENT_SHELL_WS: usize = 16;
const SHELL_REVALIDATE_INTERVAL: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_TUNNEL_WS: usize = 64;
/// Placeholder written instead of command/output text in Viewer-level responses (G9).
const REDACTED_MARKER: &str = "[redacted: viewer]";

#[derive(Debug, Clone)]
pub struct AdminServerConfig {
    pub listen: String,
    /// Local `guacd` for browser RDP (R3); `None` disables it.
    pub guacd_addr: Option<SocketAddr>,
    pub admin_token: Option<String>,
    pub extra_hosts: Vec<String>,
    pub tls: Option<TlsServerOptions>,
    pub insecure_non_loopback: bool,
    /// Step-up re-auth window override (`None` = the `step_up_ttl_secs` server setting).
    pub step_up_window: Option<Duration>,
    pub agent_cfg: AdminAgentConfig,
    pub shell_recording: ShellRecording,
    pub shell_record_input: bool,
    /// Per-token authenticated API rate limit in requests/min (`None` = default 120; `Some(0)` = disabled).
    pub rate_limit_rpm: Option<u32>,
}

#[derive(Deserialize)]
struct LoginBody {
    token: String,
}

#[derive(Deserialize)]
struct ReauthBody {
    #[serde(default)]
    token: String,
    #[serde(default)]
    totp_code: Option<String>,
    #[serde(default)]
    recovery_code: Option<String>,
    /// Keep step-up valid for the rest of this cookie session (not on the internet profile,
    /// and forced false when TOTP is enrolled).
    #[serde(default)]
    remember_session: bool,
}

#[derive(Deserialize)]
struct TotpConfirmBody {
    code: String,
}

#[derive(Default, Deserialize)]
struct TotpDisableBody {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    recovery_code: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenewTokenBody {
    #[serde(default)]
    ttl_secs: Option<u64>,
    /// Replace the secret (default); `false` only extends the expiry.
    #[serde(default)]
    rotate: Option<bool>,
}

const DEFAULT_RENEW_TTL_SECS: u64 = 86_400;

/// U10: ready-made `POST /api/tokens` bodies.
fn token_presets() -> Value {
    json!([
        {
            "id": "readonly-ctl",
            "label": "Read-only ctl (7 days)",
            "description": "List workers, read-only tools and file reads; no exec or writes.",
            "request": {
                "name": "readonly-ctl", "role": "ctl", "ttl_secs": 7 * 86_400,
                "scope": { "actions": ["list", "tool", "files"] },
            },
        },
        {
            "id": "full-ctl-24h",
            "label": "Full ctl (24 hours)",
            "description": "Unrestricted fleet controller that expires after a day.",
            "request": { "name": "full-ctl-24h", "role": "ctl", "ttl_secs": 86_400 },
        },
        {
            "id": "ci-exec-tag",
            "label": "CI exec on tag:ci (30 days)",
            "description": "List and exec only on workers tagged `ci`.",
            "request": {
                "name": "ci-exec-tag", "role": "ctl", "ttl_secs": 30 * 86_400,
                "scope": { "workers": ["tag:ci"], "actions": ["list", "exec"] },
            },
        },
    ])
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct CreateTokenBody {
    name: String,
    role: Role,
    #[serde(default)]
    ttl_secs: Option<u64>,
    #[serde(default)]
    scope: Option<TokenScope>,
    /// Required when `role` is `admin` (admin-panel token): `viewer`, `operator` or `admin`.
    #[serde(default)]
    admin_level: Option<AdminLevel>,
    #[serde(default)]
    max_uses: Option<u32>,
    #[serde(default)]
    debug_unlimited: bool,
    #[serde(default)]
    activation: bool,
    #[serde(default)]
    allowed_tags: Option<Vec<String>>,
    #[serde(default)]
    require_approval: Option<bool>,
}

#[derive(Default, Deserialize)]
struct EnrollBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    ttl_secs: Option<Option<u64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    max_uses: Option<Option<u32>>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    debug_unlimited: bool,
    #[serde(default)]
    require_approval: Option<bool>,
}

#[derive(Default, Deserialize)]
struct PairApproveBody {
    #[serde(default, alias = "code")]
    pair_code: Option<String>,
    #[serde(default)]
    fingerprint: Option<String>,
    #[serde(default)]
    approved_tags: Option<Vec<String>>,
}

#[derive(Default, Deserialize)]
struct ReactivateWorkerBody {
    #[serde(default)]
    ttl_secs: Option<u64>,
}

/// POST /api/files/copy body (F26).
#[derive(Debug, Deserialize)]
struct FileCopyBody {
    src_worker: String,
    src_path: String,
    dst_worker: String,
    dst_path: String,
    #[serde(default)]
    overwrite: bool,
    #[serde(default)]
    mkdir: bool,
}

#[derive(Deserialize)]
struct PromptBody {
    text: String,
    #[serde(default)]
    backend: Option<BackendPreset>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
}

#[derive(Deserialize)]
struct ApproveBody {
    req_id: String,
    allow: bool,
}

#[derive(Deserialize)]
struct ControlBody {
    action: ControlAction,
}

#[derive(Deserialize)]
struct KillProcessBody {
    kind: String,
    id: String,
}

#[derive(Default, Deserialize)]
struct RunRunbookBody {
    #[serde(default)]
    params: HashMap<String, String>,
    #[serde(default)]
    selector: Option<String>,
}

#[derive(Default, Deserialize)]
struct ShellTicketBody {
    #[serde(default)]
    cols: Option<u16>,
    #[serde(default)]
    rows: Option<u16>,
    #[serde(default)]
    record: Option<bool>,
    #[serde(default)]
    reattach: Option<String>,
    #[serde(default)]
    shadow: Option<String>,
}

#[derive(Deserialize)]
struct PatchWorkerBody {
    #[serde(default)]
    extra_tags: Option<Vec<String>>,
    #[serde(default)]
    removed_tags: Option<Vec<String>>,
    #[serde(default)]
    approved_tags: Option<Vec<String>>,
    #[serde(default)]
    notes: Option<String>,
}

#[derive(Default, Deserialize)]
struct PatchWorkerConfigBody {
    #[serde(default)]
    permission: Option<String>,
    #[serde(default)]
    allow_remote_shell: Option<bool>,
    #[serde(default)]
    allow_remote_upload: Option<bool>,
    #[serde(default)]
    allow_remote_control: Option<bool>,
    #[serde(default)]
    max_tasks: Option<usize>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

const MAX_TAGS: usize = 32;
const MAX_TAG_LEN: usize = 64;
const MAX_NOTES_LEN: usize = 2000;

fn validate_tag_list(label: &str, list: &[String]) -> Result<(), String> {
    if list.len() > MAX_TAGS {
        return Err(format!("{label}: at most {MAX_TAGS} tags"));
    }
    for tag in list {
        let t = tag.trim();
        if t.is_empty()
            || t.chars().count() > MAX_TAG_LEN
            || !t
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
        {
            return Err(format!(
                "{label}: invalid tag `{tag}` (1-{MAX_TAG_LEN} chars of [A-Za-z0-9._:-])"
            ));
        }
    }
    Ok(())
}

fn validate_patch_body(body: &PatchWorkerBody) -> Result<(), String> {
    for (label, list) in [
        ("extra_tags", &body.extra_tags),
        ("removed_tags", &body.removed_tags),
        ("approved_tags", &body.approved_tags),
    ] {
        let Some(list) = list else { continue };
        validate_tag_list(label, list)?;
    }
    if body
        .notes
        .as_deref()
        .is_some_and(|n| n.chars().count() > MAX_NOTES_LEN)
    {
        return Err(format!("notes: at most {MAX_NOTES_LEN} characters"));
    }
    Ok(())
}

pub(super) struct AdminAppState {
    pub(super) core: AdminCore,
    agent: Arc<AdminAgent>,
    workers: Arc<AdminWorkerHub>,
    pub(super) bulk: Arc<BulkExecManager>,
    pub(super) auth: AdminAuth,
    pub(super) rate_limiter: TokenRateLimiter,
    shell_tickets: ShellTicketStore,
    shell_limit: Arc<Semaphore>,
    tunnel_tickets: TunnelTicketStore,
    tunnel_limit: Arc<Semaphore>,
    guacd_addr: Option<SocketAddr>,
    recordings: Arc<RecordingStore>,
    pub(super) tls_enabled: bool,
    scheme: &'static str,
    pub(super) fleet_addr: String,
    pub(super) fleet_tls: bool,
    /// Optional explicit `role_candidates.json` path (injected by tests; `None` uses server path resolution).
    pub(super) role_candidates_path: Option<std::path::PathBuf>,
}

impl AdminAppState {
    fn shell_recording(&self) -> ShellRecording {
        self.core.fleet.settings.get().shell_recording
    }
}

/// `0` disables step-up.
fn step_up_window_from_secs(secs: u64) -> Option<Duration> {
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// Binds to `cfg.listen` and serves the admin HTTP/HTTPS + SSE server.
///
/// Refuses binding to a non-loopback address without TLS unless `cfg.insecure_non_loopback` is true.
pub async fn run_admin_server(cfg: AdminServerConfig, core: AdminCore) -> anyhow::Result<()> {
    if let Ok(addr) = cfg.listen.parse::<SocketAddr>() {
        ensure_safe_bind_addr(addr, cfg.tls.is_some(), cfg.insecure_non_loopback)?;
    } else if !is_loopback_host_str(&cfg.listen) && cfg.tls.is_none() && !cfg.insecure_non_loopback
    {
        bail!(
            "refusing to bind admin server to non-loopback `{}` without TLS (pass --tls-cert/--tls-key or --admin-insecure)",
            cfg.listen
        );
    }

    let listener = TcpListener::bind(&cfg.listen)
        .await
        .with_context(|| format!("failed to bind admin server on `{}`", cfg.listen))?;
    let bound_addr = listener.local_addr()?;
    ensure_safe_bind_addr(bound_addr, cfg.tls.is_some(), cfg.insecure_non_loopback)?;

    let agent = AdminAgent::new(core.clone(), cfg.agent_cfg.clone());
    serve_admin_with_listener(listener, cfg, core, agent).await
}

/// Serves the admin HTTP/HTTPS + SSE API on a pre-bound `TcpListener`.
pub async fn serve_admin_with_listener(
    listener: TcpListener,
    cfg: AdminServerConfig,
    core: AdminCore,
    agent: Arc<AdminAgent>,
) -> anyhow::Result<()> {
    let bound_addr = listener.local_addr()?;
    ensure_safe_bind_addr(bound_addr, cfg.tls.is_some(), cfg.insecure_non_loopback)?;

    let acceptor: Option<Arc<TlsAcceptor>> = if let Some(ref tls_opts) = cfg.tls {
        Some(Arc::new(crate::tls::build_tls_acceptor(tls_opts)?))
    } else {
        None
    };

    let (auth, generated_token) = AdminAuth::new(
        bound_addr,
        &cfg.listen,
        cfg.admin_token.as_deref(),
        &cfg.extra_hosts,
    )?;
    core.fleet
        .settings
        .seed(|s| s.shell_recording = cfg.shell_recording);
    let settings = core.fleet.settings.get();
    let profile = ProfileDefaults::of(settings.profile);
    let auth = auth
        .with_tokens(Arc::clone(&core.tokens))
        .with_totp(Arc::clone(&core.fleet.rmm.totp))
        .with_rate_limit(profile.auth_max_failures, profile.auth_window)
        .with_remember_allowed(settings.profile != Some(SecurityProfile::Internet));
    auth.set_step_up_window(
        cfg.step_up_window
            .or_else(|| step_up_window_from_secs(settings.step_up_ttl_secs)),
    );

    let tls_enabled = acceptor.is_some();
    let scheme = if tls_enabled { "https" } else { "http" };
    eprintln!(
        "mini_harness admin UI listening on {scheme}://{bound_addr} (tls={})",
        if tls_enabled { "on" } else { "off" }
    );
    if let Some(ref tok) = generated_token {
        eprintln!("mini_harness admin token (generated once): {tok}");
    }

    if core.fleet.main_hub().is_none() {
        let root = crate::fleet::store_util::sibling(
            core.fleet.cfg.token_store_path.as_deref(),
            "main_agent",
        );
        let options = crate::main_agent::MainAgentOptions {
            root,
            ..Default::default()
        };
        let hub =
            crate::main_agent::MainAgentHub::new(core.clone(), cfg.agent_cfg.clone(), options)?;
        core.fleet.set_main_hub(hub);
    }
    let workers = AdminWorkerHub::new(core.clone());
    let bulk = BulkExecManager::new(core.clone());
    let fleet_addr = cfg.agent_cfg.fleet_addr.clone();
    let fleet_tls = cfg
        .agent_cfg
        .fleet_tls
        .as_ref()
        .is_some_and(|t| t.is_enabled());
    let recordings_dir = core
        .fleet
        .cfg
        .token_store_path
        .as_deref()
        .map(default_recordings_dir_for);
    let recordings = RecordingStore::open(recordings_dir, cfg.shell_record_input);
    if let Some(hub) = core.telegram_hub() {
        hub.attach_web_agent(Arc::clone(&agent));
        if let Some(main) = core.fleet.main_hub() {
            hub.attach_main_agent(main);
        }
    }
    let rate_limiter = TokenRateLimiter::from_rpm(cfg.rate_limit_rpm);
    let app = Arc::new(AdminAppState {
        core,
        agent,
        workers,
        bulk,
        auth,
        rate_limiter,
        shell_tickets: ShellTicketStore::new(),
        shell_limit: Arc::new(Semaphore::new(MAX_CONCURRENT_SHELL_WS)),
        tunnel_tickets: TunnelTicketStore::new(),
        tunnel_limit: Arc::new(Semaphore::new(MAX_CONCURRENT_TUNNEL_WS)),
        guacd_addr: cfg.guacd_addr,
        recordings,
        tls_enabled,
        scheme,
        fleet_addr,
        fleet_tls,
        role_candidates_path: None,
    });
    let conn_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_HTTP_CONNS));
    // G12: the *pre-authentication* window (TLS handshake + request read) is bound by its
    // own smaller limit, so unauthenticated connections cannot starve the full pool that
    // authenticated admin work (and SSE streams) needs.
    let preauth_limit = Arc::new(Semaphore::new(MAX_PREAUTH_HTTP_CONNS));

    loop {
        let (stream, peer) = listener.accept().await?;
        let Ok(preauth) = preauth_limit.clone().try_acquire_owned() else {
            drop(stream);
            eprintln!("admin: too many unauthenticated connections from {peer}");
            continue;
        };
        let app_clone = Arc::clone(&app);
        let acceptor_clone = acceptor.clone();
        let conn_limit_clone = Arc::clone(&conn_limit);

        tokio::spawn(async move {
            let _preauth = preauth;
            // Behind a trusted proxy `peer` becomes the real client address.
            let (peer, transport) = match crate::tls::accept_client(
                stream,
                peer,
                &app_clone.core.fleet.cfg.proxy_protocol,
                acceptor_clone.as_deref(),
            )
            .await
            {
                Ok(t) => t,
                Err(err) => {
                    eprintln!("admin client {peer} accept failed: {err:#}");
                    return;
                }
            };

            let (reader_half, mut writer_half) = tokio::io::split(transport);
            let mut reader = BufReader::new(reader_half);

            let req = match read_http_request(&mut reader).await {
                Ok(r) => r,
                Err(ParseError::Eof | ParseError::Timeout) => return,
                Err(ParseError::Io(_)) => return,
                Err(ParseError::Http { status, message }) => {
                    let _ = HttpResponse::error_json(status, message)
                        .write_to(&mut writer_half)
                        .await;
                    return;
                }
            };

            if !app_clone.auth.check_host(req.header("host")) {
                let _ = HttpResponse::error_json(403, "invalid Host header")
                    .write_to(&mut writer_half)
                    .await;
                return;
            }

            // Request parsed: upgrade from the pre-auth slot to a full connection slot.
            let Ok(permit) = conn_limit_clone.clone().try_acquire_owned() else {
                let _ = HttpResponse::error_json(503, "server busy")
                    .write_to(&mut writer_half)
                    .await;
                return;
            };
            drop(_preauth);
            let _permit = permit;

            if req.method == "GET" && req.path == "/api/events" {
                handle_fleet_sse(&app_clone, &req, peer, &mut writer_half).await;
                return;
            }
            if req.method == "GET" && req.path == "/api/agent/stream" {
                handle_agent_sse(&app_clone, &req, peer, &mut writer_half).await;
                return;
            }
            if req.method == "GET" && req.path == "/api/main/stream" {
                main_api::handle_main_sse(&app_clone, &req, peer, &mut writer_half).await;
                return;
            }
            if req.method == "GET"
                && let Some(worker_id) = strip_segment(&req.path, "/api/workers/", "/stream")
            {
                handle_worker_sse(&app_clone, &req, peer, worker_id, &mut writer_half).await;
                return;
            }
            if req.method == "GET"
                && let Some(bulk_id) = strip_segment(&req.path, "/api/exec/", "/stream")
            {
                handle_bulk_sse(&app_clone, &req, peer, bulk_id, &mut writer_half).await;
                return;
            }
            if req.method == "GET"
                && let Some(worker_id) = strip_segment(&req.path, "/api/workers/", "/shell")
            {
                handle_worker_shell(&app_clone, &req, peer, worker_id, reader, writer_half).await;
                return;
            }

            if req.method == "GET" && matches!(req.path.as_str(), "/ws/tunnel" | "/ws/rdp") {
                handle_tunnel_ws(&app_clone, &req, peer, reader, writer_half).await;
                return;
            }

            let resp = dispatch_request(&app_clone, &req, peer).await;
            let _ = resp.write_to(&mut writer_half).await;
        });
    }
}

/// Token usage, prompt-cache hit rate and warm-pool occupancy of this server process (C1).
fn stats_document() -> Value {
    let mut doc = harness_agent::usage::tracker().to_json();
    doc["pool"] = harness_agent::tools::subagent_pool::occupancy_json();
    doc
}

async fn dispatch_request(
    app: &Arc<AdminAppState>,
    req: &HttpRequest,
    peer: SocketAddr,
) -> HttpResponse {
    let method = req.method.as_str();
    let path = req.path.as_str();

    // Public endpoints.
    if method == "GET" && path == "/" {
        let host = req.header("host").unwrap_or("").trim();
        return serve_admin_html(host);
    }
    if method == "GET" && path == "/api/session" {
        let (principal, csrf) = app.auth.session_status(req, peer);
        let step_up_remaining_secs = if principal.is_some() {
            app.auth
                .authenticate_request(req, app.scheme, peer)
                .map(|ident| app.auth.step_up_remaining(&ident))
                .unwrap_or(0)
        } else {
            0
        };
        let totp_enrolled = principal
            .as_ref()
            .is_some_and(|p| app.auth.totp().is_enrolled(&p.token_id));
        let is_sso = app.auth.session_is_sso(req);
        return HttpResponse::json(
            200,
            &json!({
                "authenticated": principal.is_some(),
                "step_up_remaining_secs": step_up_remaining_secs,
                "csrf": csrf,
                "level": principal.as_ref().map(|p| p.level),
                "token_name": principal.as_ref().map(|p| p.token_name.clone()),
                "shell_recording": app.shell_recording().as_str(),
                "sso_enabled": rmm_api::has_sso(app),
                "totp_enrolled": totp_enrolled,
                "is_sso": is_sso,
            }),
        );
    }
    if method == "GET" && path == "/auth/oidc/login" {
        return rmm_api::oidc_login(app).await;
    }
    if method == "GET" && path == "/auth/oidc/callback" {
        return rmm_api::oidc_callback(app, req, peer).await;
    }
    if method == "POST" && path == "/api/login" {
        return handle_login(app, req, peer);
    }
    if method == "POST"
        && let Some(path_id) = path
            .strip_prefix("/telegram/webhook/")
            .filter(|id| !id.is_empty() && !id.contains('/'))
    {
        return handle_telegram_webhook(app, req, path_id, peer);
    }

    // All remaining endpoints require authentication.
    let identity = match app.auth.authenticate_request(req, app.scheme, peer) {
        Ok(identity) => identity,
        Err(AuthFailure::Unauthorized(msg)) => return HttpResponse::error_json(401, msg),
        Err(AuthFailure::Forbidden(msg)) => return HttpResponse::error_json(403, msg),
        Err(AuthFailure::RateLimited) => {
            return HttpResponse::error_json(429, "too many attempts");
        }
    };

    let actor = admin_actor(&identity, peer);

    // Per-token authenticated rate limiting (called strictly AFTER authentication succeeds).
    let rl_cost = request_cost(method, path);
    let rate_remaining = if rl_cost > 0 && app.rate_limiter.is_enabled() {
        match app
            .rate_limiter
            .check(&identity.principal.token_id, rl_cost)
        {
            RateLimitDecision::Allowed { remaining } => Some(remaining),
            RateLimitDecision::Limited { retry_after_secs } => {
                app.core.audit.denied_coalesced(
                    "admin.rate_limited",
                    actor,
                    peer.ip(),
                    json!({
                        "method": method,
                        "path": path,
                        "cost": rl_cost,
                        "retry_after": retry_after_secs,
                    }),
                    "rate limit exceeded".to_string(),
                );
                return HttpResponse::json(
                    429,
                    &json!({
                        "error": "rate limit exceeded",
                        "retry_after": retry_after_secs,
                    }),
                )
                .header("Retry-After", retry_after_secs.to_string())
                .header("X-RateLimit-Remaining", "0");
            }
        }
    } else {
        None
    };
    let with_rl = |resp: HttpResponse| match rate_remaining {
        Some(rem) => resp.header("X-RateLimit-Remaining", rem.to_string()),
        None => resp,
    };

    // Central RBAC check: one table, enforced before any handler runs.
    let needed = required_level(method, path);
    if identity.principal.level < needed {
        let resp = HttpResponse::error_json(403, &format!("insufficient role: requires {needed}"));
        if method != "GET" {
            audit_admin_request(app, req, actor, &resp);
        } else {
            let (action, target) = admin_audit_action(method, path);
            app.core.audit.denied(
                &action,
                actor,
                target,
                json!({ "required": needed.as_str(), "status": 403 }),
                format!("insufficient role: requires {needed}"),
            );
        }
        return with_rl(resp);
    }

    // R10: group-bound principals only reach workers in their scope. Session routes skip it.
    let identity = match rmm_api::scope_gate(app, req, identity) {
        Ok(identity) => identity,
        Err(resp) => {
            audit_admin_request(app, req, actor, &resp);
            return with_rl(resp);
        }
    };

    if method == "GET" && path == "/api/audit" {
        return with_rl(handle_audit_query(app, req, &identity));
    }

    if method == "POST" && path == "/api/reauth" {
        let resp = handle_reauth(app, req, &identity, peer);
        audit_admin_request(app, req, actor, &resp);
        return with_rl(resp);
    }

    // Step-up (F5): sensitive actions need a re-authentication within the last 5 minutes.
    if let Some(reason) = step_up_reason(app, req)
        && !app.auth.is_step_up_fresh(&identity)
    {
        let resp = HttpResponse::json(
            403,
            &json!({
                "error": format!("step-up re-authentication required ({reason})"),
                "step_up_required": true,
            }),
        );
        audit_admin_request(app, req, actor, &resp);
        return with_rl(resp);
    }

    let resp = dispatch_authenticated(app, req, peer, &identity, &actor).await;
    if method != "GET" {
        audit_admin_request(app, req, actor, &resp);
    }
    with_rl(resp)
}

async fn dispatch_authenticated(
    app: &Arc<AdminAppState>,
    req: &HttpRequest,
    peer: SocketAddr,
    identity: &AdminIdentity,
    actor: &AuditActor,
) -> HttpResponse {
    let auth_kind = &identity.kind;
    let method = req.method.as_str();
    let path = req.path.as_str();

    if method == "POST" && path == "/api/logout" {
        if let AuthKind::Cookie { sid, .. } = auth_kind {
            app.auth.logout(sid);
        } else if let Some(sid) = extract_session_cookie(req) {
            app.auth.logout(sid);
        }
        return HttpResponse::json(200, &json!({ "ok": true }))
            .header("Set-Cookie", build_clear_cookie(app.tls_enabled));
    }

    if let Some(resp) = rmm_api::dispatch(app, req, identity, actor).await {
        return resp;
    }
    if let Some(resp) = main_api::dispatch(app, req, identity, actor).await {
        return resp;
    }

    if let Some(resp) = routes_access::dispatch(app, req, peer, identity, actor).await {
        return resp;
    }
    if let Some(resp) = routes_workers::dispatch(app, req, peer, identity, actor).await {
        return resp;
    }
    if let Some(resp) = routes_worker_ops::dispatch(app, req, peer, identity, actor).await {
        return resp;
    }
    if let Some(resp) = routes_jobs::dispatch(app, req, peer, identity, actor).await {
        return resp;
    }
    if let Some(resp) = routes_admin::dispatch(app, req, peer, identity, actor).await {
        return resp;
    }

    HttpResponse::error_json(404, "not found")
}

pub(super) fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    for pair in query.unwrap_or("").split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(percent_decode(v));
        }
    }
    None
}

pub(super) fn build_session_cookie(sid: &str, tls_enabled: bool) -> String {
    if tls_enabled {
        format!("{SESSION_COOKIE_NAME}={sid}; HttpOnly; SameSite=Strict; Path=/; Secure")
    } else {
        format!("{SESSION_COOKIE_NAME}={sid}; HttpOnly; SameSite=Strict; Path=/")
    }
}
