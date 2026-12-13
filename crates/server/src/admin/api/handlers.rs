use super::*;

/// `PATCH /api/settings`: changes that lower security need a fresh step-up and are audited
/// separately.
pub(super) fn handle_settings_patch(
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

/// `POST /telegram/webhook/<id>`: registered before `AdminAuth` (after `check_host`).
pub(super) fn handle_telegram_webhook(
    app: &AdminAppState,
    req: &HttpRequest,
    path_id: &str,
    peer: SocketAddr,
) -> HttpResponse {
    let Some(hub) = app.core.telegram_hub() else {
        return HttpResponse::error_json(404, "telegram webhook not active");
    };
    let secret_header = req.header("x-telegram-bot-api-secret-token");
    match hub.webhook_ingest(path_id, secret_header, &req.body, peer.ip()) {
        WebhookIngestResult::Accepted => HttpResponse::json(200, &json!({ "ok": true })),
        WebhookIngestResult::NotWebhookMode => {
            HttpResponse::error_json(404, "telegram webhook not active")
        }
        WebhookIngestResult::Unauthorized => HttpResponse::error_json(401, "unauthorized"),
        WebhookIngestResult::QueueFull => {
            HttpResponse::error_json(503, "telegram update queue full")
        }
        WebhookIngestResult::BadPayload => HttpResponse::error_json(400, "invalid update payload"),
    }
}

/// `GET /api/telegram` (Admin only): non-secret Telegram bridge status and metrics.
pub(super) fn handle_telegram_get(app: &AdminAppState) -> HttpResponse {
    match app.core.telegram_hub() {
        Some(hub) => HttpResponse::json(200, &hub.status_view()),
        None => HttpResponse::json(200, &disabled_status_view(None)),
    }
}

/// `PUT /api/telegram` (Admin only, step-up protected): updates non-secret Telegram settings.
pub(super) fn handle_telegram_put(app: &AdminAppState, req: &HttpRequest) -> HttpResponse {
    let patch: TelegramRuntimePatch = match serde_json::from_slice(&req.body) {
        Ok(p) => p,
        Err(err) => {
            return HttpResponse::error_json(400, &format!("invalid telegram config: {err}"));
        }
    };
    if let Some(hub) = app.core.telegram_hub() {
        let view = match hub.update_runtime_config(patch) {
            Ok(v) => v,
            Err(msg) => return HttpResponse::error_json(400, &msg),
        };
        if let Err(err) = app
            .core
            .fleet
            .settings
            .update_telegram(hub.runtime_settings_snapshot())
        {
            return match err {
                SettingsError::Invalid(msg) => HttpResponse::error_json(400, &msg),
                SettingsError::StepUpRequired(f) => {
                    HttpResponse::error_json(403, &format!("step-up required: {}", f.join(", ")))
                }
                SettingsError::Persist(msg) => HttpResponse::error_json(500, &msg),
            };
        }
        HttpResponse::json(200, &view)
    } else {
        if patch.enabled == Some(true) {
            return HttpResponse::error_json(
                400,
                "cannot enable Telegram without a configured bot token (restart with token configured)",
            );
        }
        let runtime = crate::telegram::config::TelegramRuntimeSettings {
            enabled: patch.enabled,
            users: patch.users,
            chats: patch.chats,
            max_sessions: patch.max_sessions,
            approval_ttl_secs: patch.approval_ttl_secs,
            approval_delete_after_secs: patch.approval_delete_after_secs,
        };
        match app.core.fleet.settings.update_telegram(runtime) {
            Ok(()) => HttpResponse::json(200, &disabled_status_view(None)),
            Err(SettingsError::Invalid(msg)) => HttpResponse::error_json(400, &msg),
            Err(SettingsError::StepUpRequired(f)) => {
                HttpResponse::error_json(403, &format!("step-up required: {}", f.join(", ")))
            }
            Err(SettingsError::Persist(msg)) => HttpResponse::error_json(500, &msg),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TelegramCommandsBody {
    commands: Vec<crate::telegram::types::BotCommand>,
}

pub(super) fn telegram_error(err: &crate::telegram::client::TelegramError) -> HttpResponse {
    let status = match err {
        crate::telegram::client::TelegramError::InvalidInput(_) => 400,
        _ => 502,
    };
    HttpResponse::error_json(status, &err.to_string())
}

/// `GET /api/telegram/commands` (Admin only).
pub(super) async fn handle_telegram_commands_get(app: &AdminAppState) -> HttpResponse {
    let Some(hub) = app.core.telegram_hub() else {
        return HttpResponse::error_json(400, "telegram bridge is not configured");
    };
    match hub.get_commands().await {
        Ok(commands) => HttpResponse::json(200, &json!({ "commands": commands })),
        Err(err) => telegram_error(&err),
    }
}

/// `PUT /api/telegram/commands` (Admin only, step-up protected).
pub(super) async fn handle_telegram_commands_put(
    app: &AdminAppState,
    req: &HttpRequest,
    actor: &AuditActor,
) -> HttpResponse {
    let body: TelegramCommandsBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(err) => return HttpResponse::error_json(400, &format!("invalid commands: {err}")),
    };
    let Some(hub) = app.core.telegram_hub() else {
        return HttpResponse::error_json(400, "telegram bridge is not configured");
    };
    match hub.set_commands(&body.commands).await {
        Ok(()) => {
            app.core.audit.ok(
                "telegram.commands.set",
                actor.clone(),
                None,
                json!({ "count": body.commands.len() }),
            );
            HttpResponse::json(200, &json!({ "commands": body.commands }))
        }
        Err(err) => telegram_error(&err),
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TelegramTestBody {
    #[serde(default)]
    chat_id: Option<i64>,
}

/// `POST /api/telegram/test` (Admin only): sends a redacted test alert.
pub(super) async fn handle_telegram_test(app: &AdminAppState, req: &HttpRequest) -> HttpResponse {
    let body: TelegramTestBody = if req.body.iter().all(u8::is_ascii_whitespace) {
        TelegramTestBody::default()
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(b) => b,
            Err(_) => return HttpResponse::error_json(400, "invalid JSON body"),
        }
    };
    let Some(hub) = app.core.telegram_hub() else {
        return HttpResponse::error_json(400, "telegram bridge is not configured");
    };
    match hub.send_test(body.chat_id).await {
        Ok(sent_to) => HttpResponse::json(200, &json!({ "ok": true, "sent_to": sent_to })),
        Err(msg) => HttpResponse::error_json(400, &msg),
    }
}

/// `POST /api/tokens/:id/renew {ttl_secs?, rotate?}`.
pub(super) fn handle_token_renew(app: &AdminAppState, req: &HttpRequest, id: &str) -> HttpResponse {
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
pub(super) fn handle_install_command(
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
        let command = install_command(
            &app.fleet_addr,
            app.fleet_tls,
            &created.secret,
            InstallStyle::Service { full },
            &[],
        );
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

/// `POST /api/reauth {token?, totp_code?, recovery_code?, remember_session?}`: refreshes the
/// cookie session's step-up window.
pub(super) fn handle_reauth(
    app: &AdminAppState,
    req: &HttpRequest,
    identity: &AdminIdentity,
    peer: SocketAddr,
) -> HttpResponse {
    let Ok(body) = serde_json::from_slice::<ReauthBody>(&req.body) else {
        return HttpResponse::error_json(400, "invalid JSON body");
    };
    match app.auth.reauthenticate(
        identity,
        peer,
        body.token.trim(),
        body.totp_code.as_deref(),
        body.recovery_code.as_deref(),
    ) {
        Ok(()) => {
            let totp_enrolled = app.auth.totp().is_enrolled(&identity.principal.token_id);
            let remembered =
                !totp_enrolled && body.remember_session && app.auth.remember_step_up(identity);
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
        Err(ReauthError::TotpRequired) => HttpResponse::json(
            401,
            &json!({
                "error": "TOTP code required",
                "totp_required": true,
            }),
        ),
        Err(ReauthError::InvalidTotp) => {
            HttpResponse::error_json(401, "invalid TOTP or recovery code")
        }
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
pub(super) fn step_up_reason(app: &AdminAppState, req: &HttpRequest) -> Option<&'static str> {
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
        match segs.as_slice() {
            ["agent", "approve"] => return Some("agent approval"),
            ["main", "prompt"] => return Some("main agent prompt"),
            ["main", "approve"] | ["main", "ask", _] => return Some("main agent approval"),
            ["provision", _, "approve" | "claim"] => return Some("worker provisioning"),
            ["projects"] => return Some("project change"),
            _ => {}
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
            ["totp", _] => Some("TOTP admin reset"),
            ["projects", _] => Some("project change"),
            ["main", "skills", _] | ["projects", _, "skills", _] => Some("skill change"),
            ["main", "schedules", _] => Some("main schedule cancel"),
            _ => None,
        };
    }

    if req.method == "PUT" {
        return match segs.as_slice() {
            ["main", "mode"] => Some("main approval mode change"),
            ["telegram"] => Some("telegram configuration change"),
            ["telegram", "commands"] => Some("telegram command menu change"),
            ["projects", _] => Some("project change"),
            ["projects", _, "escape", "net_policy"] => Some("project network policy change"),
            ["projects", _, "escape", "podman_policy"] => Some("project podman policy change"),
            ["main", "skills", _] | ["projects", _, "skills", _] => Some("skill change"),
            ["roles"] => Some("role candidates change"),
            _ => None,
        };
    }

    if req.method == "PATCH" {
        return match segs.as_slice() {
            ["workers", _, "config"] => Some("worker configuration"),
            ["main", "config"] => Some("main agent configuration change"),
            ["accounts", "strategy"] => Some("account selection strategy change"),
            _ => None,
        };
    }

    if req.method != "POST" {
        return None;
    }
    match segs.as_slice() {
        ["totp", "enroll" | "confirm" | "disable"] => Some("TOTP management"),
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
        ["pairings", "approve"] | ["pairings", _, "approve"] => Some("worker pairing approval"),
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
            if fleet.approval_scope(id).is_some() {
                return Some("scope escalation");
            }
            fleet
                .approval_worker(id)
                .is_some_and(|w| worker_outside(&w))
                .then_some("worker allows access outside its workspace")
        }
        _ => None,
    }
}

pub(super) fn handle_recordings_list(app: &AdminAppState, req: &HttpRequest) -> HttpResponse {
    let worker = query_param(req.query.as_deref(), "worker");
    let limit = query_param(req.query.as_deref(), "limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(100);
    let recordings = app.recordings.list(worker.as_deref(), limit);
    HttpResponse::json(200, &json!({ "recordings": recordings }))
}

pub(super) fn handle_recording_download(
    app: &AdminAppState,
    path: &str,
    actor: &AuditActor,
) -> HttpResponse {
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

pub(super) fn handle_login(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
) -> HttpResponse {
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
