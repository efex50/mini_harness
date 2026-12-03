use std::collections::HashMap;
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
use crate::fleet::proto::{
    ControlAction, ERR_DENIED, FileWriteParams, SESSION_HISTORY_MAX_BYTES, SESSIONS_LIST_MAX,
    is_desktop_port, random_hex_secure, validate_session_id, validate_worker_id,
};
use crate::fleet::registry::ConnEvent;
use crate::fleet::runbooks::{RunbookError, RunbookInput};
use crate::fleet::server::{ApprovalAuthority, CancelAuthority, ShellEvent, ShellHandle};
use crate::fleet::task_history::{TaskActor, TaskKind, TaskQuery, truncate_chars};
use crate::fleet::tokens::{ActivationTokenOpts, AdminLevel, CreateTokenOpts, Role, TokenScope};
use crate::fleet::tunnels::TunnelRequest;
use crate::profile::{ProfileDefaults, SecurityProfile};
use crate::server_settings::{SettingsError, SettingsPatch};
use crate::tls::TlsServerOptions;

const ADMIN_HTML: &str = include_str!("../../../../web/dist/index.html");
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// How often an open SSE stream re-validates the credential behind it.
const SSE_REVALIDATE_INTERVAL: Duration = Duration::from_secs(5);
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
}

#[derive(Deserialize)]
struct LoginBody {
    token: String,
}

#[derive(Deserialize)]
struct ReauthBody {
    token: String,
    /// Keep step-up valid for the rest of this cookie session (not on the internet profile).
    #[serde(default)]
    remember_session: bool,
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
    shell_tickets: ShellTicketStore,
    shell_limit: Arc<Semaphore>,
    tunnel_tickets: TunnelTicketStore,
    tunnel_limit: Arc<Semaphore>,
    guacd_addr: Option<SocketAddr>,
    recordings: Arc<RecordingStore>,
    pub(super) tls_enabled: bool,
    scheme: &'static str,
    fleet_addr: String,
    fleet_tls: bool,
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
    let app = Arc::new(AdminAppState {
        core,
        agent,
        workers,
        bulk,
        auth,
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
        return resp;
    }

    // R10: group-bound principals only reach workers in their scope. Session routes skip it.
    let identity = match rmm_api::scope_gate(app, req, identity) {
        Ok(identity) => identity,
        Err(resp) => {
            audit_admin_request(app, req, actor, &resp);
            return resp;
        }
    };

    if method == "GET" && path == "/api/audit" {
        return handle_audit_query(app, req, &identity);
    }

    if method == "POST" && path == "/api/reauth" {
        let resp = handle_reauth(app, req, &identity, peer);
        audit_admin_request(app, req, actor, &resp);
        return resp;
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
        return resp;
    }

    let resp = dispatch_authenticated(app, req, peer, &identity, &actor).await;
    if method != "GET" {
        audit_admin_request(app, req, actor, &resp);
    }
    resp
}

/// `PATCH /api/settings`: changes that lower security need a fresh step-up and are audited
/// separately.
fn handle_settings_patch(
    app: &AdminAppState,
    req: &HttpRequest,
    identity: &AdminIdentity,
    actor: &AuditActor,
) -> HttpResponse {
    let patch: SettingsPatch = match serde_json::from_slice(&req.body) {
        Ok(p) => p,
        Err(err) => return HttpResponse::error_json(400, &format!("invalid settings: {err}")),
    };
    let settings = &app.core.fleet.settings;
    match settings.apply(patch, app.auth.is_step_up_fresh(identity)) {
        Ok(outcome) => {
            if outcome.step_up_ttl_changed {
                app.auth
                    .set_step_up_window(step_up_window_from_secs(settings.get().step_up_ttl_secs));
            }
            app.core.enforce_audit_retention();
            let mut body = settings.view();
            if !outcome.lowered.is_empty() {
                app.core.audit.ok(
                    "settings.security_lowered",
                    actor.clone(),
                    None,
                    json!({ "fields": outcome.lowered }),
                );
            }
            body["lowered"] = json!(outcome.lowered);
            HttpResponse::json(200, &body)
        }
        Err(SettingsError::StepUpRequired(fields)) => HttpResponse::json(
            403,
            &json!({
                "error": format!(
                    "step-up re-authentication required (lowers security: {})",
                    fields.join(", ")
                ),
                "step_up_required": true,
            }),
        ),
        Err(SettingsError::Invalid(msg)) => HttpResponse::error_json(400, &msg),
        Err(SettingsError::Persist(msg)) => HttpResponse::error_json(500, &msg),
    }
}

/// `POST /api/tokens/:id/renew {ttl_secs?, rotate?}`.
fn handle_token_renew(app: &AdminAppState, req: &HttpRequest, id: &str) -> HttpResponse {
    let body: RenewTokenBody = if req.body.iter().all(u8::is_ascii_whitespace) {
        RenewTokenBody::default()
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(b) => b,
            Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
        }
    };
    let default_ttl = app.core.fleet.settings.get().default_token_ttl_secs;
    let ttl = body.ttl_secs.unwrap_or(if default_ttl > 0 {
        default_ttl
    } else {
        DEFAULT_RENEW_TTL_SECS
    });
    match app.core.renew_token(id, ttl, body.rotate.unwrap_or(true)) {
        Ok((view, secret, kicked)) => HttpResponse::json(
            200,
            &json!({ "token": view, "secret": secret, "kicked": kicked }),
        ),
        Err(err) => map_token_err(&err),
    }
}

/// GET /api/workers/install-command: mints short-lived activation tokens and returns
/// copy-paste `worker install` commands for the restricted (worker-lite) and full profiles.
fn handle_install_command(
    app: &AdminAppState,
    req: &HttpRequest,
    actor: &AuditActor,
) -> HttpResponse {
    use crate::fleet::tokens::{ActivationTokenOpts, Role};

    let requested = query_param(req.query.as_deref(), "profile");
    let profiles: Vec<(&str, bool)> = match requested.as_deref() {
        None => vec![("restricted", false), ("full", true)],
        Some("restricted") => vec![("restricted", false)],
        Some("full") => vec![("full", true)],
        Some(other) => {
            return HttpResponse::error_json(
                400,
                &format!("invalid profile {other} (use restricted or full)"),
            );
        }
    };

    let mut out = serde_json::Map::new();
    for (profile, full) in profiles {
        let token_name = format!("install-{profile}");
        let created = match app.core.create_activation_token(
            &token_name,
            ActivationTokenOpts {
                ttl_secs: Some(900),
                max_uses: Some(1),
                debug_unlimited: false,
                allowed_tags: Vec::new(),
                reactivate_worker_id: None,
                require_approval: None,
                enroll_compat: false,
            },
        ) {
            Ok(created) => created,
            Err(err) => {
                return HttpResponse::error_json(400, &format!("failed to mint token: {err:#}"));
            }
        };
        let mut command = format!(
            "sudo mini_harness worker install --server {} --activation-token {}",
            app.fleet_addr, created.secret
        );
        if full {
            command.push_str(" --full");
        }
        if app.fleet_tls {
            command.push_str(" --tls");
        }
        app.core.audit.ok(
            "worker.install_command",
            actor.clone(),
            None,
            json!({
                "profile": profile,
                "token_id": created.view.id,
                "server": app.fleet_addr,
            }),
        );
        out.insert(
            profile.to_string(),
            json!({
                "profile": profile,
                "command": command,
                "token": created.view,
                "token_role": Role::Worker,
                "expires_at": created.view.expires_at,
            }),
        );
    }
    HttpResponse::json(
        200,
        &json!({
            "server": app.fleet_addr,
            "tls": app.fleet_tls,
            "profiles": Value::Object(out),
        }),
    )
}

/// `POST /api/reauth {token}`: refreshes the cookie session's step-up window.
fn handle_reauth(
    app: &AdminAppState,
    req: &HttpRequest,
    identity: &AdminIdentity,
    peer: SocketAddr,
) -> HttpResponse {
    let Ok(body) = serde_json::from_slice::<ReauthBody>(&req.body) else {
        return HttpResponse::error_json(400, "invalid JSON body");
    };
    match app.auth.reauthenticate(identity, peer, body.token.trim()) {
        Ok(()) => {
            let remembered = body.remember_session && app.auth.remember_step_up(identity);
            HttpResponse::json(
                200,
                &json!({
                    "ok": true,
                    "remember_session": remembered,
                    "step_up_remaining_secs": app.auth.step_up_remaining(identity),
                }),
            )
        }
        Err(ReauthError::InvalidToken) => HttpResponse::error_json(401, "invalid token"),
        Err(ReauthError::RateLimited) => HttpResponse::error_json(429, "too many attempts"),
        Err(ReauthError::NotASession) => HttpResponse::error_json(
            400,
            "step-up applies to browser sessions only (bearer requests are always fresh)",
        ),
        Err(ReauthError::SessionGone) => HttpResponse::error_json(401, "session expired"),
    }
}

/// Why `req` needs a fresh step-up re-authentication, or `None` if it does not.
///
/// Sensitive: token creation, worker enrollment, worker shutdown/restart, remote shell
/// tickets, and any exec / prompt / bulk exec / runbook run / re-run that reaches a worker
/// started with `--allow-outside-workspace`. Unknown targets are not treated as sensitive here
/// (the handler rejects them anyway).
fn step_up_reason(app: &AdminAppState, req: &HttpRequest) -> Option<&'static str> {
    let segs: Vec<&str> = req
        .path
        .trim_start_matches("/api/")
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
    let fleet = &app.core.fleet;
    let worker_outside = |id: &str| {
        fleet
            .worker(id)
            .is_some_and(|w| w.info.allow_outside_workspace)
    };
    let selector_outside = |raw: &str| {
        crate::fleet::proto::Selector::parse(raw).is_ok_and(|sel| {
            fleet
                .matching_workers(&sel)
                .iter()
                .any(|w| w.info.allow_outside_workspace)
        })
    };

    // G7: the admin agent is the strongest step-up surface — a prompt can reach any
    // worker (including `fleet exec` to outside-workspace workers) and an approval can
    // unlock a prompt; both always require a fresh re-authentication.
    if req.method == "POST" {
        if matches!(segs.as_slice(), ["agent", "prompt"]) {
            return Some("agent prompt");
        }
        if matches!(segs.as_slice(), ["agent", "approve"]) {
            return Some("agent approval");
        }
    }

    // G7: reading worker-side data on workers that allow access outside their workspace
    // (file listings/downloads and agent session history) requires a fresh re-auth too.
    if req.method == "GET" {
        match segs.as_slice() {
            ["workers", id, "files"] | ["workers", id, "files", "download"] => {
                return worker_outside(id).then_some("worker allows access outside its workspace");
            }
            ["workers", id, "sessions", _sid] => {
                return worker_outside(id).then_some("worker allows access outside its workspace");
            }
            _ => {}
        }
    }

    if req.method == "DELETE" {
        return match segs.as_slice() {
            ["tunnels", _] => Some("close tunnel"),
            ["groups", _] => Some("group binding change"),
            ["webhooks", _] => Some("webhook change"),
            _ => None,
        };
    }

    if req.method == "PATCH" {
        return matches!(segs.as_slice(), ["workers", _, "config"])
            .then_some("worker configuration");
    }

    if req.method != "POST" {
        return None;
    }
    match segs.as_slice() {
        ["groups"] => Some("group binding change"),
        ["webhooks"] => Some("webhook change"),
        ["jobs"] => Some("scheduled job create"),
        ["device-owners"] => Some("device owner change"),
        ["files", "copy"] => Some("worker-to-worker file copy"),
        ["tunnels"] | ["tunnels", "vnc" | "rdp"] => Some("network tunnel"),
        ["workers", _, "leases"] => Some("task lease grant"),
        ["tokens"] => Some("token create"),
        ["tokens", _, "renew"] => Some("token renew"),
        ["enroll"] => Some("worker enrollment"),
        ["workers", _, "revoke" | "reactivate"] => Some("worker identity revoke/reactivate"),
        ["workers", _, "shell", "ticket"] => Some("remote shell"),
        ["workers", _, "files", "upload"] => Some("file upload"),
        ["workers", _, "control"] => matches!(
            body.get("action").and_then(Value::as_str),
            Some("shutdown" | "restart")
        )
        .then_some("worker shutdown/restart"),
        ["workers", id, "exec" | "prompt"] | ["workers", id, "sessions", _, "resume"] => {
            worker_outside(id).then_some("worker allows access outside its workspace")
        }
        ["workers", _, "sessions", _, "terminate"] => Some("terminate agent session"),
        ["exec"] => body
            .get("selector")
            .and_then(Value::as_str)
            .is_some_and(selector_outside)
            .then_some("target worker allows access outside its workspace"),
        ["runbooks", id, "run"] => {
            let rb = app.core.runbooks.get(id)?;
            let sel = body
                .get("selector")
                .and_then(Value::as_str)
                .unwrap_or(&rb.selector);
            (selector_outside(sel) || selector_outside(&rb.selector))
                .then_some("target worker allows access outside its workspace")
        }
        ["tasks", id, "rerun"] => {
            let rec = app.core.history.get(id)?;
            (rec.workers.iter().any(|w| worker_outside(w)) || selector_outside(&rec.selector))
                .then_some("target worker allows access outside its workspace")
        }
        ["approvals", id] => {
            let allow = body.get("allow").and_then(Value::as_bool).unwrap_or(false);
            if !allow {
                return None;
            }
            fleet
                .approval_worker(id)
                .is_some_and(|w| worker_outside(&w))
                .then_some("worker allows access outside its workspace")
        }
        _ => None,
    }
}

/// Audit actor for an authenticated admin request: channel, token id/name and admin level.
fn admin_actor(identity: &AdminIdentity, peer: SocketAddr) -> AuditActor {
    let role = match identity.kind {
        AuthKind::Bearer => "admin_bearer",
        AuthKind::Cookie { .. } => "admin_web",
    };
    principal_actor(role, &identity.principal, peer)
}

fn principal_actor(role: &str, principal: &AdminPrincipal, peer: SocketAddr) -> AuditActor {
    AuditActor::new(role)
        .token(principal.token_id.clone(), principal.token_name.clone())
        .admin_level(principal.level.as_str())
        .peer(peer)
}

/// Maps an admin HTTP request to a dotted audit action name.
fn admin_audit_action(method: &str, path: &str) -> (String, Option<String>) {
    let segs: Vec<&str> = path
        .trim_start_matches("/api/")
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    match segs.as_slice() {
        ["tunnels"] if method == "POST" => ("tunnel.request".to_string(), None),
        ["tunnels", kind @ ("vnc" | "rdp")] if method == "POST" => {
            (format!("tunnel.{kind}.ticket"), None)
        }
        ["tunnels", id] if method == "DELETE" => {
            ("tunnel.kill".to_string(), Some((*id).to_string()))
        }
        ["tokens"] if method == "POST" => ("token.create".to_string(), None),
        ["settings"] => ("settings.update".to_string(), None),
        ["enroll"] if method == "POST" => ("token.enroll".to_string(), None),
        ["tokens", id, op] => (format!("token.{op}"), Some((*id).to_string())),
        ["connections", id, op] => (format!("conn.{op}"), Some(format!("conn:{id}"))),
        ["workers", id, "shell", "ticket"] if method == "POST" => {
            ("shell.ticket".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "files", "upload"] if method == "POST" => {
            ("file.upload".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "files", "download"] if method == "GET" => {
            ("file.download".to_string(), Some((*id).to_string()))
        }
        ["files", "copy"] if method == "POST" => ("file.copy".to_string(), None),
        ["workers", id, "processes", "kill"] if method == "POST" => {
            ("worker.process.kill".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "sessions"] if method == "GET" => {
            ("session.list".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "sessions", _] if method == "GET" => {
            ("session.history.view".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "sessions", _, "resume"] => {
            ("session.resume".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "sessions", _, "terminate"] => {
            ("session.terminate".to_string(), Some((*id).to_string()))
        }
        ["recordings"] if method == "GET" => ("recording.list".to_string(), None),
        ["recordings", id] if method == "GET" => {
            ("recording.download".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "freeze"] if method == "POST" => (
            "worker.identity.freeze".to_string(),
            Some((*id).to_string()),
        ),
        ["workers", id, "unfreeze"] if method == "POST" => (
            "worker.identity.unfreeze".to_string(),
            Some((*id).to_string()),
        ),
        ["workers", id, "revoke"] if method == "POST" => (
            "worker.identity.revoke".to_string(),
            Some((*id).to_string()),
        ),
        ["workers", id, "reactivate"] if method == "POST" => (
            "worker.identity.reactivate".to_string(),
            Some((*id).to_string()),
        ),
        [
            "workers",
            id,
            op @ ("control" | "prompt" | "exec" | "cancel" | "approve" | "reject"),
        ] => (format!("worker.{op}"), Some((*id).to_string())),
        ["workers", id, "leases"] if method == "POST" => {
            ("worker.lease.grant".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "leases", _] if method == "DELETE" => {
            ("worker.lease.revoke".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "config"] if method == "PATCH" => {
            ("worker.configure".to_string(), Some((*id).to_string()))
        }
        ["workers", id] if method == "PATCH" => {
            ("worker.update".to_string(), Some((*id).to_string()))
        }
        ["workers", id] if method == "DELETE" => {
            ("worker.forget".to_string(), Some((*id).to_string()))
        }
        ["tasks", id, "rerun"] => ("task.rerun".to_string(), Some((*id).to_string())),
        ["runbooks"] if method == "POST" => ("runbook.create".to_string(), None),
        ["runbooks", id] if method == "PUT" => {
            ("runbook.update".to_string(), Some((*id).to_string()))
        }
        ["runbooks", id] if method == "DELETE" => {
            ("runbook.delete".to_string(), Some((*id).to_string()))
        }
        ["runbooks", id, "run"] if method == "POST" => {
            ("runbook.run".to_string(), Some((*id).to_string()))
        }
        ["exec"] if method == "POST" => ("bulk.exec".to_string(), None),
        ["exec", id, "cancel"] => ("bulk.cancel".to_string(), Some((*id).to_string())),
        ["approvals", id] if method == "POST" => {
            ("approval.resolve".to_string(), Some((*id).to_string()))
        }
        ["groups"] if method == "POST" => ("group.create".to_string(), None),
        ["groups", id] if method == "DELETE" => {
            ("group.delete".to_string(), Some((*id).to_string()))
        }
        ["webhooks"] if method == "POST" => ("webhook.create".to_string(), None),
        ["webhooks", id] if method == "DELETE" => {
            ("webhook.delete".to_string(), Some((*id).to_string()))
        }
        ["jobs"] if method == "POST" => ("job.create".to_string(), None),
        ["jobs", id] if method == "DELETE" => ("job.delete".to_string(), Some((*id).to_string())),
        ["device-owners"] if method == "POST" => ("device_owner.set".to_string(), None),
        ["workers", id, "inventory"] if method == "POST" => (
            "worker.inventory.collect".to_string(),
            Some((*id).to_string()),
        ),
        ["agent", op] => (format!("admin_agent.{op}"), None),
        ["logout"] => ("admin.logout".to_string(), None),
        ["reauth"] => ("admin.reauth".to_string(), None),
        _ => (
            format!("admin.{}", segs.join("."))
                .trim_end_matches('.')
                .to_string(),
            None,
        ),
    }
}

/// Records a mutating admin request. Only whitelisted, non-secret body fields are kept.
fn audit_admin_request(
    app: &AdminAppState,
    req: &HttpRequest,
    actor: AuditActor,
    resp: &HttpResponse,
) {
    record_admin_audit(&app.core.audit, req, actor, resp);
}

fn record_admin_audit(
    audit: &crate::fleet::audit::AuditLog,
    req: &HttpRequest,
    actor: AuditActor,
    resp: &HttpResponse,
) {
    let (action, mut target) = admin_audit_action(&req.method, &req.path);
    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
    if action == "file.upload"
        && (200..=299).contains(&resp.status)
        && !body
            .get("final_chunk")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return;
    }
    let mut detail = serde_json::Map::new();
    for key in [
        "name",
        "role",
        "backend",
        "model",
        "reasoning",
        "req_id",
        "allow",
        "ttl_secs",
        "max_uses",
        "debug_unlimited",
        "activation",
        "allowed_tags",
        "require_approval",
        "scope",
        "admin_level",
        "action",
        "extra_tags",
        "removed_tags",
        "approved_tags",
        "task_id",
        "exec_id",
        "timeout_ms",
        "timeout_secs",
        "max_parallel",
        "record",
        "worker",
        "port",
        "src_worker",
        "src_path",
        "dst_worker",
        "dst_path",
        "overwrite",
        "mkdir",
        "subject",
        "scope_tags",
        "worker_id",
        "user_sub",
        "kind",
        "schedule",
        "run_if_offline",
        "idempotency_key",
        "expires_at",
        "format",
        "events",
    ] {
        if let Some(v) = body.get(key).filter(|v| !v.is_null()) {
            detail.insert(key.to_string(), v.clone());
        }
    }
    if action == "token.enroll" {
        if let Some(tags) = body.get("tags").filter(|v| v.is_array()) {
            detail.insert("tags".to_string(), tags.clone());
        }
    } else {
        for key in ["notes", "text", "command", "cwd", "selector"] {
            if let Some(val) = body.get(key).and_then(Value::as_str) {
                detail.insert(key.to_string(), Value::String(truncate_detail(val)));
            }
        }
    }
    if action == "worker.process.kill" {
        if let Some(kind) = body.get("kind").and_then(Value::as_str) {
            detail.insert("kind".to_string(), Value::String(truncate_detail(kind)));
        }
        if let Some(id) = body.get("id").and_then(Value::as_str) {
            detail.insert("id".to_string(), Value::String(truncate_detail(id)));
        }
    }
    if action == "file.copy" {
        if let Ok(v) = serde_json::from_slice::<Value>(&resp.body) {
            if let Some(bytes) = v.get("bytes").and_then(Value::as_u64) {
                detail.insert("bytes".to_string(), json!(bytes));
            }
            if let Some(sha) = v.get("sha256").and_then(Value::as_str) {
                detail.insert("sha256".to_string(), Value::String(truncate_detail(sha)));
            }
        }
    }
    if action == "file.upload" {
        if let Some(p) = body.get("path").and_then(Value::as_str) {
            detail.insert("path".to_string(), Value::String(truncate_detail(p)));
        }
        if let Some(uid) = body.get("upload_id").and_then(Value::as_str) {
            detail.insert("upload_id".to_string(), Value::String(truncate_detail(uid)));
        }
        if let Some(ts) = body.get("total_size").and_then(Value::as_u64) {
            detail.insert("total_size".to_string(), json!(ts));
        }
        if let Some(sha) = body.get("sha256").and_then(Value::as_str) {
            detail.insert("sha256".to_string(), Value::String(truncate_detail(sha)));
        }
        if let Some(ow) = body.get("overwrite").and_then(Value::as_bool) {
            detail.insert("overwrite".to_string(), json!(ow));
        }
    }
    if action.starts_with("session.") {
        let segs: Vec<&str> = req
            .path
            .trim_start_matches("/api/")
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if let Some(raw_sid) = segs.get(3) {
            let sid = percent_decode(raw_sid);
            if !sid.is_empty() {
                detail.insert("session_id".to_string(), Value::String(sid));
            }
        }
    }
    if action == "runbook.run"
        && let Some(params_obj) = body.get("params").and_then(Value::as_object)
    {
        let mut logged_params = serde_json::Map::new();
        for (k, v) in params_obj {
            if let Some(s) = v.as_str() {
                logged_params.insert(k.clone(), Value::String(truncate_chars(s, 200)));
            }
        }
        detail.insert("params".to_string(), Value::Object(logged_params));
    }
    if action == "settings.update"
        && let Some(obj) = body.as_object()
    {
        for (k, v) in obj {
            if v.is_number() || v.is_boolean() || v.as_str().is_some_and(|s| s.len() <= 16) {
                detail.insert(k.clone(), v.clone());
            }
        }
    }
    if action == "worker.lease.grant" {
        for key in ["task_id", "capability"] {
            if let Some(v) = body.get(key).and_then(Value::as_str) {
                detail.insert(key.to_string(), Value::String(truncate_detail(v)));
            }
        }
    }
    if action == "worker.lease.revoke"
        && let Some(id) = req.path.rsplit('/').next()
    {
        detail.insert("lease_id".to_string(), Value::String(truncate_detail(id)));
    }
    if action == "token.renew" {
        for key in ["ttl_secs", "rotate"] {
            if let Some(v) = body.get(key) {
                detail.insert(key.to_string(), v.clone());
            }
        }
    }
    // Response fields worth keeping (never the created token secret or enroll command).
    if let Ok(resp_body) = serde_json::from_slice::<Value>(&resp.body) {
        for key in [
            "kicked",
            "disconnected",
            "resolved",
            "cancelled",
            "task_id",
            "exec_id",
            "bulk_id",
            "rejected",
            "killed",
            "lowered",
            "lease_id",
            "expires_at",
            "revoked",
            "audit_head",
            "created",
        ] {
            if let Some(v) = resp_body.get(key) {
                detail.insert(key.to_string(), v.clone());
            }
        }
        if (action == "token.create" || action == "token.enroll")
            && let Some(id) = resp_body.pointer("/token/id").and_then(Value::as_str)
        {
            detail.insert("token_id".to_string(), Value::String(id.to_string()));
            if let Some(exp) = resp_body
                .pointer("/token/expires_at")
                .filter(|v| !v.is_null())
            {
                detail.insert("expires_at".to_string(), exp.clone());
            }
            if resp_body
                .pointer("/token/debug_unlimited")
                .and_then(Value::as_bool)
                == Some(true)
            {
                detail.insert("debug_unlimited".to_string(), json!(true));
            }
        }
        if action == "worker.identity.reactivate"
            && let Some(id) = resp_body.pointer("/token/id").and_then(Value::as_str)
        {
            detail.insert("token_id".to_string(), Value::String(id.to_string()));
            if let Some(exp) = resp_body.get("expires_at").filter(|v| !v.is_null()) {
                detail.insert("expires_at".to_string(), exp.clone());
            }
        }
        if action == "runbook.create"
            && let Some(id) = resp_body.pointer("/runbook/id").and_then(Value::as_str)
        {
            target = Some(id.to_string());
            detail.insert("runbook_id".to_string(), Value::String(id.to_string()));
        }
        if action == "runbook.run"
            && let Some(cmd) = resp_body.get("command").and_then(Value::as_str)
        {
            detail.insert("command".to_string(), Value::String(truncate_detail(cmd)));
        }
        if action == "file.upload" {
            if let Some(size) = resp_body.get("size").and_then(Value::as_u64) {
                detail.insert("size".to_string(), json!(size));
            }
            if let Some(sha) = resp_body.get("sha256").and_then(Value::as_str) {
                detail.insert("sha256".to_string(), Value::String(truncate_detail(sha)));
            }
            if let Some(p) = resp_body.get("path").and_then(Value::as_str) {
                detail.insert("path".to_string(), Value::String(truncate_detail(p)));
            }
        }
    }
    detail.insert("status".to_string(), json!(resp.status));
    let detail = Value::Object(detail);
    let err_msg = || {
        serde_json::from_slice::<Value>(&resp.body)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .unwrap_or_else(|| format!("HTTP {}", resp.status))
    };
    match resp.status {
        200..=299 => audit.ok(&action, actor, target, detail),
        401 | 403 | 429 => audit.denied(&action, actor, target, detail, err_msg()),
        _ => audit.error(&action, actor, target, detail, err_msg()),
    }
}

fn handle_audit_query(
    app: &AdminAppState,
    req: &HttpRequest,
    identity: &AdminIdentity,
) -> HttpResponse {
    let mut q = AuditQuery {
        limit: 200,
        ..AuditQuery::default()
    };
    for pair in req.query.as_deref().unwrap_or("").split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = percent_decode(v);
        match k {
            "limit" => q.limit = v.parse().unwrap_or(200),
            "action" if !v.is_empty() => q.action_prefix = Some(v),
            "q" if !v.is_empty() => q.contains = Some(v),
            "before" => q.before_seq = v.parse().ok(),
            "outcome" => {
                q.outcome = match v.as_str() {
                    "ok" => Some(AuditOutcome::Ok),
                    "error" => Some(AuditOutcome::Error),
                    "denied" => Some(AuditOutcome::Denied),
                    _ => None,
                }
            }
            _ => {}
        }
    }
    let mut records = app.core.audit.recent(&q);
    // G9: Viewer-level responses must not leak command text / worker output summaries,
    // which live in audit `detail` and `error`.
    if identity.principal.level == AdminLevel::Viewer {
        for rec in &mut records {
            rec.detail = json!({ "redacted": true });
            rec.error = rec.error.as_ref().map(|_| REDACTED_MARKER.to_string());
        }
    }
    HttpResponse::json(
        200,
        &json!({
            "records": records,
            "path": app.core.audit.path().map(|p| p.display().to_string()),
            "write_errors": app.core.audit.write_errors(),
        }),
    )
}

/// Minimal `application/x-www-form-urlencoded` value decoder (`+` and `%XX`).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn handle_tasks_query(
    app: &AdminAppState,
    req: &HttpRequest,
    identity: &AdminIdentity,
) -> HttpResponse {
    let mut q = TaskQuery {
        limit: 100,
        ..TaskQuery::default()
    };
    for pair in req.query.as_deref().unwrap_or("").split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = percent_decode(v);
        match k {
            "limit" => {
                if let Ok(n) = v.parse::<usize>() {
                    q.limit = n;
                }
            }
            "kind" if !v.is_empty() => {
                q.kind = match v.as_str() {
                    "prompt" => Some(TaskKind::Prompt),
                    "exec" => Some(TaskKind::Exec),
                    "tool" => Some(TaskKind::Tool),
                    _ => return HttpResponse::error_json(400, &format!("invalid task kind `{v}`")),
                };
            }
            "status" if !v.is_empty() => q.status = Some(v),
            "worker" if !v.is_empty() => q.worker = Some(v),
            "q" if !v.is_empty() => q.contains = Some(v),
            "before" if !v.is_empty() => q.before_ms = v.parse().ok(),
            _ => {}
        }
    }
    let mut tasks = app.core.history.query(&q);
    // G9: Viewer-level responses must not leak prompt/command text or output summaries.
    if identity.principal.level == AdminLevel::Viewer {
        for rec in &mut tasks {
            rec.text = REDACTED_MARKER.to_string();
            rec.summary = REDACTED_MARKER.to_string();
            rec.error = rec.error.take().map(|_| REDACTED_MARKER.to_string());
            // G9 (neon review): `params` can carry tool arguments / file paths / prompt
            // parameters — hide it wholesale from Viewers.
            rec.params = json!({ "redacted": true });
            for res in &mut rec.results {
                res.summary = REDACTED_MARKER.to_string();
            }
        }
    }
    HttpResponse::json(200, &json!({ "tasks": tasks }))
}

async fn handle_task_rerun(
    app: &AdminAppState,
    id: &str,
    identity: &AdminIdentity,
    actor: &AuditActor,
) -> HttpResponse {
    let Some(orig) = app.core.history.get(id) else {
        return HttpResponse::error_json(404, &format!("task `{id}` not found"));
    };
    const BULK_UNSUPPORTED: &str =
        "rerun not supported for this task (bulk exec rerun comes with the bulk exec view)";
    match orig.kind {
        TaskKind::Prompt => {
            if orig.workers.len() != 1 {
                return HttpResponse::error_json(400, BULK_UNSUPPORTED);
            }
            let worker_id = &orig.workers[0];
            let body = WorkerPromptBody {
                text: orig.text,
                backend: orig
                    .params
                    .get("backend")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                model: orig
                    .params
                    .get("model")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                reasoning: orig
                    .params
                    .get("reasoning")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                timeout_secs: orig.params.get("timeout_secs").and_then(Value::as_u64),
                show_thoughts: orig
                    .params
                    .get("show_thoughts")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            let resume_session = orig
                .params
                .get("resume_session")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            match app
                .workers
                .start_prompt(
                    worker_id,
                    body,
                    actor.clone(),
                    identity.principal.token_name.clone(),
                    Some(orig.id),
                    resume_session,
                )
                .await
            {
                Ok(task_id) => {
                    HttpResponse::json(202, &json!({ "task_id": task_id, "kind": "prompt" }))
                }
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        TaskKind::Exec => {
            if orig.workers.len() > 1 || orig.id.starts_with("b-") {
                let body = BulkExecBody {
                    selector: orig.selector.clone(),
                    command: orig.text.clone(),
                    cwd: orig
                        .params
                        .get("cwd")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    timeout_ms: orig.params.get("timeout_ms").and_then(Value::as_u64),
                    max_parallel: orig
                        .params
                        .get("max_parallel")
                        .and_then(Value::as_u64)
                        .and_then(|v| usize::try_from(v).ok()),
                    runbook_id: None,
                    runbook_name: None,
                };
                return match app.bulk.start(
                    body,
                    actor.clone(),
                    TaskActor::from_audit("admin", actor),
                    Some(orig.id),
                ) {
                    Ok((bulk_id, _workers)) => {
                        HttpResponse::json(202, &json!({ "kind": "bulk", "bulk_id": bulk_id }))
                    }
                    Err((status, msg)) => HttpResponse::error_json(status, &msg),
                };
            }
            if orig.workers.len() != 1 {
                return HttpResponse::error_json(400, BULK_UNSUPPORTED);
            }
            let worker_id = &orig.workers[0];
            let body = WorkerExecBody {
                command: orig.text,
                cwd: orig
                    .params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                timeout_ms: orig.params.get("timeout_ms").and_then(Value::as_u64),
            };
            match app.workers.start_exec(
                worker_id,
                body,
                actor.clone(),
                identity.principal.token_name.clone(),
                Some(orig.id),
            ) {
                Ok(exec_id) => {
                    HttpResponse::json(202, &json!({ "exec_id": exec_id, "kind": "exec" }))
                }
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        TaskKind::Tool => HttpResponse::error_json(400, BULK_UNSUPPORTED),
    }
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

    if let Some(resp) = rmm_api::dispatch(app, req, identity).await {
        return resp;
    }

    match (method, path) {
        ("GET", "/api/tunnels") => {
            HttpResponse::json(200, &json!({ "tunnels": app.core.fleet.list_tunnels() }))
        }
        ("POST", "/api/tunnels") => handle_tunnel_create(app, req, peer, identity, actor).await,
        ("POST", "/api/tunnels/vnc") => handle_screen_ticket(app, req, peer, identity, false),
        ("POST", "/api/tunnels/rdp") => handle_screen_ticket(app, req, peer, identity, true),
        ("DELETE", p) if p.starts_with("/api/tunnels/") => {
            let id = p.trim_start_matches("/api/tunnels/");
            if app.core.fleet.close_tunnel(id, "closed by admin") {
                HttpResponse::json(200, &json!({ "ok": true }))
            } else {
                HttpResponse::error_json(404, "no such tunnel")
            }
        }
        ("GET", "/api/overview") => HttpResponse::json(200, &app.core.overview()),
        ("GET", "/api/stats") => HttpResponse::json(200, &stats_document()),
        ("GET", "/api/connections") => {
            HttpResponse::json(200, &json!({ "connections": app.core.list_connections() }))
        }
        ("POST", p) if p.starts_with("/api/connections/") && p.ends_with("/disconnect") => {
            let Some(id_str) = strip_segment(p, "/api/connections/", "/disconnect") else {
                return HttpResponse::error_json(404, "not found");
            };
            let Ok(conn_id) = id_str.parse::<u64>() else {
                return HttpResponse::error_json(400, "invalid connection id");
            };
            let disconnected = app.core.disconnect_connection(conn_id);
            HttpResponse::json(200, &json!({ "disconnected": disconnected }))
        }
        ("GET", "/api/workers") => HttpResponse::json(
            200,
            &json!({
                "server_version": env!("CARGO_PKG_VERSION"),
                "persistent": app.core.fleet.inventory.is_persistent(),
                "workers": visible_workers(app, identity),
            }),
        ),
        ("GET", "/api/workers/install-command") => handle_install_command(app, req, actor),
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/leases") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/leases") else {
                return HttpResponse::error_json(404, "not found");
            };
            if identity.principal.level < AdminLevel::Admin {
                return HttpResponse::error_json(403, "insufficient role: leases require admin");
            }
            let body: crate::fleet::LeaseGrantRequest = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(err) => {
                    return HttpResponse::error_json(400, &format!("invalid lease request: {err}"));
                }
            };
            // The lease owner is always the authenticated admin, never client supplied.
            let principal = format!("admin:{}", identity.principal.token_id);
            match app.core.grant_lease(id, principal, body).await {
                Ok(lease) => HttpResponse::json(201, &lease),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("DELETE", p) if p.starts_with("/api/workers/") && p.contains("/leases/") => {
            let Some((id, lease_id)) = p
                .strip_prefix("/api/workers/")
                .and_then(|rest| rest.split_once("/leases/"))
                .filter(|(id, lease)| {
                    !id.is_empty() && !id.contains('/') && !lease.is_empty() && !lease.contains('/')
                })
            else {
                return HttpResponse::error_json(404, "not found");
            };
            if identity.principal.level < AdminLevel::Admin {
                return HttpResponse::error_json(403, "insufficient role: leases require admin");
            }
            match app.core.revoke_lease(id, lease_id).await {
                Ok(result) => HttpResponse::json(200, &result),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("PATCH", p) if p.starts_with("/api/workers/") && p.ends_with("/config") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/config") else {
                return HttpResponse::error_json(404, "not found");
            };
            if identity.principal.level < AdminLevel::Admin {
                return HttpResponse::error_json(
                    403,
                    "insufficient role: changing worker configuration requires admin",
                );
            }
            let body: PatchWorkerConfigBody = if req.body.iter().all(u8::is_ascii_whitespace) {
                PatchWorkerConfigBody::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(b) => b,
                    Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
                }
            };
            if let Some(tags) = &body.tags
                && let Err(msg) = validate_tag_list("tags", tags)
            {
                return HttpResponse::error_json(400, &msg);
            }
            if let Some(max_tasks) = body.max_tasks
                && !(1..=64).contains(&max_tasks)
            {
                return HttpResponse::error_json(400, "max_tasks must be 1..=64");
            }
            let params = crate::fleet::proto::WorkerConfigureParams {
                permission: body.permission,
                allow_remote_shell: body.allow_remote_shell,
                allow_remote_upload: body.allow_remote_upload,
                allow_remote_control: body.allow_remote_control,
                max_tasks: body.max_tasks,
                tags: body.tags,
            };
            match app
                .core
                .configure_worker(id, serde_json::to_value(params).unwrap_or(Value::Null))
                .await
            {
                Ok(config) => HttpResponse::json(200, &json!({ "worker": id, "config": config })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("PATCH", p) if p.starts_with("/api/workers/") => {
            let Some(id) = p
                .strip_prefix("/api/workers/")
                .filter(|id| !id.is_empty() && !id.contains('/'))
            else {
                return HttpResponse::error_json(404, "not found");
            };
            let body: PatchWorkerBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            if (body.extra_tags.is_some()
                || body.removed_tags.is_some()
                || body.approved_tags.is_some())
                && identity.principal.level < AdminLevel::Admin
            {
                return HttpResponse::error_json(
                    403,
                    "insufficient role: changing worker tags requires admin",
                );
            }
            if let Err(msg) = validate_patch_body(&body) {
                return HttpResponse::error_json(400, &msg);
            }
            if (body.extra_tags.is_some()
                || body.removed_tags.is_some()
                || body.approved_tags.is_some())
                && !rmm_api::may_change_tags(app, identity, id, body.extra_tags.as_deref())
            {
                return HttpResponse::error_json(
                    403,
                    "changing tags needs admin scope on both the old and the new tags",
                );
            }
            let mut view = match app.core.patch_worker(
                id,
                body.extra_tags.as_deref(),
                body.removed_tags.as_deref(),
                body.notes.as_deref(),
            ) {
                Ok(Some(view)) => view,
                Ok(None) => return HttpResponse::error_json(404, "worker not found"),
                Err(err) => return HttpResponse::error_json(400, &format!("{err:#}")),
            };
            if let Some(ref approved_tags) = body.approved_tags {
                match app
                    .core
                    .patch_worker_approved_tags(id, Some(approved_tags.as_slice()))
                {
                    Ok(Some(rec)) => {
                        view = app.core.worker_inventory_view(&rec);
                    }
                    Ok(None) => return HttpResponse::error_json(404, "worker not found"),
                    Err(err) => return HttpResponse::error_json(400, &format!("{err:#}")),
                }
            }
            HttpResponse::json(200, &json!({ "worker": view }))
        }
        ("DELETE", p) if p.starts_with("/api/workers/") => {
            let Some(id) = p
                .strip_prefix("/api/workers/")
                .filter(|id| !id.is_empty() && !id.contains('/'))
            else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.forget_worker(id) {
                Ok(()) => HttpResponse::json(200, &json!({ "forgotten": true })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/approve") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/approve") else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.approve_worker(id) {
                Ok(view) => HttpResponse::json(200, &json!({ "worker": view })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/reject") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/reject") else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.reject_worker(id) {
                Ok(()) => HttpResponse::json(200, &json!({ "rejected": true })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/freeze") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/freeze") else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.freeze_worker_identity(id) {
                Ok(Some((rec, kicked))) => HttpResponse::json(
                    200,
                    &json!({
                        "worker": app.core.worker_inventory_view(&rec),
                        "kicked": kicked,
                    }),
                ),
                Ok(None) => HttpResponse::error_json(404, "worker not found"),
                Err(err) => HttpResponse::error_json(400, &format!("{err:#}")),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/unfreeze") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/unfreeze") else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.unfreeze_worker_identity(id) {
                Ok(Some(rec)) => HttpResponse::json(
                    200,
                    &json!({ "worker": app.core.worker_inventory_view(&rec) }),
                ),
                Ok(None) => HttpResponse::error_json(404, "worker not found"),
                Err(err) => HttpResponse::error_json(400, &format!("{err:#}")),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/revoke") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/revoke") else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.revoke_worker_identity(id) {
                Ok(Some((rec, kicked))) => HttpResponse::json(
                    200,
                    &json!({
                        "worker": app.core.worker_inventory_view(&rec),
                        "kicked": kicked,
                    }),
                ),
                Ok(None) => HttpResponse::error_json(404, "worker not found"),
                Err(err) => HttpResponse::error_json(400, &format!("{err:#}")),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/reactivate") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/reactivate") else {
                return HttpResponse::error_json(404, "not found");
            };
            let body: ReactivateWorkerBody = if req.body.iter().all(u8::is_ascii_whitespace) {
                ReactivateWorkerBody::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(b) => b,
                    Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
                }
            };
            let ttl_secs = body.ttl_secs.unwrap_or(900);
            match app.core.create_reactivation_token(id, ttl_secs) {
                Ok(Some(created)) => {
                    let mut command = format!(
                        "mini_harness worker --server {} --activation-token {} --reactivate",
                        app.fleet_addr, created.secret
                    );
                    if app.fleet_tls {
                        command.push_str(" --tls");
                    }
                    HttpResponse::json(
                        201,
                        &json!({
                            "token": created.view,
                            "secret": created.secret,
                            "command": command,
                            "expires_at": created.view.expires_at,
                        }),
                    )
                }
                Ok(None) => HttpResponse::error_json(404, "worker not found"),
                Err(err) => HttpResponse::error_json(400, &format!("{err:#}")),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/shell/ticket") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/shell/ticket") else {
                return HttpResponse::error_json(404, "not found");
            };
            handle_shell_ticket(app, req, peer, id, identity)
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/prompt") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/prompt") else {
                return HttpResponse::error_json(404, "not found");
            };
            let body: WorkerPromptBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            match app
                .workers
                .start_prompt(
                    id,
                    body,
                    actor.clone(),
                    identity.principal.token_name.clone(),
                    None,
                    None,
                )
                .await
            {
                Ok(task_id) => HttpResponse::json(202, &json!({ "task_id": task_id })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/exec") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/exec") else {
                return HttpResponse::error_json(404, "not found");
            };
            let body: WorkerExecBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            match app.workers.start_exec(
                id,
                body,
                actor.clone(),
                identity.principal.token_name.clone(),
                None,
            ) {
                Ok(exec_id) => HttpResponse::json(202, &json!({ "exec_id": exec_id })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/cancel") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/cancel") else {
                return HttpResponse::error_json(404, "not found");
            };
            let body: WorkerCancelBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            match app.workers.cancel(id, body, identity.principal.level) {
                Ok(cancelled) => HttpResponse::json(200, &json!({ "cancelled": cancelled })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/control") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/control") else {
                return HttpResponse::error_json(404, "not found");
            };
            let body: ControlBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => {
                    return HttpResponse::error_json(
                        400,
                        "invalid JSON body (action: drain|undrain|shutdown|restart)",
                    );
                }
            };
            if body.action.is_terminal() && identity.principal.level < AdminLevel::Admin {
                return HttpResponse::error_json(
                    403,
                    &format!(
                        "insufficient role: `{}` requires admin",
                        body.action.as_str()
                    ),
                );
            }
            match app.core.worker_control(id, body.action).await {
                Ok(v) => HttpResponse::json(200, &v),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("GET", p) if p.starts_with("/api/workers/") && p.ends_with("/sessions") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/sessions") else {
                return HttpResponse::error_json(404, "not found");
            };
            let limit = match query_param(req.query.as_deref(), "limit").filter(|s| !s.is_empty()) {
                Some(raw) => match raw.parse::<usize>() {
                    Ok(v) => Some(v.clamp(1, SESSIONS_LIST_MAX)),
                    Err(_) => {
                        return HttpResponse::error_json(400, "invalid `limit` query parameter");
                    }
                },
                None => None,
            };
            match app.core.worker_sessions(id, limit).await {
                Ok(v) => HttpResponse::json(200, &v),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("GET", p) if parse_worker_session_id(p).is_some() => {
            let (id, raw_sid) = parse_worker_session_id(p).expect("checked is_some");
            let sid = percent_decode(raw_sid);
            if let Err(err) = validate_session_id(&sid) {
                app.core.audit.error(
                    "session.history.view",
                    actor.clone(),
                    Some(id.to_string()),
                    json!({ "status": 400 }),
                    format!("invalid session id: {err}"),
                );
                return HttpResponse::error_json(400, &format!("invalid session id: {err}"));
            }
            let max_bytes =
                match query_param(req.query.as_deref(), "max_bytes").filter(|s| !s.is_empty()) {
                    Some(raw) => match raw.parse::<usize>() {
                        Ok(v) => Some(v.min(SESSION_HISTORY_MAX_BYTES)),
                        Err(_) => {
                            app.core.audit.error(
                                "session.history.view",
                                actor.clone(),
                                Some(id.to_string()),
                                json!({ "session_id": sid, "status": 400 }),
                                "invalid `max_bytes` query parameter".to_string(),
                            );
                            return HttpResponse::error_json(
                                400,
                                "invalid `max_bytes` query parameter",
                            );
                        }
                    },
                    None => None,
                };
            match app.core.worker_session_history(id, &sid, max_bytes).await {
                Ok(v) => {
                    let entries = v
                        .get("entries")
                        .and_then(Value::as_array)
                        .map(|a| a.len())
                        .unwrap_or(0);
                    let truncated = v.get("truncated").and_then(Value::as_bool).unwrap_or(false);
                    app.core.audit.ok(
                        "session.history.view",
                        actor.clone(),
                        Some(id.to_string()),
                        json!({
                            "session_id": sid,
                            "entries": entries,
                            "truncated": truncated,
                            "status": 200,
                        }),
                    );
                    HttpResponse::json(200, &v)
                }
                Err((status, msg)) => {
                    let detail = json!({
                        "session_id": sid,
                        "status": status,
                    });
                    if status == 403 {
                        app.core.audit.denied(
                            "session.history.view",
                            actor.clone(),
                            Some(id.to_string()),
                            detail,
                            msg.clone(),
                        );
                    } else {
                        app.core.audit.error(
                            "session.history.view",
                            actor.clone(),
                            Some(id.to_string()),
                            detail,
                            msg.clone(),
                        );
                    }
                    HttpResponse::error_json(status, &msg)
                }
            }
        }
        ("POST", p) if parse_worker_session_action(p, "resume").is_some() => {
            let (id, raw_sid) = parse_worker_session_action(p, "resume").expect("checked is_some");
            let sid = percent_decode(raw_sid);
            if let Err(err) = validate_session_id(&sid) {
                return HttpResponse::error_json(400, &format!("invalid session id: {err}"));
            }
            let body: WorkerPromptBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            match app
                .workers
                .start_prompt(
                    id,
                    body,
                    actor.clone(),
                    identity.principal.token_name.clone(),
                    None,
                    Some(sid),
                )
                .await
            {
                Ok(task_id) => HttpResponse::json(202, &json!({ "task_id": task_id })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if parse_worker_session_action(p, "terminate").is_some() => {
            let (id, raw_sid) =
                parse_worker_session_action(p, "terminate").expect("checked is_some");
            let sid = percent_decode(raw_sid);
            if let Err(err) = validate_session_id(&sid) {
                return HttpResponse::error_json(400, &format!("invalid session id: {err}"));
            }
            let listed = match app.core.worker_sessions(id, Some(SESSIONS_LIST_MAX)).await {
                Ok(v) => v,
                Err((status, msg)) => return HttpResponse::error_json(status, &msg),
            };
            let Some(task_id) = listed
                .get("sessions")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter().find_map(|item| {
                        (item.get("session_id").and_then(Value::as_str) == Some(sid.as_str()))
                            .then(|| item.get("active_task_id").and_then(Value::as_str))
                            .flatten()
                    })
                })
                .map(ToString::to_string)
            else {
                return HttpResponse::error_json(404, "session is not running");
            };
            let authority = if identity.principal.level >= AdminLevel::Admin {
                CancelAuthority::AdminFull
            } else {
                CancelAuthority::AdminOperator
            };
            match app
                .core
                .fleet
                .cancel_task(&task_id, authority, None, Some(id), None)
            {
                Ok(cancelled) => {
                    HttpResponse::json(200, &json!({ "cancelled": cancelled, "task_id": task_id }))
                }
                Err((code, msg)) => HttpResponse::error_json(map_fleet_error(code), &msg),
            }
        }
        ("GET", p) if p.starts_with("/api/workers/") && p.ends_with("/logs") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/logs") else {
                return HttpResponse::error_json(404, "not found");
            };
            let since = match query_param(req.query.as_deref(), "since").filter(|s| !s.is_empty()) {
                Some(raw) => match raw.parse::<u64>() {
                    Ok(v) => Some(v),
                    Err(_) => {
                        return HttpResponse::error_json(400, "invalid `since` query parameter");
                    }
                },
                None => None,
            };
            let limit = match query_param(req.query.as_deref(), "limit").filter(|s| !s.is_empty()) {
                Some(raw) => match raw.parse::<usize>() {
                    Ok(v) => Some(v.min(1000)),
                    Err(_) => {
                        return HttpResponse::error_json(400, "invalid `limit` query parameter");
                    }
                },
                None => None,
            };
            match app.core.worker_logs(id, since, limit).await {
                Ok(v) => HttpResponse::json(200, &v),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("GET", p) if p.starts_with("/api/workers/") && p.ends_with("/shells") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/shells") else {
                return HttpResponse::error_json(404, "not found");
            };
            if let Err(err) = validate_worker_id(id) {
                return HttpResponse::error_json(400, &format!("invalid worker id: {err}"));
            }
            if app.core.fleet.worker(id).is_none() {
                return HttpResponse::error_json(404, &format!("worker `{id}` is not connected"));
            }
            HttpResponse::json(200, &json!({ "shells": app.core.fleet.list_shells(id) }))
        }
        ("GET", p) if p.starts_with("/api/workers/") && p.ends_with("/processes") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/processes") else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.worker_processes(id).await {
                Ok(v) => HttpResponse::json(200, &v),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/processes/kill") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/processes/kill") else {
                return HttpResponse::error_json(404, "not found");
            };
            let body: KillProcessBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            if !matches!(body.kind.as_str(), "prompt" | "exec" | "shell") {
                return HttpResponse::error_json(
                    400,
                    "invalid process kind (expected prompt|exec|shell)",
                );
            }
            if body.id.trim().is_empty() {
                return HttpResponse::error_json(400, "process id must be non-empty");
            }
            if body.kind == "shell" && identity.principal.level < AdminLevel::Admin {
                return HttpResponse::error_json(
                    403,
                    "insufficient role: killing a shell requires admin",
                );
            }
            match app.core.worker_kill_process(id, &body.kind, &body.id).await {
                Ok(v) => HttpResponse::json(200, &v),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("GET", p) if p.starts_with("/api/workers/") && p.ends_with("/files") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/files") else {
                return HttpResponse::error_json(404, "not found");
            };
            if let Err(err) = validate_worker_id(id) {
                return HttpResponse::error_json(400, &format!("invalid worker id: {err}"));
            }
            let file_path = query_param(req.query.as_deref(), "path").unwrap_or_default();
            if file_path.len() > 4096 {
                return HttpResponse::error_json(400, "path exceeds maximum length (4096 bytes)");
            }
            match app.core.worker_file_list(id, &file_path).await {
                Ok(v) => HttpResponse::json(200, &v),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("GET", p) if p.starts_with("/api/workers/") && p.ends_with("/files/download") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/files/download") else {
                return HttpResponse::error_json(404, "not found");
            };
            if let Err(err) = validate_worker_id(id) {
                app.core.audit.error(
                    "file.download",
                    actor.clone(),
                    Some(truncate_detail(id)),
                    json!({ "status": 400 }),
                    format!("invalid worker id: {err}"),
                );
                return HttpResponse::error_json(400, &format!("invalid worker id: {err}"));
            }
            let file_path = query_param(req.query.as_deref(), "path").unwrap_or_default();
            if file_path.trim().is_empty() || file_path.len() > 4096 {
                let msg = if file_path.trim().is_empty() {
                    "missing `path` query parameter"
                } else {
                    "path exceeds maximum length (4096 bytes)"
                };
                app.core.audit.error(
                    "file.download",
                    actor.clone(),
                    Some(id.to_string()),
                    json!({ "path": truncate_detail(&file_path), "status": 400 }),
                    msg.to_string(),
                );
                return HttpResponse::error_json(400, msg);
            }
            match app.core.download_worker_file(id, &file_path).await {
                Ok((bytes, sha256, file_name)) => {
                    let size = bytes.len();
                    let safe_name = sanitize_download_filename(&file_name);
                    app.core.audit.ok(
                        "file.download",
                        actor.clone(),
                        Some(id.to_string()),
                        json!({
                            "path": truncate_detail(&file_path),
                            "size": size,
                            "sha256": sha256,
                            "status": 200,
                        }),
                    );
                    HttpResponse::new(200)
                        .header("Content-Type", "application/octet-stream")
                        .header(
                            "Content-Disposition",
                            format!("attachment; filename=\"{safe_name}\""),
                        )
                        .header("X-Content-Type-Options", "nosniff")
                        .header("X-Content-SHA256", sha256)
                        .body(bytes)
                }
                Err((status, msg)) => {
                    let detail = json!({
                        "path": truncate_detail(&file_path),
                        "status": status,
                    });
                    if status == 403 {
                        app.core.audit.denied(
                            "file.download",
                            actor.clone(),
                            Some(id.to_string()),
                            detail,
                            msg.clone(),
                        );
                    } else {
                        app.core.audit.error(
                            "file.download",
                            actor.clone(),
                            Some(id.to_string()),
                            detail,
                            msg.clone(),
                        );
                    }
                    HttpResponse::error_json(status, &msg)
                }
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/files/upload") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/files/upload") else {
                return HttpResponse::error_json(404, "not found");
            };
            if let Err(err) = validate_worker_id(id) {
                return HttpResponse::error_json(400, &format!("invalid worker id: {err}"));
            }
            let body: FileWriteParams = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            if body.path.len() > 4096 {
                return HttpResponse::error_json(400, "path exceeds maximum length (4096 bytes)");
            }
            match app.core.worker_file_write(id, body).await {
                Ok(v) => HttpResponse::json(200, &v),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", "/api/files/copy") => {
            let body: FileCopyBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            if body.src_path.len() > 4096 || body.dst_path.len() > 4096 {
                return HttpResponse::error_json(400, "path exceeds maximum length (4096 bytes)");
            }
            if let Err(err) = validate_worker_id(&body.src_worker) {
                return HttpResponse::error_json(400, &format!("invalid source worker: {err}"));
            }
            if let Err(err) = validate_worker_id(&body.dst_worker) {
                return HttpResponse::error_json(
                    400,
                    &format!("invalid destination worker: {err}"),
                );
            }
            match app
                .core
                .copy_worker_file(
                    &body.src_worker,
                    &body.src_path,
                    &body.dst_worker,
                    &body.dst_path,
                    body.overwrite,
                    body.mkdir,
                )
                .await
            {
                Ok(v) => HttpResponse::json(200, &v),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", "/api/exec") => {
            let body: BulkExecBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            let allowed = rmm_api::allowed_workers(app, identity, AdminLevel::Operator);
            match app.bulk.start_scoped(
                body,
                actor.clone(),
                TaskActor::from_audit("admin", actor),
                None,
                allowed.as_ref(),
            ) {
                Ok((bulk_id, workers)) => {
                    HttpResponse::json(202, &json!({ "bulk_id": bulk_id, "workers": workers }))
                }
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("GET", "/api/exec") => HttpResponse::json(200, &json!({ "bulks": app.bulk.list() })),
        ("POST", p) if p.starts_with("/api/exec/") && p.ends_with("/cancel") => {
            let Some(id) = strip_segment(p, "/api/exec/", "/cancel") else {
                return HttpResponse::error_json(404, "not found");
            };
            let cancelled = app.bulk.cancel(id);
            HttpResponse::json(200, &json!({ "cancelled": cancelled }))
        }
        ("GET", p) if p.starts_with("/api/exec/") => {
            let Some(id) = p
                .strip_prefix("/api/exec/")
                .filter(|id| !id.is_empty() && !id.contains('/'))
            else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.bulk.snapshot(id) {
                Some(snap) => HttpResponse::json(200, &snap),
                None => HttpResponse::error_json(404, &format!("bulk exec `{id}` not found")),
            }
        }
        ("GET", "/api/runbooks") => {
            HttpResponse::json(200, &json!({ "runbooks": app.core.runbooks.list() }))
        }
        ("POST", "/api/runbooks") => {
            let body: RunbookInput = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            let created_by = if identity.principal.token_name.trim().is_empty() {
                "admin"
            } else {
                identity.principal.token_name.as_str()
            };
            match app.core.runbooks.create(body, created_by) {
                Ok(rb) => HttpResponse::json(201, &json!({ "runbook": rb })),
                Err(err) => map_runbook_err(err),
            }
        }
        ("POST", p) if p.starts_with("/api/runbooks/") && p.ends_with("/run") => {
            let Some(id) = strip_segment(p, "/api/runbooks/", "/run") else {
                return HttpResponse::error_json(404, "not found");
            };
            let body: RunRunbookBody = if req.body.iter().all(u8::is_ascii_whitespace) {
                RunRunbookBody::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(b) => b,
                    Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
                }
            };
            let Some(rb) = app.core.runbooks.get(id) else {
                return HttpResponse::error_json(404, &format!("runbook `{id}` not found"));
            };
            let effective_selector = match body.selector.as_deref().map(str::trim) {
                Some(sel) if sel != rb.selector => {
                    if !rb.allow_selector_override {
                        return HttpResponse::error_json(
                            403,
                            "selector override is not allowed for this runbook",
                        );
                    }
                    sel.to_string()
                }
                _ => rb.selector.clone(),
            };
            let rendered = match app.core.runbooks.render(&rb, &body.params) {
                Ok(cmd) => cmd,
                Err(msg) => return HttpResponse::error_json(400, &msg),
            };
            let bulk_body = BulkExecBody {
                selector: effective_selector,
                command: rendered.clone(),
                cwd: None,
                timeout_ms: rb.timeout_ms,
                max_parallel: rb.max_parallel,
                runbook_id: Some(rb.id.clone()),
                runbook_name: Some(rb.name.clone()),
            };
            let allowed = rmm_api::allowed_workers(app, identity, AdminLevel::Operator);
            match app.bulk.start_scoped(
                bulk_body,
                actor.clone(),
                TaskActor::from_audit("admin", actor),
                None,
                allowed.as_ref(),
            ) {
                Ok((bulk_id, workers)) => {
                    let _ = app.core.runbooks.mark_run(&rb.id, &bulk_id);
                    HttpResponse::json(
                        202,
                        &json!({
                            "bulk_id": bulk_id,
                            "workers": workers,
                            "command": rendered,
                        }),
                    )
                }
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("GET", p) if p.starts_with("/api/runbooks/") => {
            let Some(id) = p
                .strip_prefix("/api/runbooks/")
                .filter(|id| !id.is_empty() && !id.contains('/'))
            else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.runbooks.get(id) {
                Some(rb) => HttpResponse::json(200, &json!({ "runbook": rb })),
                None => HttpResponse::error_json(404, &format!("runbook `{id}` not found")),
            }
        }
        ("PUT", p) if p.starts_with("/api/runbooks/") => {
            let Some(id) = p
                .strip_prefix("/api/runbooks/")
                .filter(|id| !id.is_empty() && !id.contains('/'))
            else {
                return HttpResponse::error_json(404, "not found");
            };
            let body: RunbookInput = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            match app.core.runbooks.update(id, body) {
                Ok(rb) => HttpResponse::json(200, &json!({ "runbook": rb })),
                Err(err) => map_runbook_err(err),
            }
        }
        ("DELETE", p) if p.starts_with("/api/runbooks/") => {
            let Some(id) = p
                .strip_prefix("/api/runbooks/")
                .filter(|id| !id.is_empty() && !id.contains('/'))
            else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.runbooks.delete(id) {
                Ok(true) => HttpResponse::json(200, &json!({ "deleted": true })),
                Ok(false) => HttpResponse::error_json(404, &format!("runbook `{id}` not found")),
                Err(err) => map_runbook_err(err),
            }
        }
        ("GET", "/api/tasks") => handle_tasks_query(app, req, identity),
        ("GET", p) if p.starts_with("/api/tasks/") && p.ends_with("/output") => {
            let Some(id) = strip_segment(p, "/api/tasks/", "/output") else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.history.read_output(id) {
                Some(bytes) => HttpResponse::new(200)
                    .header("Content-Type", "text/plain; charset=utf-8")
                    .header("X-Content-Type-Options", "nosniff")
                    .body(bytes),
                None => HttpResponse::error_json(404, &format!("no stored output for task `{id}`")),
            }
        }
        ("GET", p) if p.starts_with("/api/tasks/") => {
            let Some(id) = p
                .strip_prefix("/api/tasks/")
                .filter(|id| !id.is_empty() && !id.contains('/'))
            else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.history.get(id) {
                Some(mut task) => {
                    // G9: Viewer-level single-task view also hides command text/summaries.
                    if identity.principal.level == AdminLevel::Viewer {
                        task.text = REDACTED_MARKER.to_string();
                        task.summary = REDACTED_MARKER.to_string();
                        task.error = task.error.take().map(|_| REDACTED_MARKER.to_string());
                        // G9 (neon review): `params` can carry tool arguments / file
                        // paths / prompt parameters — hide it wholesale from Viewers.
                        task.params = json!({ "redacted": true });
                        for res in &mut task.results {
                            res.summary = REDACTED_MARKER.to_string();
                        }
                    }
                    HttpResponse::json(200, &json!({ "task": task }))
                }
                None => HttpResponse::error_json(404, &format!("task `{id}` not found")),
            }
        }
        ("POST", p) if p.starts_with("/api/tasks/") && p.ends_with("/rerun") => {
            let Some(id) = strip_segment(p, "/api/tasks/", "/rerun") else {
                return HttpResponse::error_json(404, "not found");
            };
            handle_task_rerun(app, id, identity, actor).await
        }
        ("GET", "/api/recordings") => handle_recordings_list(app, req),
        ("GET", p) if p.starts_with("/api/recordings/") => handle_recording_download(app, p, actor),
        ("GET", "/api/settings") => HttpResponse::json(200, &app.core.fleet.settings.view()),
        ("PATCH", "/api/settings") => handle_settings_patch(app, req, identity, actor),
        ("GET", "/api/tokens/presets") => {
            HttpResponse::json(200, &json!({ "presets": token_presets() }))
        }
        ("POST", p) if p.starts_with("/api/tokens/") && p.ends_with("/renew") => {
            let Some(id) = strip_segment(p, "/api/tokens/", "/renew") else {
                return HttpResponse::error_json(404, "not found");
            };
            handle_token_renew(app, req, id)
        }
        ("GET", "/api/tokens") => {
            HttpResponse::json(200, &json!({ "tokens": app.core.list_tokens() }))
        }
        ("POST", "/api/enroll") => {
            let body: EnrollBody = if req.body.iter().all(u8::is_ascii_whitespace) {
                EnrollBody::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(b) => b,
                    Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
                }
            };
            if let Some(tags) = &body.tags
                && let Err(msg) = validate_tag_list("tags", tags)
            {
                return HttpResponse::error_json(400, &msg);
            }
            let name = body.name.as_deref().unwrap_or("enroll");
            let ttl_secs = match body.ttl_secs {
                None => Some(900),
                Some(opt) => opt,
            };
            let max_uses = match body.max_uses {
                None => Some(1),
                Some(opt) => opt,
            };
            let allowed_tags = body.tags.clone().unwrap_or_default();
            match app.core.create_activation_token(
                name,
                ActivationTokenOpts {
                    ttl_secs,
                    max_uses,
                    debug_unlimited: body.debug_unlimited,
                    allowed_tags,
                    reactivate_worker_id: None,
                    require_approval: body.require_approval,
                    enroll_compat: true,
                },
            ) {
                Ok(created) => {
                    let mut command = format!(
                        "mini_harness worker --server {} --activation-token {}",
                        app.fleet_addr, created.secret
                    );
                    if let Some(tags) = &body.tags {
                        for tag in tags {
                            command.push_str(" --tag ");
                            command.push_str(tag.trim());
                        }
                    }
                    if app.fleet_tls {
                        command.push_str(" --tls");
                    }
                    HttpResponse::json(
                        201,
                        &json!({
                            "token": created.view,
                            "secret": created.secret,
                            "command": command,
                            "expires_at": created.view.expires_at,
                            "max_uses": created.view.max_uses,
                            "debug_unlimited": created.view.debug_unlimited,
                        }),
                    )
                }
                Err(err) => HttpResponse::error_json(400, &format!("{err:#}")),
            }
        }
        ("POST", "/api/tokens") => {
            let mut body: CreateTokenBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            let default_ttl = app.core.fleet.settings.get().default_token_ttl_secs;
            if body.ttl_secs.is_none() && !body.debug_unlimited && default_ttl > 0 {
                body.ttl_secs = Some(default_ttl);
            }
            // Never mint an admin-panel credential above the caller's own level.
            if body.role == Role::Admin
                && let Some(requested) = body.admin_level
                && requested > identity.principal.level
            {
                return HttpResponse::error_json(
                    403,
                    &format!(
                        "cannot create an admin token with level {requested} above your own ({})",
                        identity.principal.level
                    ),
                );
            }
            if body.activation && body.role != Role::Worker {
                return HttpResponse::error_json(
                    400,
                    "activation tokens are only supported for role=worker",
                );
            }
            if let Some(ref tags) = body.allowed_tags
                && let Err(msg) = validate_tag_list("allowed_tags", tags)
            {
                return HttpResponse::error_json(400, &msg);
            }
            let unlimited_expiry = body.ttl_secs.is_none();
            let unlimited_uses =
                body.role == Role::Worker && body.activation && body.max_uses.is_none();
            if (unlimited_expiry || unlimited_uses) && !body.debug_unlimited {
                return HttpResponse::error_json(
                    400,
                    "unlimited tokens (no expiry or unlimited uses) require explicit debug_unlimited=true confirmation",
                );
            }
            let res = if body.role == Role::Worker && body.activation {
                app.core.create_activation_token(
                    &body.name,
                    ActivationTokenOpts {
                        ttl_secs: body.ttl_secs,
                        max_uses: body.max_uses,
                        debug_unlimited: body.debug_unlimited,
                        allowed_tags: body.allowed_tags.unwrap_or_default(),
                        reactivate_worker_id: None,
                        require_approval: body.require_approval,
                        enroll_compat: false,
                    },
                )
            } else if body.debug_unlimited {
                app.core.create_debug_token(
                    &body.name,
                    body.role,
                    CreateTokenOpts {
                        ttl_secs: body.ttl_secs,
                        scope: body.scope,
                        admin_level: body.admin_level,
                        enroll: false,
                    },
                )
            } else {
                app.core.create_token_with(
                    &body.name,
                    body.role,
                    CreateTokenOpts {
                        ttl_secs: body.ttl_secs,
                        scope: body.scope,
                        admin_level: body.admin_level,
                        enroll: false,
                    },
                )
            };
            match res {
                Ok(created) => HttpResponse::json(
                    201,
                    &json!({
                        "token": created.view,
                        "secret": created.secret,
                    }),
                ),
                Err(err) => HttpResponse::error_json(400, &format!("{err:#}")),
            }
        }
        ("POST", p) if p.starts_with("/api/tokens/") && p.ends_with("/freeze") => {
            let Some(id) = strip_segment(p, "/api/tokens/", "/freeze") else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.freeze_token(id) {
                Ok((view, kicked)) => {
                    HttpResponse::json(200, &json!({ "token": view, "kicked": kicked }))
                }
                Err(err) => map_token_err(&err),
            }
        }
        ("POST", p) if p.starts_with("/api/tokens/") && p.ends_with("/unfreeze") => {
            let Some(id) = strip_segment(p, "/api/tokens/", "/unfreeze") else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.unfreeze_token(id) {
                Ok(view) => HttpResponse::json(200, &json!({ "token": view })),
                Err(err) => map_token_err(&err),
            }
        }
        ("POST", p) if p.starts_with("/api/tokens/") && p.ends_with("/revoke") => {
            let Some(id) = strip_segment(p, "/api/tokens/", "/revoke") else {
                return HttpResponse::error_json(404, "not found");
            };
            match app.core.revoke_token(id) {
                Ok((view, kicked)) => {
                    HttpResponse::json(200, &json!({ "token": view, "kicked": kicked }))
                }
                Err(err) => map_token_err(&err),
            }
        }
        ("GET", "/api/agent/config") => {
            let status = app.agent.status();
            HttpResponse::json(200, &build_agent_config_payload(&status))
        }
        ("POST", "/api/agent/prompt") => {
            let body: PromptBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            if body.text.trim().is_empty() {
                return HttpResponse::error_json(400, "prompt text must not be empty");
            }
            let model = body.model.and_then(|s| {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            });
            let reasoning = body.reasoning.and_then(|s| {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            });
            match app
                .agent
                .prompt(
                    body.text,
                    body.backend,
                    model,
                    reasoning,
                    identity.principal.clone(),
                )
                .await
            {
                Ok(()) => HttpResponse::json(202, &json!({ "accepted": true })),
                Err(err) => {
                    let msg = format!("{err:#}");
                    let status = if msg.to_ascii_lowercase().contains("busy")
                        || msg.to_ascii_lowercase().contains("already running")
                    {
                        409
                    } else {
                        500
                    };
                    HttpResponse::error_json(status, &msg)
                }
            }
        }
        ("POST", "/api/agent/cancel") => match app.agent.cancel().await {
            Ok(cancelled) => HttpResponse::json(200, &json!({ "cancelled": cancelled })),
            Err(err) => HttpResponse::error_json(500, &format!("{err:#}")),
        },
        ("POST", "/api/agent/reset") => match app.agent.reset().await {
            Ok(()) => HttpResponse::json(200, &json!({ "ok": true })),
            Err(err) => HttpResponse::error_json(500, &format!("{err:#}")),
        },
        ("POST", "/api/agent/approve") => {
            let body: ApproveBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            match app
                .agent
                .approve(&body.req_id, body.allow, &identity.principal)
            {
                ApproveOutcome::Resolved => HttpResponse::json(200, &json!({ "resolved": true })),
                ApproveOutcome::Unknown => HttpResponse::json(200, &json!({ "resolved": false })),
                ApproveOutcome::Forbidden { required } => HttpResponse::error_json(
                    403,
                    &format!("insufficient role: this approval requires {required}"),
                ),
            }
        }
        ("GET", "/api/approvals") => HttpResponse::json(
            200,
            &json!({ "approvals": app.core.fleet.list_approvals() }),
        ),
        ("POST", p) if p.starts_with("/api/approvals/") => {
            let Some(id) = p
                .strip_prefix("/api/approvals/")
                .filter(|id| !id.is_empty() && !id.contains('/'))
            else {
                return HttpResponse::error_json(404, "not found");
            };
            #[derive(Deserialize)]
            struct ApprovalDecisionBody {
                allow: bool,
            }
            let body: ApprovalDecisionBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
            };
            let authority = if identity.principal.level >= AdminLevel::Admin {
                ApprovalAuthority::AdminFull
            } else {
                ApprovalAuthority::AdminOperator
            };
            match app
                .core
                .fleet
                .resolve_approval(id, body.allow, authority, actor.clone())
            {
                Ok(true) => HttpResponse::json(200, &json!({ "resolved": true })),
                Ok(false) => HttpResponse::error_json(404, "approval not found"),
                Err((code, msg)) if code == ERR_DENIED => HttpResponse::error_json(403, &msg),
                Err((_, msg)) => HttpResponse::error_json(400, &msg),
            }
        }
        _ => HttpResponse::error_json(404, "not found"),
    }
}

/// `GET /api/workers`, limited to the caller's group scope.
fn visible_workers(
    app: &AdminAppState,
    identity: &AdminIdentity,
) -> Vec<crate::fleet::inventory::WorkerInventoryView> {
    let mut workers = app.core.list_workers();
    if let Some(allowed) = rmm_api::allowed_workers(app, identity, AdminLevel::Viewer) {
        workers.retain(|w| allowed.contains(&w.id));
    }
    workers
}

fn map_runbook_err(err: RunbookError) -> HttpResponse {
    match err {
        RunbookError::Invalid(msg) => HttpResponse::error_json(400, &msg),
        RunbookError::NotFound(msg) => HttpResponse::error_json(404, &msg),
        RunbookError::Io(msg) => HttpResponse::error_json(500, &msg),
    }
}

fn serve_admin_html(host: &str) -> HttpResponse {
    let nonce = match random_hex_secure(16) {
        Ok(n) => n,
        Err(err) => return HttpResponse::error_json(500, &format!("nonce error: {err:#}")),
    };
    let html = ADMIN_HTML.replace("__CSP_NONCE__", &nonce);
    let csp = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; img-src 'self' data:; connect-src 'self' ws://{host} wss://{host}; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    HttpResponse::html(200, html).header("Content-Security-Policy", csp)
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

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TunnelBody {
    worker: String,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    record: bool,
}

fn parse_tunnel_body(req: &HttpRequest) -> Result<TunnelBody, HttpResponse> {
    let body: TunnelBody = serde_json::from_slice(&req.body)
        .map_err(|_| HttpResponse::error_json(400, "invalid JSON body (worker, port)"))?;
    if validate_worker_id(&body.worker).is_err() || body.port == Some(0) {
        return Err(HttpResponse::error_json(400, "invalid worker or port"));
    }
    Ok(body)
}

/// The Origin the WebSocket upgrade must present: the caller's, else the panel's own.
fn ticket_origin(app: &AdminAppState, req: &HttpRequest) -> String {
    req.header("origin").map_or_else(
        || format!("{}://{}", app.scheme, req.header("host").unwrap_or("")),
        |o| o.trim().to_string(),
    )
}

fn issue_tunnel_ticket(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    identity: &AdminIdentity,
    worker_id: String,
    port: u16,
    target: TicketTarget,
) -> Result<String, HttpResponse> {
    let grant = TunnelGrant {
        principal: identity.principal.clone(),
        session_sid: match &identity.kind {
            AuthKind::Cookie { sid, .. } => Some(sid.clone()),
            AuthKind::Bearer => None,
        },
        peer_ip: peer.ip(),
        worker_id,
        port,
        origin: ticket_origin(app, req),
        target,
    };
    app.tunnel_tickets.issue(grant).map_err(|err| match err {
        TicketIssueError::CapacityReached => {
            HttpResponse::error_json(429, "too many outstanding tunnel tickets")
        }
        TicketIssueError::RandomFailed(msg) => HttpResponse::error_json(500, &msg),
    })
}

/// `POST /api/tunnels`: opens the tunnel now; it closes unless attached within the ticket TTL.
async fn handle_tunnel_create(
    app: &Arc<AdminAppState>,
    req: &HttpRequest,
    peer: SocketAddr,
    identity: &AdminIdentity,
    actor: &AuditActor,
) -> HttpResponse {
    let body = match parse_tunnel_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let Some(port) = body.port else {
        return HttpResponse::error_json(400, "missing port");
    };
    if is_desktop_port(port) && identity.principal.level < AdminLevel::Admin {
        return HttpResponse::error_json(403, "desktop ports require the admin role");
    }
    let Some(worker) = app.core.fleet.worker(&body.worker) else {
        return HttpResponse::error_json(404, "worker is not connected");
    };
    let request = TunnelRequest {
        port,
        actor: actor.clone(),
        record: false,
        ctl_conn: None,
    };
    let tunnel = match app.core.fleet.open_tunnel(&worker, request).await {
        Ok(t) => t,
        Err((code, msg)) => return HttpResponse::error_json(map_fleet_error(code), &msg),
    };
    let tunnel_id = tunnel.id.clone();
    let target = TicketTarget::Attach(Box::new(tunnel));
    let ticket = match issue_tunnel_ticket(app, req, peer, identity, body.worker, port, target) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let ttl = app.tunnel_tickets.ttl();
    let sweeper = Arc::clone(app);
    tokio::spawn(async move {
        tokio::time::sleep(ttl + Duration::from_millis(100)).await;
        sweeper.tunnel_tickets.expire();
    });
    HttpResponse::json(
        200,
        &json!({
            "tunnel_id": tunnel_id,
            "ticket": ticket,
            "expires_in": ttl.as_secs(),
            "ws_path": format!("/ws/tunnel?t={ticket}"),
        }),
    )
}

/// `POST /api/tunnels/{vnc,rdp}`: issues a ticket; the tunnel opens on WebSocket upgrade.
fn handle_screen_ticket(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    identity: &AdminIdentity,
    rdp: bool,
) -> HttpResponse {
    let body = match parse_tunnel_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if rdp && app.guacd_addr.is_none() {
        return HttpResponse::error_json(
            409,
            "browser RDP is disabled (start the server with --guacd-addr 127.0.0.1:4822)",
        );
    }
    if rdp && (body.record || body.port.is_some_and(|p| p != RDP_PORT)) {
        return HttpResponse::error_json(400, "RDP uses port 3389 and has no recording");
    }
    if body.record && app.core.fleet.cfg.token_store_path.is_none() {
        return HttpResponse::error_json(409, "recording needs a server --token-store");
    }
    if app.core.fleet.worker(&body.worker).is_none() {
        return HttpResponse::error_json(404, "worker is not connected");
    }
    let port = body.port.unwrap_or(if rdp { RDP_PORT } else { 5900 });
    let (target, path) = if rdp {
        (TicketTarget::Rdp, "/ws/rdp")
    } else {
        (
            TicketTarget::Vnc {
                record: body.record,
            },
            "/ws/tunnel",
        )
    };
    match issue_tunnel_ticket(app, req, peer, identity, body.worker, port, target) {
        Ok(ticket) => HttpResponse::json(
            200,
            &json!({
                "ticket": ticket,
                "expires_in": app.tunnel_tickets.ttl().as_secs(),
                "ws_path": format!("{path}?t={ticket}"),
            }),
        ),
        Err(resp) => resp,
    }
}

/// Access-log line for a ticketed WebSocket. Never includes the query string (it holds the ticket).
fn ws_access_line(req: &HttpRequest, peer: SocketAddr, outcome: &str) -> String {
    format!("[admin] {} {} from {peer}: {outcome}", req.method, req.path)
}

async fn reject_tunnel_ws<W: AsyncWrite + Unpin>(
    req: &HttpRequest,
    peer: SocketAddr,
    writer: &mut W,
    status: u16,
    reason: &str,
) {
    eprintln!(
        "{}",
        ws_access_line(req, peer, &format!("{status} {reason}"))
    );
    let _ = HttpResponse::error_json(status, reason)
        .write_to(writer)
        .await;
}

/// `GET /ws/tunnel?t=` (VNC / raw tunnel) and `GET /ws/rdp?t=` (guacd).
async fn handle_tunnel_ws<R, W>(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    reader: BufReader<R>,
    mut writer: W,
) where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send,
{
    let rdp = req.path == "/ws/rdp";
    let ws_key = match validate_ws_upgrade_headers(req) {
        Ok(k) => k,
        Err(msg) => return reject_tunnel_ws(req, peer, &mut writer, 400, msg).await,
    };
    let Some(origin) = req.header("origin") else {
        return reject_tunnel_ws(req, peer, &mut writer, 403, "missing Origin header").await;
    };
    let host = req.header("host").unwrap_or("");
    if !app.auth.check_origin(Some(origin), app.scheme, host) {
        return reject_tunnel_ws(req, peer, &mut writer, 403, "invalid Origin header").await;
    }
    let grant = query_param(req.query.as_deref(), "t")
        .and_then(|ticket| app.tunnel_tickets.redeem(&ticket, origin));
    let Some(grant) = grant else {
        return reject_tunnel_ws(req, peer, &mut writer, 403, "invalid or expired ticket").await;
    };
    let TunnelGrant {
        principal,
        session_sid,
        peer_ip,
        worker_id,
        port,
        target,
        ..
    } = grant;
    if peer_ip != peer.ip() || rdp != matches!(target, TicketTarget::Rdp) {
        return reject_tunnel_ws(req, peer, &mut writer, 403, "ticket does not match").await;
    }
    let min_level = if matches!(target, TicketTarget::Attach(_)) && !is_desktop_port(port) {
        AdminLevel::Operator
    } else {
        AdminLevel::Admin
    };
    let still_valid = || match &session_sid {
        Some(sid) => app
            .auth
            .session_principal(sid)
            .is_some_and(|p| p.token_id == principal.token_id && p.level >= min_level),
        None => app.auth.is_token_id_active(&principal.token_id) && principal.level >= min_level,
    };
    if !still_valid() {
        return reject_tunnel_ws(req, peer, &mut writer, 403, "credential expired or revoked")
            .await;
    }
    let Ok(_permit) = app.tunnel_limit.clone().try_acquire_owned() else {
        return reject_tunnel_ws(req, peer, &mut writer, 503, "too many tunnel sessions").await;
    };

    let role = if session_sid.is_some() {
        "admin_web"
    } else {
        "admin_bearer"
    };
    let actor = principal_actor(role, &principal, peer);
    let record = matches!(target, TicketTarget::Vnc { record: true });
    let mut tunnel = match target {
        TicketTarget::Attach(tunnel) => *tunnel,
        TicketTarget::Vnc { .. } | TicketTarget::Rdp => {
            let Some(worker) = app.core.fleet.worker(&worker_id) else {
                return reject_tunnel_ws(req, peer, &mut writer, 404, "worker is not connected")
                    .await;
            };
            let request = TunnelRequest {
                port,
                actor: actor.clone(),
                record,
                ctl_conn: None,
            };
            match app.core.fleet.open_tunnel(&worker, request).await {
                Ok(t) => t,
                Err((code, msg)) => {
                    let status = map_fleet_error(code);
                    return reject_tunnel_ws(req, peer, &mut writer, status, &msg).await;
                }
            }
        }
    };
    let recorder = if record {
        let started = app
            .core
            .fleet
            .cfg
            .token_store_path
            .as_deref()
            .map(default_recordings_dir_for)
            .map(|dir| TunnelRecorder::start(&dir, &tunnel.id));
        match started {
            Some(Ok(rec)) => Some(rec),
            _ => {
                return reject_tunnel_ws(req, peer, &mut writer, 503, "recording unavailable")
                    .await;
            }
        }
    } else {
        None
    };

    // Echo the subprotocol noVNC / guacamole-common-js ask for; browsers require it.
    let wanted = if rdp { "guacamole" } else { "binary" };
    let protocol = if req
        .headers_all("sec-websocket-protocol")
        .iter()
        .any(|v| v.split(',').any(|p| p.trim() == wanted))
    {
        format!("Sec-WebSocket-Protocol: {wanted}\r\n")
    } else {
        String::new()
    };
    let accept = compute_websocket_accept(&ws_key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n{protocol}\r\n"
    );
    if writer.write_all(handshake.as_bytes()).await.is_err() || writer.flush().await.is_err() {
        return;
    }
    eprintln!("{}", ws_access_line(req, peer, "101"));

    let io = tokio::io::join(reader, writer);
    let mut ws_cfg = WebSocketConfig::default();
    ws_cfg.max_message_size = Some(MAX_WS_FRAME_BYTES);
    ws_cfg.max_frame_size = Some(MAX_WS_FRAME_BYTES);
    let mut ws = WebSocketStream::from_raw_socket(io, WsRole::Server, Some(ws_cfg)).await;

    let tunnel_id = tunnel.id.clone();
    app.core.audit.ok(
        "tunnel.attach",
        actor,
        Some(worker_id),
        json!({ "tunnel_id": tunnel_id, "port": port, "rdp": rdp, "recording": record }),
    );
    let reason = match app.guacd_addr {
        Some(guacd) if rdp => run_rdp_session(&mut ws, tunnel, guacd, still_valid).await,
        _ => {
            let reason = relay_binary_ws(&mut ws, &mut tunnel, recorder, still_valid).await;
            tunnel.close(&reason);
            reason
        }
    };
    eprintln!(
        "{}",
        ws_access_line(req, peer, &format!("closed: {reason}"))
    );
    let _ = ws.close(None).await;
}

fn handle_shell_ticket(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    worker_id: &str,
    identity: &AdminIdentity,
) -> HttpResponse {
    if let Err(err) = validate_worker_id(worker_id) {
        return HttpResponse::error_json(400, &format!("invalid worker id: {err}"));
    }
    let body: ShellTicketBody = if req.body.iter().all(u8::is_ascii_whitespace) {
        ShellTicketBody::default()
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(b) => b,
            Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
        }
    };
    let mode = match (body.reattach, body.shadow) {
        (Some(_), Some(_)) => {
            return HttpResponse::error_json(400, "cannot specify both reattach and shadow");
        }
        (Some(id), None) => {
            if !is_valid_shell_id(&id) {
                return HttpResponse::error_json(400, "invalid shell id");
            }
            ShellTicketMode::Reattach(id)
        }
        (None, Some(id)) => {
            if !is_valid_shell_id(&id) {
                return HttpResponse::error_json(400, "invalid shell id");
            }
            ShellTicketMode::Shadow(id)
        }
        (None, None) => ShellTicketMode::Open,
    };
    let cols = clamp_shell_dim(body.cols.unwrap_or(DEFAULT_SHELL_COLS));
    let rows = clamp_shell_dim(body.rows.unwrap_or(DEFAULT_SHELL_ROWS));
    let record = match app.shell_recording() {
        ShellRecording::Off => false,
        ShellRecording::Required => true,
        ShellRecording::Optional => body.record.unwrap_or(true),
    };

    let Some(worker) = app.core.fleet.worker(worker_id) else {
        return HttpResponse::error_json(404, &format!("worker `{worker_id}` is not connected"));
    };
    if !worker.caps().shell_pty {
        return HttpResponse::error_json(
            409,
            "worker does not allow remote shells (--allow-remote-shell)",
        );
    }
    if let ShellTicketMode::Reattach(ref id) | ShellTicketMode::Shadow(ref id) = mode {
        if !worker.caps().shell_reattach {
            return HttpResponse::error_json(409, "worker does not support shell reattach");
        }
        if !app
            .core
            .fleet
            .list_shells(worker_id)
            .iter()
            .any(|s| s.shell_id == *id)
        {
            return HttpResponse::error_json(
                404,
                &format!("shell `{id}` not found on worker `{worker_id}`"),
            );
        }
    }

    let mode_str = match &mode {
        ShellTicketMode::Open => "open",
        ShellTicketMode::Reattach(_) => "reattach",
        ShellTicketMode::Shadow(_) => "shadow",
    };
    let session_sid = match &identity.kind {
        AuthKind::Cookie { sid, .. } => Some(sid.clone()),
        AuthKind::Bearer => None,
    };
    match app.shell_tickets.issue(
        worker_id,
        &identity.principal,
        session_sid,
        peer.ip(),
        cols,
        rows,
        record,
        mode,
    ) {
        Ok(ticket) => {
            let ws_path = format!("/api/workers/{worker_id}/shell?ticket={ticket}");
            HttpResponse::json(
                200,
                &json!({
                    "ticket": ticket,
                    "expires_in": app.shell_tickets.ttl_secs(),
                    "ws_path": ws_path,
                    "mode": mode_str,
                }),
            )
        }
        Err(TicketIssueError::CapacityReached) => {
            HttpResponse::error_json(429, "too many outstanding shell tickets; try again shortly")
        }
        Err(TicketIssueError::RandomFailed(msg)) => {
            HttpResponse::error_json(500, &format!("ticket generation failed: {msg}"))
        }
    }
}

enum ShellAuthContext {
    Bearer(AdminIdentity),
    Ticket(TicketGrant),
}

fn shell_auth_still_valid(auth: &AdminAuth, ctx: &ShellAuthContext) -> bool {
    match ctx {
        ShellAuthContext::Bearer(ident) => auth.identity_still_valid(ident),
        ShellAuthContext::Ticket(grant) => match &grant.session_sid {
            Some(sid) => auth.session_principal(sid).is_some_and(|p| {
                p.token_id == grant.principal_token_id && p.level >= AdminLevel::Admin
            }),
            None => {
                auth.is_token_id_active(&grant.principal_token_id)
                    && grant.principal_level >= AdminLevel::Admin
            }
        },
    }
}

fn shell_mode_open_action(mode: &ShellTicketMode) -> &'static str {
    match mode {
        ShellTicketMode::Open => "shell.open",
        ShellTicketMode::Reattach(_) => "shell.reattach",
        ShellTicketMode::Shadow(_) => "shell.shadow.open",
    }
}

#[allow(clippy::too_many_arguments)]
async fn reject_shell_open<W: AsyncWrite + Unpin>(
    app: &AdminAppState,
    writer: &mut W,
    action: &str,
    worker_id: &str,
    actor: AuditActor,
    status: u16,
    reason: &str,
    is_denial: bool,
) {
    let detail = json!({ "reason": reason, "status": status });
    if is_denial {
        app.core.audit.denied(
            action,
            actor,
            Some(worker_id.to_string()),
            detail,
            reason.to_string(),
        );
    } else {
        app.core.audit.error(
            action,
            actor,
            Some(worker_id.to_string()),
            detail,
            reason.to_string(),
        );
    }
    let _ = HttpResponse::error_json(status, reason)
        .write_to(writer)
        .await;
}

async fn handle_worker_shell<R, W>(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    worker_id: &str,
    reader: BufReader<R>,
    mut writer: W,
) where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send,
{
    if let Err(err) = validate_worker_id(worker_id) {
        let _ = HttpResponse::error_json(400, &format!("invalid worker id: {err}"))
            .write_to(&mut writer)
            .await;
        return;
    }

    let ws_key = match validate_ws_upgrade_headers(req) {
        Ok(k) => k,
        Err(msg) => {
            let _ = HttpResponse::error_json(400, msg)
                .write_to(&mut writer)
                .await;
            return;
        }
    };

    let (auth_ctx, actor, token_id, token_name, cols, rows, want_record, mode, auth_mode) =
        if extract_bearer_token(req).is_some() {
            let identity = match app.auth.authenticate_request(req, app.scheme, peer) {
                Ok(i) => i,
                Err(AuthFailure::Unauthorized(m)) => {
                    reject_shell_open(
                        app,
                        &mut writer,
                        "shell.open",
                        worker_id,
                        AuditActor::new("admin_bearer").peer(peer),
                        401,
                        m,
                        true,
                    )
                    .await;
                    return;
                }
                Err(AuthFailure::Forbidden(m)) => {
                    reject_shell_open(
                        app,
                        &mut writer,
                        "shell.open",
                        worker_id,
                        AuditActor::new("admin_bearer").peer(peer),
                        403,
                        m,
                        true,
                    )
                    .await;
                    return;
                }
                Err(AuthFailure::RateLimited) => {
                    reject_shell_open(
                        app,
                        &mut writer,
                        "shell.open",
                        worker_id,
                        AuditActor::new("admin_bearer").peer(peer),
                        429,
                        "too many attempts",
                        true,
                    )
                    .await;
                    return;
                }
            };
            let actor = admin_actor(&identity, peer);
            let in_scope = rmm_api::scope_gate(app, req, identity.clone())
                .is_ok_and(|i| i.principal.level >= AdminLevel::Admin);
            if identity.principal.level < AdminLevel::Admin || !in_scope {
                reject_shell_open(
                    app,
                    &mut writer,
                    "shell.open",
                    worker_id,
                    actor,
                    403,
                    "insufficient role: requires admin",
                    true,
                )
                .await;
                return;
            }
            let q_reattach = query_param(req.query.as_deref(), "reattach");
            let q_shadow = query_param(req.query.as_deref(), "shadow");
            let mode = match (q_reattach, q_shadow) {
                (Some(_), Some(_)) => {
                    reject_shell_open(
                        app,
                        &mut writer,
                        "shell.open",
                        worker_id,
                        actor,
                        400,
                        "cannot specify both reattach and shadow",
                        false,
                    )
                    .await;
                    return;
                }
                (Some(id), None) => {
                    if !is_valid_shell_id(&id) {
                        reject_shell_open(
                            app,
                            &mut writer,
                            "shell.reattach",
                            worker_id,
                            actor,
                            400,
                            "invalid shell id",
                            false,
                        )
                        .await;
                        return;
                    }
                    ShellTicketMode::Reattach(id)
                }
                (None, Some(id)) => {
                    if !is_valid_shell_id(&id) {
                        reject_shell_open(
                            app,
                            &mut writer,
                            "shell.shadow.open",
                            worker_id,
                            actor,
                            400,
                            "invalid shell id",
                            false,
                        )
                        .await;
                        return;
                    }
                    ShellTicketMode::Shadow(id)
                }
                (None, None) => ShellTicketMode::Open,
            };
            let cols = query_param(req.query.as_deref(), "cols")
                .and_then(|v| v.parse::<u16>().ok())
                .map(clamp_shell_dim)
                .unwrap_or(DEFAULT_SHELL_COLS);
            let rows = query_param(req.query.as_deref(), "rows")
                .and_then(|v| v.parse::<u16>().ok())
                .map(clamp_shell_dim)
                .unwrap_or(DEFAULT_SHELL_ROWS);
            let want_record = match app.shell_recording() {
                ShellRecording::Off => false,
                ShellRecording::Required => true,
                ShellRecording::Optional => query_param(req.query.as_deref(), "record")
                    .map(|v| !matches!(v.as_str(), "false" | "0" | "no"))
                    .unwrap_or(true),
            };
            let tid = identity.principal.token_id.clone();
            let tname = identity.principal.token_name.clone();
            (
                ShellAuthContext::Bearer(identity),
                actor,
                tid,
                tname,
                cols,
                rows,
                want_record,
                mode,
                "bearer",
            )
        } else {
            let anon_actor = AuditActor::new("admin_web").peer(peer);
            let Some(ticket) =
                query_param(req.query.as_deref(), "ticket").filter(|t| !t.is_empty())
            else {
                reject_shell_open(
                    app,
                    &mut writer,
                    "shell.open",
                    worker_id,
                    anon_actor,
                    401,
                    "authentication required: missing shell ticket",
                    true,
                )
                .await;
                return;
            };

            let host = req.header("host").unwrap_or("");
            let Some(origin) = req.header("origin") else {
                reject_shell_open(
                    app,
                    &mut writer,
                    "shell.open",
                    worker_id,
                    anon_actor,
                    403,
                    "missing Origin header",
                    true,
                )
                .await;
                return;
            };
            if !app.auth.check_origin(Some(origin), app.scheme, host) {
                reject_shell_open(
                    app,
                    &mut writer,
                    "shell.open",
                    worker_id,
                    anon_actor,
                    403,
                    "invalid Origin header",
                    true,
                )
                .await;
                return;
            }

            let Some(grant) = app.shell_tickets.redeem(&ticket, worker_id) else {
                reject_shell_open(
                    app,
                    &mut writer,
                    "shell.open",
                    worker_id,
                    anon_actor,
                    403,
                    "invalid or expired shell ticket",
                    true,
                )
                .await;
                return;
            };

            let open_action = shell_mode_open_action(&grant.mode);
            if grant.peer_ip != peer.ip() {
                reject_shell_open(
                    app,
                    &mut writer,
                    open_action,
                    worker_id,
                    anon_actor,
                    403,
                    "shell ticket was issued to a different client address",
                    true,
                )
                .await;
                return;
            }

            let principal = AdminPrincipal {
                level: grant.principal_level,
                token_id: grant.principal_token_id.clone(),
                token_name: grant.principal_token_name.clone(),
            };
            let role = if grant.session_sid.is_some() {
                "admin_web"
            } else {
                "admin_bearer"
            };
            let actor = principal_actor(role, &principal, peer);
            let ctx = ShellAuthContext::Ticket(grant.clone());
            if !shell_auth_still_valid(&app.auth, &ctx) {
                reject_shell_open(
                    app,
                    &mut writer,
                    open_action,
                    worker_id,
                    actor,
                    403,
                    "credential expired or revoked",
                    true,
                )
                .await;
                return;
            }
            let cols = grant.cols;
            let rows = grant.rows;
            let want_record = match app.shell_recording() {
                ShellRecording::Off => false,
                ShellRecording::Required => true,
                ShellRecording::Optional => grant.record,
            };
            let mode = grant.mode;
            let tid = grant.principal_token_id;
            let tname = grant.principal_token_name;
            (
                ctx,
                actor,
                tid,
                tname,
                cols,
                rows,
                want_record,
                mode,
                "ticket",
            )
        };

    let open_action = shell_mode_open_action(&mode);
    let Ok(_shell_permit) = app.shell_limit.clone().try_acquire_owned() else {
        reject_shell_open(
            app,
            &mut writer,
            open_action,
            worker_id,
            actor,
            503,
            "maximum concurrent admin shells reached",
            false,
        )
        .await;
        return;
    };

    let Some(worker) = app.core.fleet.worker(worker_id) else {
        reject_shell_open(
            app,
            &mut writer,
            open_action,
            worker_id,
            actor,
            404,
            &format!("worker `{worker_id}` is not connected"),
            false,
        )
        .await;
        return;
    };

    match mode {
        ShellTicketMode::Open => {
            let shell = match app
                .core
                .fleet
                .open_shell(&worker, cols, rows, &token_id, &token_name)
                .await
            {
                Ok(s) => s,
                Err((code, msg)) => {
                    let status = map_fleet_error(code);
                    reject_shell_open(
                        app,
                        &mut writer,
                        "shell.open",
                        worker_id,
                        actor,
                        status,
                        &msg,
                        status == 403,
                    )
                    .await;
                    return;
                }
            };
            run_primary_shell_ws(
                app,
                worker_id,
                shell,
                false,
                auth_ctx,
                actor,
                cols,
                rows,
                want_record,
                auth_mode,
                ws_key,
                reader,
                writer,
            )
            .await;
        }
        ShellTicketMode::Reattach(id) => {
            if !worker.caps().shell_reattach {
                reject_shell_open(
                    app,
                    &mut writer,
                    "shell.reattach",
                    worker_id,
                    actor,
                    409,
                    "worker does not support shell reattach",
                    false,
                )
                .await;
                return;
            }
            let shell = match app
                .core
                .fleet
                .attach_shell(&worker, &id, &token_id, cols, rows)
                .await
            {
                Ok(s) => s,
                Err((code, msg)) => {
                    let status = map_fleet_error(code);
                    reject_shell_open(
                        app,
                        &mut writer,
                        "shell.reattach",
                        worker_id,
                        actor,
                        status,
                        &msg,
                        status == 403,
                    )
                    .await;
                    return;
                }
            };
            run_primary_shell_ws(
                app,
                worker_id,
                shell,
                true,
                auth_ctx,
                actor,
                cols,
                rows,
                want_record,
                auth_mode,
                ws_key,
                reader,
                writer,
            )
            .await;
        }
        ShellTicketMode::Shadow(id) => {
            if !worker.caps().shell_reattach {
                reject_shell_open(
                    app,
                    &mut writer,
                    "shell.shadow.open",
                    worker_id,
                    actor,
                    409,
                    "worker does not support shell reattach",
                    false,
                )
                .await;
                return;
            }
            let (viewer_id, viewer_rx) = match app.core.fleet.shadow_shell(worker_id, &id) {
                Ok(v) => v,
                Err((code, msg)) => {
                    let status = map_fleet_error(code);
                    reject_shell_open(
                        app,
                        &mut writer,
                        "shell.shadow.open",
                        worker_id,
                        actor,
                        status,
                        &msg,
                        status == 403,
                    )
                    .await;
                    return;
                }
            };
            run_shadow_shell_ws(
                app, worker_id, id, viewer_id, viewer_rx, auth_ctx, actor, auth_mode, ws_key,
                reader, writer,
            )
            .await;
        }
    }
}

enum ShellWsEnd {
    Detached(String),
    Closed(String),
}

async fn detach_or_close_shell(app: &AdminAppState, shell_id: &str) -> bool {
    if app.core.fleet.detach_shell(shell_id) {
        true
    } else {
        app.core.fleet.close_shell(shell_id).await;
        false
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_primary_shell_ws<R, W>(
    app: &AdminAppState,
    worker_id: &str,
    mut shell: ShellHandle,
    is_reattach: bool,
    auth_ctx: ShellAuthContext,
    actor: AuditActor,
    cols: u16,
    rows: u16,
    want_record: bool,
    auth_mode: &str,
    ws_key: String,
    reader: BufReader<R>,
    mut writer: W,
) where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send,
{
    let open_action = if is_reattach {
        "shell.reattach"
    } else {
        "shell.open"
    };
    let actor_label = actor
        .token_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(actor.token_id.as_deref())
        .or(actor.role.as_deref())
        .unwrap_or("admin")
        .to_string();

    let mut recorder = if want_record {
        match app
            .recordings
            .start_recording(&shell.shell_id, worker_id, &actor_label, cols, rows)
        {
            Ok(handle) => Some(handle),
            Err(err) => {
                if app.shell_recording() == ShellRecording::Required {
                    if is_reattach {
                        let _ = detach_or_close_shell(app, &shell.shell_id).await;
                    } else {
                        app.core.fleet.close_shell(&shell.shell_id).await;
                    }
                    reject_shell_open(
                        app,
                        &mut writer,
                        open_action,
                        worker_id,
                        actor,
                        503,
                        &format!("shell recording required but unavailable: {err}"),
                        false,
                    )
                    .await;
                    return;
                }
                eprintln!(
                    "admin shell recording disabled for {} ({}): {err}",
                    shell.shell_id, worker_id
                );
                None
            }
        }
    } else {
        None
    };

    let accept = compute_websocket_accept(&ws_key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if writer.write_all(handshake.as_bytes()).await.is_err() || writer.flush().await.is_err() {
        if is_reattach {
            let _ = detach_or_close_shell(app, &shell.shell_id).await;
        } else {
            app.core.fleet.close_shell(&shell.shell_id).await;
        }
        if let Some(rec) = recorder.take() {
            let _ = rec.finish().await;
        }
        return;
    }

    let is_recording = recorder.is_some();
    let rec_id = recorder.as_ref().map(|r| r.id().to_string());

    app.core.audit.ok(
        open_action,
        actor.clone(),
        Some(worker_id.to_string()),
        json!({
            "worker": worker_id,
            "shell_id": shell.shell_id,
            "sandbox": shell.sandbox,
            "auth": auth_mode,
            "recording": is_recording,
            "recording_id": rec_id,
        }),
    );

    let io = tokio::io::join(reader, writer);
    let mut ws_cfg = WebSocketConfig::default();
    ws_cfg.max_message_size = Some(MAX_WS_FRAME_BYTES);
    ws_cfg.max_frame_size = Some(MAX_WS_FRAME_BYTES);
    let mut ws = WebSocketStream::from_raw_socket(io, WsRole::Server, Some(ws_cfg)).await;

    let started_at = Instant::now();
    let mut bytes_in: u64 = 0;
    let mut bytes_out: u64 = 0;

    let mut hello_obj = json!({
        "type": "hello",
        "shell_id": shell.shell_id,
        "sandbox": shell.sandbox,
        "worker": shell.worker_id,
        "recording": is_recording,
    });
    if is_reattach {
        hello_obj["reattached"] = json!(true);
    }
    let hello_msg = hello_obj.to_string();
    if ws.send(Message::Text(hello_msg.into())).await.is_err() {
        let detached = detach_or_close_shell(app, &shell.shell_id).await;
        if let Some(rec) = recorder.take() {
            let _ = rec.finish().await;
        }
        let (end_action, reason) = if detached {
            ("shell.detach", "detached")
        } else {
            ("shell.close", "hello_send_failed")
        };
        app.core.audit.ok(
            end_action,
            actor,
            Some(worker_id.to_string()),
            json!({
                "worker": worker_id,
                "shell_id": shell.shell_id,
                "duration_ms": started_at.elapsed().as_millis() as u64,
                "bytes_in": bytes_in,
                "bytes_out": bytes_out,
                "reason": reason,
                "recording": is_recording,
                "recording_id": rec_id,
            }),
        );
        return;
    }

    let mut auth_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + SHELL_REVALIDATE_INTERVAL,
        SHELL_REVALIDATE_INTERVAL,
    );
    auth_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut fleet_rx = app.core.subscribe_events();

    let (end, should_close_ws): (ShellWsEnd, bool) = loop {
        tokio::select! {
            ev = shell.events.recv() => {
                match ev {
                    Some(ShellEvent::Output(data)) => {
                        let len = data.len() as u64;
                        if let Some(ref rec) = recorder {
                            rec.record_output(&data);
                        }
                        if ws.send(Message::Binary(data.into())).await.is_err() {
                            let end = if detach_or_close_shell(app, &shell.shell_id).await {
                                ShellWsEnd::Detached("detached".to_string())
                            } else {
                                ShellWsEnd::Closed("socket_error".to_string())
                            };
                            break (end, false);
                        }
                        bytes_out = bytes_out.saturating_add(len);
                        let _ = app.core.fleet.shell_ack(&shell.shell_id, len).await;
                    }
                    Some(ShellEvent::Exit { code, reason }) => {
                        let exit_msg = json!({
                            "type": "exit",
                            "code": code,
                            "reason": reason,
                        })
                        .to_string();
                        let _ = ws.send(Message::Text(exit_msg.into())).await;
                        app.core.fleet.close_shell(&shell.shell_id).await;
                        break (ShellWsEnd::Closed(reason), true);
                    }
                    None => {
                        app.core.fleet.close_shell(&shell.shell_id).await;
                        break (ShellWsEnd::Closed("worker_disconnected".to_string()), true);
                    }
                }
            }
            ws_msg = ws.next() => {
                match ws_msg {
                    Some(Ok(Message::Binary(data))) => {
                        bytes_in = bytes_in.saturating_add(data.len() as u64);
                        if let Some(ref rec) = recorder {
                            rec.record_input(&data);
                        }
                        let _ = app.core.fleet.shell_input(&shell.shell_id, &data).await;
                    }
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                            match val.get("type").and_then(Value::as_str) {
                                Some("resize") => {
                                    if let (Some(c), Some(r)) = (
                                        val.get("cols").and_then(Value::as_u64),
                                        val.get("rows").and_then(Value::as_u64),
                                    ) {
                                        let cols = clamp_shell_dim_u64(c);
                                        let rows = clamp_shell_dim_u64(r);
                                        if let Some(ref rec) = recorder {
                                            rec.record_resize(cols, rows);
                                        }
                                        let _ = app.core.fleet.shell_resize(&shell.shell_id, cols, rows).await;
                                    }
                                }
                                Some("detach") => {
                                    let end = if detach_or_close_shell(app, &shell.shell_id).await {
                                        ShellWsEnd::Detached("detached".to_string())
                                    } else {
                                        ShellWsEnd::Closed("client_close".to_string())
                                    };
                                    break (end, true);
                                }
                                Some("close") => {
                                    app.core.fleet.close_shell(&shell.shell_id).await;
                                    break (ShellWsEnd::Closed("client_close".to_string()), true);
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) => {
                        let end = if detach_or_close_shell(app, &shell.shell_id).await {
                            ShellWsEnd::Detached("detached".to_string())
                        } else {
                            ShellWsEnd::Closed("client_close".to_string())
                        };
                        break (end, false);
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                    Some(Err(_)) => {
                        let end = if detach_or_close_shell(app, &shell.shell_id).await {
                            ShellWsEnd::Detached("detached".to_string())
                        } else {
                            ShellWsEnd::Closed("socket_error".to_string())
                        };
                        break (end, false);
                    }
                    None => {
                        let end = if detach_or_close_shell(app, &shell.shell_id).await {
                            ShellWsEnd::Detached("detached".to_string())
                        } else {
                            ShellWsEnd::Closed("client_eof".to_string())
                        };
                        break (end, false);
                    }
                }
            }
            fleet_ev = fleet_rx.recv() => {
                let should_check = matches!(
                    fleet_ev,
                    Ok(ConnEvent::TokenChanged { .. })
                        | Err(broadcast::error::RecvError::Lagged(_))
                );
                if should_check && !shell_auth_still_valid(&app.auth, &auth_ctx) {
                    let exit_msg = json!({
                        "type": "exit",
                        "reason": "credential revoked",
                    })
                    .to_string();
                    let _ = ws.send(Message::Text(exit_msg.into())).await;
                    app.core.fleet.close_shell(&shell.shell_id).await;
                    break (ShellWsEnd::Closed("credential revoked".to_string()), true);
                }
            }
            _ = auth_tick.tick() => {
                if !shell_auth_still_valid(&app.auth, &auth_ctx) {
                    let exit_msg = json!({
                        "type": "exit",
                        "reason": "credential revoked",
                    })
                    .to_string();
                    let _ = ws.send(Message::Text(exit_msg.into())).await;
                    app.core.fleet.close_shell(&shell.shell_id).await;
                    break (ShellWsEnd::Closed("credential revoked".to_string()), true);
                }
            }
        }
    };

    if let Some(rec) = recorder.take() {
        let _ = rec.finish().await;
    }

    let (end_action, end_reason) = match end {
        ShellWsEnd::Detached(r) => ("shell.detach", r),
        ShellWsEnd::Closed(r) => ("shell.close", r),
    };
    app.core.audit.ok(
        end_action,
        actor,
        Some(worker_id.to_string()),
        json!({
            "worker": worker_id,
            "shell_id": shell.shell_id,
            "duration_ms": started_at.elapsed().as_millis() as u64,
            "bytes_in": bytes_in,
            "bytes_out": bytes_out,
            "reason": end_reason,
            "recording": is_recording,
            "recording_id": rec_id,
        }),
    );

    if should_close_ws {
        let _ = ws.close(None).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_shadow_shell_ws<R, W>(
    app: &AdminAppState,
    worker_id: &str,
    shell_id: String,
    viewer_id: u64,
    mut viewer_rx: tokio::sync::mpsc::Receiver<ShellEvent>,
    auth_ctx: ShellAuthContext,
    actor: AuditActor,
    auth_mode: &str,
    ws_key: String,
    reader: BufReader<R>,
    mut writer: W,
) where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send,
{
    let accept = compute_websocket_accept(&ws_key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if writer.write_all(handshake.as_bytes()).await.is_err() || writer.flush().await.is_err() {
        app.core.fleet.remove_shell_viewer(&shell_id, viewer_id);
        return;
    }

    app.core.audit.ok(
        "shell.shadow.open",
        actor.clone(),
        Some(worker_id.to_string()),
        json!({
            "worker": worker_id,
            "shell_id": shell_id,
            "auth": auth_mode,
        }),
    );

    let io = tokio::io::join(reader, writer);
    let mut ws_cfg = WebSocketConfig::default();
    ws_cfg.max_message_size = Some(MAX_WS_FRAME_BYTES);
    ws_cfg.max_frame_size = Some(MAX_WS_FRAME_BYTES);
    let mut ws = WebSocketStream::from_raw_socket(io, WsRole::Server, Some(ws_cfg)).await;

    let started_at = Instant::now();
    let mut bytes_out: u64 = 0;

    let hello_msg = json!({
        "type": "hello",
        "shell_id": shell_id,
        "worker": worker_id,
        "shadow": true,
        "read_only": true,
    })
    .to_string();
    if ws.send(Message::Text(hello_msg.into())).await.is_err() {
        app.core.fleet.remove_shell_viewer(&shell_id, viewer_id);
        app.core.audit.ok(
            "shell.shadow.close",
            actor,
            Some(worker_id.to_string()),
            json!({
                "worker": worker_id,
                "shell_id": shell_id,
                "duration_ms": started_at.elapsed().as_millis() as u64,
                "bytes_out": bytes_out,
                "reason": "hello_send_failed",
            }),
        );
        return;
    }

    let mut auth_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + SHELL_REVALIDATE_INTERVAL,
        SHELL_REVALIDATE_INTERVAL,
    );
    auth_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut fleet_rx = app.core.subscribe_events();

    let (close_reason, should_close_ws): (String, bool) = loop {
        tokio::select! {
            ev = viewer_rx.recv() => {
                match ev {
                    Some(ShellEvent::Output(data)) => {
                        let len = data.len() as u64;
                        if ws.send(Message::Binary(data.into())).await.is_err() {
                            break ("socket_error".to_string(), false);
                        }
                        bytes_out = bytes_out.saturating_add(len);
                    }
                    Some(ShellEvent::Exit { code, reason }) => {
                        let exit_msg = json!({
                            "type": "exit",
                            "code": code,
                            "reason": reason,
                        })
                        .to_string();
                        let _ = ws.send(Message::Text(exit_msg.into())).await;
                        break (reason, true);
                    }
                    None => {
                        let exit_msg = json!({
                            "type": "exit",
                            "reason": "shell closed",
                        })
                        .to_string();
                        let _ = ws.send(Message::Text(exit_msg.into())).await;
                        break ("shell_closed".to_string(), true);
                    }
                }
            }
            ws_msg = ws.next() => {
                match ws_msg {
                    Some(Ok(Message::Binary(_))) => {}
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(val) = serde_json::from_str::<Value>(&txt)
                            && val.get("type").and_then(Value::as_str) == Some("close")
                        {
                            break ("client_close".to_string(), true);
                        }
                    }
                    Some(Ok(Message::Close(_))) => {
                        break ("client_close".to_string(), false);
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                    Some(Err(_)) => {
                        break ("socket_error".to_string(), false);
                    }
                    None => {
                        break ("client_eof".to_string(), false);
                    }
                }
            }
            fleet_ev = fleet_rx.recv() => {
                let should_check = matches!(
                    fleet_ev,
                    Ok(ConnEvent::TokenChanged { .. })
                        | Err(broadcast::error::RecvError::Lagged(_))
                );
                if should_check && !shell_auth_still_valid(&app.auth, &auth_ctx) {
                    let exit_msg = json!({
                        "type": "exit",
                        "reason": "credential revoked",
                    })
                    .to_string();
                    let _ = ws.send(Message::Text(exit_msg.into())).await;
                    break ("credential revoked".to_string(), true);
                }
            }
            _ = auth_tick.tick() => {
                if !shell_auth_still_valid(&app.auth, &auth_ctx) {
                    let exit_msg = json!({
                        "type": "exit",
                        "reason": "credential revoked",
                    })
                    .to_string();
                    let _ = ws.send(Message::Text(exit_msg.into())).await;
                    break ("credential revoked".to_string(), true);
                }
            }
        }
    };

    app.core.fleet.remove_shell_viewer(&shell_id, viewer_id);

    app.core.audit.ok(
        "shell.shadow.close",
        actor,
        Some(worker_id.to_string()),
        json!({
            "worker": worker_id,
            "shell_id": shell_id,
            "duration_ms": started_at.elapsed().as_millis() as u64,
            "bytes_out": bytes_out,
            "reason": close_reason,
        }),
    );

    if should_close_ws {
        let _ = ws.close(None).await;
    }
}

fn handle_recordings_list(app: &AdminAppState, req: &HttpRequest) -> HttpResponse {
    let worker = query_param(req.query.as_deref(), "worker");
    let limit = query_param(req.query.as_deref(), "limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(100);
    let recordings = app.recordings.list(worker.as_deref(), limit);
    HttpResponse::json(200, &json!({ "recordings": recordings }))
}

fn handle_recording_download(app: &AdminAppState, path: &str, actor: &AuditActor) -> HttpResponse {
    let Some(raw_id) = path.strip_prefix("/api/recordings/") else {
        return HttpResponse::error_json(404, "not found");
    };
    if raw_id.is_empty() {
        return HttpResponse::error_json(404, "not found");
    }
    let decoded = percent_decode(raw_id);
    if raw_id.contains('/') || decoded != raw_id || !is_safe_recording_id(&decoded) {
        let resp = HttpResponse::error_json(400, "invalid recording id");
        app.core.audit.error(
            "recording.download",
            actor.clone(),
            None,
            json!({ "status": 400 }),
            "invalid recording id".to_string(),
        );
        return resp;
    }
    match app.recordings.read_cast(&decoded) {
        Some(bytes) => {
            app.core.audit.ok(
                "recording.download",
                actor.clone(),
                Some(decoded.clone()),
                json!({ "id": decoded, "bytes": bytes.len(), "status": 200 }),
            );
            HttpResponse::new(200)
                .header("Content-Type", "application/x-asciicast")
                .header(
                    "Content-Disposition",
                    format!("attachment; filename=\"{decoded}.cast\""),
                )
                .header("X-Content-Type-Options", "nosniff")
                .body(bytes)
        }
        None => {
            app.core.audit.error(
                "recording.download",
                actor.clone(),
                Some(decoded.clone()),
                json!({ "status": 404 }),
                format!("recording `{decoded}` not found"),
            );
            HttpResponse::error_json(404, &format!("recording `{decoded}` not found"))
        }
    }
}

fn handle_login(app: &AdminAppState, req: &HttpRequest, peer: SocketAddr) -> HttpResponse {
    let host = req.header("host").unwrap_or("");
    if !app
        .auth
        .check_origin(req.header("origin"), app.scheme, host)
    {
        return HttpResponse::error_json(403, "invalid Origin header");
    }

    let body: LoginBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
    };

    let actor = AuditActor::new("admin_web").peer(peer);
    match app.auth.login(peer, &body.token) {
        Ok((sid, csrf, principal)) => {
            app.core.audit.ok(
                "admin.login",
                principal_actor("admin_web", &principal, peer),
                None,
                json!({}),
            );
            let cookie = build_session_cookie(&sid, app.tls_enabled);
            HttpResponse::json(
                200,
                &json!({
                    "ok": true,
                    "csrf": csrf,
                    "level": principal.level,
                    "shell_recording": app.shell_recording().as_str(),
                }),
            )
            .header("Set-Cookie", cookie)
        }
        Err(LoginError::RateLimited) => {
            app.core.audit.denied_coalesced(
                "admin.login",
                actor,
                peer.ip(),
                json!({ "reason": "rate_limited" }),
                "rate limited".to_string(),
            );
            HttpResponse::error_json(429, "too many failed login attempts; wait 60s")
        }
        Err(LoginError::InvalidToken) => {
            app.core.audit.denied_coalesced(
                "admin.login",
                actor,
                peer.ip(),
                json!({ "reason": "invalid_token" }),
                "invalid admin token".to_string(),
            );
            HttpResponse::error_json(401, "invalid admin token")
        }
    }
}

/// Authenticates an SSE request and enforces the RBAC table (streams need `viewer`).
fn authorize_sse(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
) -> Result<AdminIdentity, HttpResponse> {
    let identity = match app.auth.authenticate_request(req, app.scheme, peer) {
        Ok(i) => i,
        Err(AuthFailure::Unauthorized(m)) => return Err(HttpResponse::error_json(401, m)),
        Err(AuthFailure::Forbidden(m)) => return Err(HttpResponse::error_json(403, m)),
        Err(AuthFailure::RateLimited) => {
            return Err(HttpResponse::error_json(429, "too many attempts"));
        }
    };
    let needed = required_level(&req.method, &req.path);
    if identity.principal.level < needed {
        return Err(HttpResponse::error_json(
            403,
            &format!("insufficient role: requires {needed}"),
        ));
    }
    rmm_api::scope_gate(app, req, identity)
}

async fn handle_fleet_sse<W: AsyncWrite + Unpin>(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    writer: &mut W,
) {
    let identity = match authorize_sse(app, req, peer) {
        Ok(i) => i,
        Err(resp) => {
            let _ = resp.write_to(writer).await;
            return;
        }
    };

    if write_sse_headers(writer).await.is_err() {
        return;
    }

    let mut rx = app.core.subscribe_events();
    let start = tokio::time::Instant::now() + SSE_KEEPALIVE_INTERVAL;
    let mut ping_tick = tokio::time::interval_at(start, SSE_KEEPALIVE_INTERVAL);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut auth_tick = tokio::time::interval(SSE_REVALIDATE_INTERVAL);
    auth_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(ev) => {
                        if matches!(ev, ConnEvent::TokenChanged { .. })
                            && !app.auth.identity_still_valid_without_touch(&identity)
                        {
                            break;
                        }
                        let event_name = match &ev {
                            ConnEvent::Connected(_) | ConnEvent::Disconnected { .. } => "conn",
                            ConnEvent::TokenChanged { .. } => "token",
                        };
                        let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_string());
                        let frame = format_sse_event(None, Some(event_name), &data);
                        if writer.write_all(frame.as_bytes()).await.is_err() {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_))
                    | Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = auth_tick.tick() => {
                if !app.auth.identity_still_valid_without_touch(&identity) {
                    break;
                }
            }
            _ = ping_tick.tick() => {
                if !app.auth.identity_still_valid_without_touch(&identity) {
                    break;
                }
                if writer.write_all(b": ping\n\n").await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
        }
    }
}

async fn handle_agent_sse<W: AsyncWrite + Unpin>(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    writer: &mut W,
) {
    let identity = match authorize_sse(app, req, peer) {
        Ok(i) => i,
        Err(resp) => {
            let _ = resp.write_to(writer).await;
            return;
        }
    };

    let last_event_id = req
        .header("last-event-id")
        .and_then(|s| s.trim().parse::<u64>().ok());
    let (backlog, mut rx) = app
        .agent
        .subscribe_for(identity.principal.level, last_event_id);

    if write_sse_headers(writer).await.is_err() {
        return;
    }

    for ev in &backlog {
        if write_agent_sse_event(writer, ev, identity.principal.level)
            .await
            .is_err()
        {
            return;
        }
    }
    if !backlog.is_empty() && writer.flush().await.is_err() {
        return;
    }

    let start = tokio::time::Instant::now() + SSE_KEEPALIVE_INTERVAL;
    let mut ping_tick = tokio::time::interval_at(start, SSE_KEEPALIVE_INTERVAL);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut auth_tick = tokio::time::interval(SSE_REVALIDATE_INTERVAL);
    auth_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut fleet_rx = app.core.subscribe_events();

    loop {
        tokio::select! {
            fleet_ev = fleet_rx.recv() => {
                match fleet_ev {
                    Ok(ConnEvent::TokenChanged { .. })
                    | Err(broadcast::error::RecvError::Lagged(_)) => {
                        if !app.auth.identity_still_valid_without_touch(&identity) {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = auth_tick.tick() => {
                if !app.auth.identity_still_valid_without_touch(&identity) {
                    break;
                }
            }
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(ev) => {
                        if write_agent_sse_event(writer, &ev, identity.principal.level)
                            .await
                            .is_err()
                        {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_))
                    | Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ping_tick.tick() => {
                if !app.auth.identity_still_valid_without_touch(&identity) {
                    break;
                }
                if writer.write_all(b": ping\n\n").await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
        }
    }
}

async fn write_agent_sse_event<W: AsyncWrite + Unpin>(
    writer: &mut W,
    ev: &AdminAgentEvent,
    level: AdminLevel,
) -> std::io::Result<()> {
    let mut payload = ev.payload.clone();
    // G1: the plaintext token secret is admin-only.
    if level < AdminLevel::Admin
        && payload.get("kind").and_then(Value::as_str) == Some("token_secret")
        && let Some(obj) = payload.as_object_mut()
    {
        obj.remove("secret");
        obj.insert("redacted".to_string(), Value::Bool(true));
    }
    // G9: Viewer connections must not see command text / output summaries / approval args.
    // Blocklist covers the keys used across AdminAgentEvent payload variants (neon
    // review): streaming deltas, errors, prompts, tool arguments/titles and messages all
    // can carry worker/agent content.
    if level == AdminLevel::Viewer
        && let Some(obj) = payload.as_object_mut()
    {
        for key in [
            "summary",
            "args",
            "output",
            "text",
            "title",
            "error",
            "delta",
            "prompt",
            "arguments",
            "message",
            "detail",
            "reason",
            "command",
        ] {
            if obj.contains_key(key) {
                obj.insert(key.to_string(), Value::String(REDACTED_MARKER.to_string()));
            }
        }
    }
    let redacted_ev = AdminAgentEvent {
        id: ev.id,
        ts_ms: ev.ts_ms,
        turn: ev.turn,
        payload,
    };
    let data = serde_json::to_string(&redacted_ev).unwrap_or_else(|_| "{}".to_string());
    let frame = format_sse_event(Some(ev.id), None, &data);
    writer.write_all(frame.as_bytes()).await
}

fn parse_worker_last_event_id(s: &str) -> Option<(u64, u64)> {
    let (epoch, seq) = s.trim().split_once(':')?;
    Some((epoch.parse::<u64>().ok()?, seq.parse::<u64>().ok()?))
}

async fn handle_worker_sse<W: AsyncWrite + Unpin>(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    worker_id: &str,
    writer: &mut W,
) {
    let identity = match authorize_sse(app, req, peer) {
        Ok(i) => i,
        Err(resp) => {
            let _ = resp.write_to(writer).await;
            return;
        }
    };

    if let Err(err) = validate_worker_id(worker_id) {
        let _ = HttpResponse::error_json(400, &format!("invalid worker id: {err}"))
            .write_to(writer)
            .await;
        return;
    }

    let last_event = req
        .header("last-event-id")
        .and_then(parse_worker_last_event_id);
    let (backlog, mut rx) = app.workers.subscribe(worker_id, last_event);

    if write_sse_headers(writer).await.is_err() {
        return;
    }

    for ev in &backlog {
        if write_worker_sse_event(writer, ev).await.is_err() {
            return;
        }
    }
    if !backlog.is_empty() && writer.flush().await.is_err() {
        return;
    }

    let start = tokio::time::Instant::now() + SSE_KEEPALIVE_INTERVAL;
    let mut ping_tick = tokio::time::interval_at(start, SSE_KEEPALIVE_INTERVAL);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut auth_tick = tokio::time::interval(SSE_REVALIDATE_INTERVAL);
    auth_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut fleet_rx = app.core.subscribe_events();

    loop {
        tokio::select! {
            fleet_ev = fleet_rx.recv() => {
                match fleet_ev {
                    Ok(ConnEvent::TokenChanged { .. })
                    | Err(broadcast::error::RecvError::Lagged(_)) => {
                        if !app.auth.identity_still_valid_without_touch(&identity) {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = auth_tick.tick() => {
                if !app.auth.identity_still_valid_without_touch(&identity) {
                    break;
                }
            }
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(ev) => {
                        if write_worker_sse_event(writer, &ev).await.is_err() {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_))
                    | Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ping_tick.tick() => {
                if !app.auth.identity_still_valid_without_touch(&identity) {
                    break;
                }
                if writer.write_all(b": ping\n\n").await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
        }
    }
}

async fn write_worker_sse_event<W: AsyncWrite + Unpin>(
    writer: &mut W,
    ev: &WorkerStreamEvent,
) -> std::io::Result<()> {
    let data = serde_json::to_string(ev).unwrap_or_else(|_| "{}".to_string());
    let id_str = (ev.seq > 0).then(|| format!("{}:{}", ev.epoch, ev.seq));
    let frame = format_sse_event_str(id_str.as_deref(), None, &data);
    writer.write_all(frame.as_bytes()).await
}

async fn handle_bulk_sse<W: AsyncWrite + Unpin>(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    bulk_id: &str,
    writer: &mut W,
) {
    let identity = match authorize_sse(app, req, peer) {
        Ok(i) => i,
        Err(resp) => {
            let _ = resp.write_to(writer).await;
            return;
        }
    };

    let last_seq = req
        .header("last-event-id")
        .and_then(|s| s.trim().parse::<u64>().ok());
    let Some((backlog, mut rx)) = app.bulk.subscribe(bulk_id, last_seq) else {
        let _ = HttpResponse::error_json(404, &format!("bulk exec `{bulk_id}` not found"))
            .write_to(writer)
            .await;
        return;
    };

    if write_sse_headers(writer).await.is_err() {
        return;
    }

    for ev in &backlog {
        if write_bulk_sse_event(writer, ev).await.is_err() {
            return;
        }
    }
    if !backlog.is_empty() && writer.flush().await.is_err() {
        return;
    }

    let start = tokio::time::Instant::now() + SSE_KEEPALIVE_INTERVAL;
    let mut ping_tick = tokio::time::interval_at(start, SSE_KEEPALIVE_INTERVAL);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut auth_tick = tokio::time::interval(SSE_REVALIDATE_INTERVAL);
    auth_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut fleet_rx = app.core.subscribe_events();

    loop {
        tokio::select! {
            fleet_ev = fleet_rx.recv() => {
                match fleet_ev {
                    Ok(ConnEvent::TokenChanged { .. })
                    | Err(broadcast::error::RecvError::Lagged(_)) => {
                        if !app.auth.identity_still_valid_without_touch(&identity) {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = auth_tick.tick() => {
                if !app.auth.identity_still_valid_without_touch(&identity) {
                    break;
                }
            }
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(ev) => {
                        if write_bulk_sse_event(writer, &ev).await.is_err() {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_))
                    | Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ping_tick.tick() => {
                if !app.auth.identity_still_valid_without_touch(&identity) {
                    break;
                }
                if writer.write_all(b": ping\n\n").await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
        }
    }
}

async fn write_bulk_sse_event<W: AsyncWrite + Unpin>(
    writer: &mut W,
    ev: &BulkStreamEvent,
) -> std::io::Result<()> {
    let data = serde_json::to_string(ev).unwrap_or_else(|_| "{}".to_string());
    let frame = format_sse_event((ev.seq > 0).then_some(ev.seq), None, &data);
    writer.write_all(frame.as_bytes()).await
}

pub(super) fn build_session_cookie(sid: &str, tls_enabled: bool) -> String {
    if tls_enabled {
        format!("{SESSION_COOKIE_NAME}={sid}; HttpOnly; SameSite=Strict; Path=/; Secure")
    } else {
        format!("{SESSION_COOKIE_NAME}={sid}; HttpOnly; SameSite=Strict; Path=/")
    }
}

fn build_clear_cookie(tls_enabled: bool) -> String {
    if tls_enabled {
        format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0; Secure")
    } else {
        format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
    }
}

fn strip_segment<'a>(path: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let mid = path.strip_prefix(prefix)?.strip_suffix(suffix)?;
    if mid.is_empty() || mid.contains('/') {
        return None;
    }
    Some(mid)
}

fn parse_worker_session_id(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/api/workers/")?;
    let (id, tail) = rest.split_once("/sessions/")?;
    if id.is_empty() || id.contains('/') || tail.is_empty() || tail.contains('/') {
        return None;
    }
    Some((id, tail))
}

fn parse_worker_session_action<'a>(path: &'a str, action: &str) -> Option<(&'a str, &'a str)> {
    let rest = path.strip_prefix("/api/workers/")?;
    let (id, tail) = rest.split_once("/sessions/")?;
    if id.is_empty() || id.contains('/') {
        return None;
    }
    let sid = tail.strip_suffix(action)?.strip_suffix('/')?;
    if sid.is_empty() || sid.contains('/') {
        return None;
    }
    Some((id, sid))
}

fn sanitize_download_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = base
        .chars()
        .filter(|&c| !c.is_control() && !matches!(c, '"' | '\'' | '/' | '\\'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "download".to_string()
    } else {
        trimmed.to_string()
    }
}

fn map_token_err(err: &anyhow::Error) -> HttpResponse {
    let msg = format!("{err:#}");
    let status = if msg.to_ascii_lowercase().contains("not found") {
        404
    } else {
        400
    };
    HttpResponse::error_json(status, &msg)
}

fn ensure_safe_bind_addr(
    addr: SocketAddr,
    has_tls: bool,
    insecure_non_loopback: bool,
) -> anyhow::Result<()> {
    if !addr.ip().is_loopback() && !has_tls && !insecure_non_loopback {
        bail!(
            "refusing to bind admin server to non-loopback address `{addr}` without TLS (pass --tls-cert/--tls-key or --admin-insecure)"
        );
    }
    Ok(())
}

fn is_loopback_host_str(listen: &str) -> bool {
    let trimmed = listen.trim();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((host, _)) = rest.split_once(']')
    {
        return host == "::1";
    }
    let host = if trimmed.matches(':').count() == 1 {
        trimmed.split(':').next().unwrap_or(trimmed)
    } else {
        trimmed
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn backend_matches_status(b: &dyn crate::backends::BackendProvider, status_backend: &str) -> bool {
    if b.id().eq_ignore_ascii_case(status_backend) {
        return true;
    }
    let status_preset = crate::backends::find_backend(status_backend).map(|p| p.preset());
    matches!(
        (b.preset(), status_preset),
        (BackendPreset::Agy, Some(BackendPreset::Gemini))
            | (BackendPreset::Claude, Some(BackendPreset::ClaudeAdapter))
    )
}

fn build_agent_config_payload(status: &AdminAgentStatus) -> Value {
    let backends: Vec<Value> = crate::backends::picker_backends()
        .into_iter()
        .map(|b| {
            let is_active = backend_matches_status(b, &status.backend);
            let models_list = if is_active && !status.available_models.is_empty() {
                crate::backends::merge_models(status.available_models.clone(), b.preset())
            } else {
                crate::backends::catalog_models_for(b.preset())
            };
            let models: Vec<Value> = models_list
                .into_iter()
                .map(|m| {
                    let model_reasoning: Vec<String> = if is_active
                        && status.model.as_deref() == Some(m.id.as_str())
                        && status.has_live_config
                    {
                        status
                            .available_reasoning
                            .iter()
                            .map(|r| r.id.clone())
                            .collect()
                    } else {
                        b.reasoning_levels_for_model(Some(&m.id))
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect()
                    };
                    json!({
                        "id": m.id,
                        "name": m.name,
                        "description": m.description,
                        "reasoning_levels": model_reasoning,
                    })
                })
                .collect();
            json!({
                "id": b.id(),
                "display_name": b.display_name(),
                "default_reasoning_levels": b.default_reasoning_levels(),
                "models": models,
            })
        })
        .collect();

    let active_reasoning_levels: Vec<String> = if status.has_live_config {
        status
            .available_reasoning
            .iter()
            .map(|r| r.id.clone())
            .collect()
    } else if let Some(provider) = crate::backends::find_backend(&status.backend) {
        provider
            .reasoning_levels_for_model(status.model.as_deref())
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    } else {
        Vec::new()
    };

    json!({
        "backends": backends,
        "reasoning_levels": active_reasoning_levels,
        "status": status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::types::ModelInfo;

    #[test]
    fn admin_html_contains_csp_nonce_placeholders() {
        let count = ADMIN_HTML.matches("__CSP_NONCE__").count();
        assert!(
            count >= 2,
            "expected at least 2 __CSP_NONCE__ placeholders in embedded Vue SPA, found {count}"
        );
    }

    #[test]
    fn agent_config_payload_reports_per_model_reasoning_levels() {
        let status = AdminAgentStatus {
            busy: false,
            backend: "agy".to_string(),
            model: Some("gemini-3.8-flash".to_string()),
            reasoning: Some("medium".to_string()),
            available_models: Vec::new(),
            available_reasoning: Vec::new(),
            has_live_config: false,
            pending_approvals: Vec::new(),
            turn_started_at_ms: None,
        };
        let payload = build_agent_config_payload(&status);
        assert_eq!(
            payload["reasoning_levels"],
            json!(["low", "medium", "high"])
        );

        let backends = payload["backends"].as_array().unwrap();
        let agy = backends.iter().find(|b| b["id"] == "agy").unwrap();
        let agy_models = agy["models"].as_array().unwrap();
        let flash = agy_models
            .iter()
            .find(|m| m["id"] == "gemini-3.8-flash")
            .unwrap();
        assert_eq!(flash["reasoning_levels"], json!(["low", "medium", "high"]));
        let flash_levels: Vec<&str> = flash["reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(!flash_levels.contains(&"max"));
        assert!(!flash_levels.contains(&"xhigh"));

        let neon = agy_models
            .iter()
            .find(|m| m["id"] == "gemini-4-neon")
            .unwrap();
        assert_eq!(
            neon["reasoning_levels"],
            json!(["low", "medium", "high", "xhigh"])
        );

        let claude = backends.iter().find(|b| b["id"] == "claude").unwrap();
        let opus = claude["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "opus")
            .unwrap();
        assert_eq!(
            opus["reasoning_levels"],
            json!(["default", "low", "medium", "high", "xhigh", "max"])
        );

        // Live ACP config overrides active model's reasoning levels (even if empty!).
        let live_status = AdminAgentStatus {
            busy: false,
            backend: "agy".to_string(),
            model: Some("gpt-oss-120b-medium".to_string()),
            reasoning: None,
            available_models: vec![ModelInfo {
                id: "gpt-oss-120b-medium".to_string(),
                name: "GPT OSS 120B Medium".to_string(),
                description: None,
            }],
            available_reasoning: Vec::new(),
            has_live_config: true,
            pending_approvals: Vec::new(),
            turn_started_at_ms: None,
        };
        let live_payload = build_agent_config_payload(&live_status);
        assert_eq!(live_payload["reasoning_levels"], json!([]));
        let live_agy = live_payload["backends"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == "agy")
            .unwrap();
        let gpt_oss = live_agy["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "gpt-oss-120b-medium")
            .unwrap();
        assert_eq!(gpt_oss["reasoning_levels"], json!([]));
    }
}

#[cfg(test)]
mod audit_helper_tests {
    use super::*;

    #[test]
    fn percent_decode_handles_plus_hex_and_garbage() {
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("token.%2A"), "token.*");
        assert_eq!(percent_decode("%C3%A7"), "\u{e7}");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz1"), "%zz1");
        assert_eq!(percent_decode(""), "");
    }

    #[test]
    fn admin_audit_action_maps_paths() {
        assert_eq!(
            admin_audit_action("POST", "/api/tokens"),
            ("token.create".to_string(), None)
        );
        assert_eq!(
            admin_audit_action("POST", "/api/enroll"),
            ("token.enroll".to_string(), None)
        );
        assert_eq!(
            admin_audit_action("POST", "/api/workers/w1/approve"),
            ("worker.approve".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/workers/w1/shell/ticket"),
            ("shell.ticket".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/workers/w1/reject"),
            ("worker.reject".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/workers/w1/freeze"),
            ("worker.identity.freeze".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/workers/w1/unfreeze"),
            (
                "worker.identity.unfreeze".to_string(),
                Some("w1".to_string())
            )
        );
        assert_eq!(
            admin_audit_action("POST", "/api/workers/w1/revoke"),
            ("worker.identity.revoke".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/workers/w1/reactivate"),
            (
                "worker.identity.reactivate".to_string(),
                Some("w1".to_string())
            )
        );
        assert_eq!(
            admin_audit_action("POST", "/api/tokens/tok_1/revoke"),
            ("token.revoke".to_string(), Some("tok_1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/connections/7/disconnect"),
            ("conn.disconnect".to_string(), Some("conn:7".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/agent/prompt"),
            ("admin_agent.prompt".to_string(), None)
        );
        assert_eq!(
            admin_audit_action("POST", "/api/logout"),
            ("admin.logout".to_string(), None)
        );
        assert_eq!(
            admin_audit_action("POST", "/api/workers/w1/prompt"),
            ("worker.prompt".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/workers/w1/exec"),
            ("worker.exec".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/workers/w1/cancel"),
            ("worker.cancel".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/tasks/t-1/rerun"),
            ("task.rerun".to_string(), Some("t-1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/exec"),
            ("bulk.exec".to_string(), None)
        );
        assert_eq!(
            admin_audit_action("POST", "/api/exec/b-1/cancel"),
            ("bulk.cancel".to_string(), Some("b-1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/approvals/ap-1"),
            ("approval.resolve".to_string(), Some("ap-1".to_string()))
        );
        assert_eq!(
            admin_audit_action("GET", "/api/workers/w1/sessions"),
            ("session.list".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("GET", "/api/workers/w1/sessions/sess-1"),
            ("session.history.view".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/workers/w1/sessions/sess-1/resume"),
            ("session.resume".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/workers/w1/sessions/sess-1/terminate"),
            ("session.terminate".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/workers/w1/files/upload"),
            ("file.upload".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("GET", "/api/workers/w1/files/download"),
            ("file.download".to_string(), Some("w1".to_string()))
        );
        assert_eq!(
            admin_audit_action("POST", "/api/other/x").0,
            "admin.other.x"
        );
    }

    #[test]
    fn audit_admin_request_for_enroll_never_logs_secret_or_command() {
        let audit = crate::fleet::audit::AuditLog::memory();
        let req = HttpRequest {
            method: "POST".to_string(),
            raw_target: "/api/enroll".to_string(),
            path: "/api/enroll".to_string(),
            query: None,
            version: "HTTP/1.1".to_string(),
            headers: Vec::new(),
            body: serde_json::to_vec(&json!({
                "name": "gpu-box",
                "ttl_secs": 900,
                "tags": ["gpu"],
                "command": "mht_should_not_be_logged"
            }))
            .unwrap(),
        };
        let resp = HttpResponse::json(
            201,
            &json!({
                "token": {
                    "id": "tk_deadbeef",
                    "name": "gpu-box",
                    "expires_at": 1_700_000_900u64,
                    "enroll": true,
                },
                "secret": "mht_tk_deadbeef_0123456789abcdef",
                "command": "mini_harness worker --server 127.0.0.1:7878 --token mht_tk_deadbeef_0123456789abcdef --tag gpu",
                "expires_at": 1_700_000_900u64,
            }),
        );
        let actor = AuditActor::new("admin_bearer");
        record_admin_audit(&audit, &req, actor, &resp);

        let recs = audit.recent(&AuditQuery::default());
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].action, "token.enroll");
        assert_eq!(recs[0].detail["token_id"], "tk_deadbeef");
        assert_eq!(recs[0].detail["expires_at"], 1_700_000_900u64);
        assert_eq!(recs[0].detail["name"], "gpu-box");
        let serialized = serde_json::to_string(&recs[0]).unwrap();
        assert!(
            !serialized.contains("mht_"),
            "audit record leaked token secret: {serialized}"
        );
        assert!(
            recs[0].detail.get("secret").is_none() && recs[0].detail.get("command").is_none(),
            "detail should not contain secret or command: {}",
            recs[0].detail
        );
    }

    #[test]
    fn audit_admin_request_for_shell_ticket_never_logs_ticket_or_ws_path() {
        let audit = crate::fleet::audit::AuditLog::memory();
        let req = HttpRequest {
            method: "POST".to_string(),
            raw_target: "/api/workers/w1/shell/ticket".to_string(),
            path: "/api/workers/w1/shell/ticket".to_string(),
            query: None,
            version: "HTTP/1.1".to_string(),
            headers: Vec::new(),
            body: serde_json::to_vec(&json!({ "cols": 100, "rows": 30 })).unwrap(),
        };
        let secret_ticket = "deadbeefcafebabe0123456789abcdef0123456789abcdef0123456789abcdef";
        let resp = HttpResponse::json(
            200,
            &json!({
                "ticket": secret_ticket,
                "expires_in": 30,
                "ws_path": format!("/api/workers/w1/shell?ticket={secret_ticket}"),
            }),
        );
        let actor = AuditActor::new("admin_web");
        record_admin_audit(&audit, &req, actor, &resp);

        let recs = audit.recent(&AuditQuery::default());
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].action, "shell.ticket");
        assert_eq!(recs[0].target.as_deref(), Some("w1"));
        let serialized = serde_json::to_string(&recs[0]).unwrap();
        assert!(
            !serialized.contains(secret_ticket),
            "audit record leaked shell ticket: {serialized}"
        );
        assert!(
            recs[0].detail.get("ticket").is_none() && recs[0].detail.get("ws_path").is_none(),
            "detail should not contain ticket or ws_path: {}",
            recs[0].detail
        );
    }

    #[test]
    fn audit_admin_request_records_session_id_for_session_actions() {
        let audit = crate::fleet::audit::AuditLog::memory();
        let req = HttpRequest {
            method: "POST".to_string(),
            raw_target: "/api/workers/w1/sessions/sess%3A1/resume".to_string(),
            path: "/api/workers/w1/sessions/sess%3A1/resume".to_string(),
            query: None,
            version: "HTTP/1.1".to_string(),
            headers: Vec::new(),
            body: serde_json::to_vec(&json!({ "text": "continue" })).unwrap(),
        };
        let resp = HttpResponse::json(202, &json!({ "task_id": "t-9" }));
        record_admin_audit(&audit, &req, AuditActor::new("admin_web"), &resp);

        let recs = audit.recent(&AuditQuery::default());
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].action, "session.resume");
        assert_eq!(recs[0].target.as_deref(), Some("w1"));
        assert_eq!(recs[0].detail["session_id"], "sess:1");
        assert_eq!(recs[0].detail["task_id"], "t-9");
    }

    #[test]
    fn audit_admin_request_file_upload_skips_intermediate_ok_and_never_logs_b64() {
        let audit = crate::fleet::audit::AuditLog::memory();
        let secret_b64 = "U0VDUkVUX0ZJTEVfQ09OVEVOVA==";
        let mid_req = HttpRequest {
            method: "POST".to_string(),
            raw_target: "/api/workers/w1/files/upload".to_string(),
            path: "/api/workers/w1/files/upload".to_string(),
            query: None,
            version: "HTTP/1.1".to_string(),
            headers: Vec::new(),
            body: serde_json::to_vec(&json!({
                "upload_id": "up1",
                "path": "sub/file.bin",
                "offset": 0,
                "b64": secret_b64,
                "final_chunk": false,
                "total_size": 20,
                "overwrite": true,
            }))
            .unwrap(),
        };
        let mid_resp = HttpResponse::json(200, &json!({ "ok": true, "offset": 10 }));
        record_admin_audit(&audit, &mid_req, AuditActor::new("admin_web"), &mid_resp);
        assert!(audit.recent(&AuditQuery::default()).is_empty());

        let final_req = HttpRequest {
            body: serde_json::to_vec(&json!({
                "upload_id": "up1",
                "path": "sub/file.bin",
                "offset": 10,
                "b64": secret_b64,
                "final_chunk": true,
                "sha256": "abc123",
                "total_size": 20,
                "overwrite": true,
            }))
            .unwrap(),
            ..mid_req.clone()
        };
        let final_resp = HttpResponse::json(
            200,
            &json!({ "path": "sub/file.bin", "size": 20, "sha256": "abc123" }),
        );
        record_admin_audit(
            &audit,
            &final_req,
            AuditActor::new("admin_web"),
            &final_resp,
        );
        let recs = audit.recent(&AuditQuery::default());
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].action, "file.upload");
        assert_eq!(recs[0].target.as_deref(), Some("w1"));
        assert_eq!(recs[0].detail["upload_id"], "up1");
        assert_eq!(recs[0].detail["path"], "sub/file.bin");
        assert_eq!(recs[0].detail["size"], 20);
        assert_eq!(recs[0].detail["total_size"], 20);
        assert_eq!(recs[0].detail["sha256"], "abc123");
        assert_eq!(recs[0].detail["overwrite"], true);
        let serialized = serde_json::to_string(&recs[0]).unwrap();
        assert!(!serialized.contains(secret_b64));
        assert!(recs[0].detail.get("b64").is_none());

        // Failed intermediate chunk IS audited.
        let err_resp = HttpResponse::error_json(400, "unexpected offset");
        record_admin_audit(&audit, &mid_req, AuditActor::new("admin_web"), &err_resp);
        assert_eq!(audit.recent(&AuditQuery::default()).len(), 2);
    }

    #[test]
    fn sanitize_download_filename_strips_unsafe_chars() {
        assert_eq!(
            sanitize_download_filename("dir/sub/he\"ll'o\r\n.txt"),
            "hello.txt"
        );
        assert_eq!(sanitize_download_filename(".."), "download");
        assert_eq!(sanitize_download_filename("\"\""), "download");
    }

    #[test]
    fn audit_admin_request_for_reactivate_never_logs_secret_or_command() {
        let audit = crate::fleet::audit::AuditLog::memory();
        let req = HttpRequest {
            method: "POST".to_string(),
            raw_target: "/api/workers/w1/reactivate".to_string(),
            path: "/api/workers/w1/reactivate".to_string(),
            query: None,
            version: "HTTP/1.1".to_string(),
            headers: Vec::new(),
            body: serde_json::to_vec(&json!({ "ttl_secs": 300 })).unwrap(),
        };
        let resp = HttpResponse::json(
            201,
            &json!({
                "token": {
                    "id": "tk_cafe1234",
                    "name": "reactivate-w1",
                    "expires_at": 1_700_000_300u64,
                },
                "secret": "mht_tk_cafe1234_0123456789abcdef",
                "command": "mini_harness worker --server 127.0.0.1:7878 --activation-token mht_tk_cafe1234_0123456789abcdef --reactivate",
                "expires_at": 1_700_000_300u64,
            }),
        );
        record_admin_audit(&audit, &req, AuditActor::new("admin_bearer"), &resp);
        let recs = audit.recent(&AuditQuery::default());
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].action, "worker.identity.reactivate");
        assert_eq!(recs[0].target.as_deref(), Some("w1"));
        assert_eq!(recs[0].detail["token_id"], "tk_cafe1234");
        assert_eq!(recs[0].detail["expires_at"], 1_700_000_300u64);
        let serialized = serde_json::to_string(&recs[0]).unwrap();
        assert!(!serialized.contains("mht_"));
        assert!(recs[0].detail.get("secret").is_none());
        assert!(recs[0].detail.get("command").is_none());
    }

    #[tokio::test]
    async fn write_agent_sse_event_redacts_token_secret_for_non_admin() {
        let ev = AdminAgentEvent {
            id: 7,
            turn: 1,
            ts_ms: 1_700_000_000_000,
            payload: json!({
                "kind": "token_secret",
                "id": "tk_12345678",
                "name": "w",
                "role": "worker",
                "secret": "mht_tk_12345678_secretvalue",
            }),
        };

        let mut viewer_buf = Vec::new();
        write_agent_sse_event(&mut viewer_buf, &ev, AdminLevel::Viewer)
            .await
            .unwrap();
        let viewer_txt = String::from_utf8(viewer_buf).unwrap();
        assert!(!viewer_txt.contains("mht_"));
        assert!(viewer_txt.contains("\"redacted\":true"));

        let mut op_buf = Vec::new();
        write_agent_sse_event(&mut op_buf, &ev, AdminLevel::Operator)
            .await
            .unwrap();
        let op_txt = String::from_utf8(op_buf).unwrap();
        assert!(!op_txt.contains("mht_"));
        assert!(op_txt.contains("\"redacted\":true"));

        let mut admin_buf = Vec::new();
        write_agent_sse_event(&mut admin_buf, &ev, AdminLevel::Admin)
            .await
            .unwrap();
        let admin_txt = String::from_utf8(admin_buf).unwrap();
        assert!(admin_txt.contains("mht_tk_12345678_secretvalue"));
    }

    #[tokio::test]
    async fn write_agent_sse_event_redacts_content_keys_for_viewer_g9() {
        // G9 (neon review): every payload key that can carry worker/agent content is
        // redacted for Viewers, not just the original four.
        let ev = AdminAgentEvent {
            id: 9,
            turn: 2,
            ts_ms: 1_700_000_000_000,
            payload: json!({
                "kind": "tool",
                "title": "Bash: cargo build",
                "summary": "compiled 140 crates",
                "output": "warning: unused import",
                "text": "agent said something",
                "error": "worker offline",
                "delta": "partial chunk",
                "prompt": "list workers",
                "arguments": { "command": "id" },
                "message": "hello",
                "detail": "paths /etc/shadow",
                "reason": "denied by scope",
                "command": "fleet exec all -- id",
                "req_id": "req-1",
            }),
        };

        let mut buf = Vec::new();
        write_agent_sse_event(&mut buf, &ev, AdminLevel::Viewer)
            .await
            .unwrap();
        let txt = String::from_utf8(buf).unwrap();
        for leak in [
            "cargo build",
            "compiled 140 crates",
            "unused import",
            "agent said something",
            "worker offline",
            "partial chunk",
            "list workers",
            "hello",
            "/etc/shadow",
            "denied by scope",
            "fleet exec",
        ] {
            assert!(!txt.contains(leak), "viewer SSE leaked `{leak}`: {txt}");
        }
        // Non-content metadata stays visible.
        assert!(txt.contains("\"req_id\":\"req-1\""), "{txt}");
        assert!(txt.contains("\"kind\":\"tool\""), "{txt}");

        // Operator and Admin still see the content.
        let mut op_buf = Vec::new();
        write_agent_sse_event(&mut op_buf, &ev, AdminLevel::Operator)
            .await
            .unwrap();
        let op_txt = String::from_utf8(op_buf).unwrap();
        assert!(op_txt.contains("cargo build"), "{op_txt}");
    }

    #[test]
    fn websocket_access_line_strips_the_ticket() {
        let req = HttpRequest {
            method: "GET".to_string(),
            raw_target: "/ws/tunnel?t=SECRET".to_string(),
            path: "/ws/tunnel".to_string(),
            query: Some("t=SECRET".to_string()),
            version: "HTTP/1.1".to_string(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        let line = ws_access_line(&req, "127.0.0.1:1".parse().unwrap(), "101");
        assert!(
            line.contains("/ws/tunnel") && !line.contains("SECRET"),
            "{line}"
        );
    }
}
