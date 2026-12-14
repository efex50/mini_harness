use super::*;

/// Applies authorized Admin bearer settings changes and audits lowered security separately.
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
    // A bearer credential is checked on every request. Lowering security still
    // requires an authenticated Admin, and the store records which fields changed.
    let authorized_to_lower = identity.principal.level == AdminLevel::Admin;
    match settings.apply(patch, authorized_to_lower) {
        Ok(outcome) => {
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
                    "Admin authorization required (lowers security: {})",
                    fields.join(", ")
                ),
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

/// `PUT /api/telegram` (Admin only): updates non-secret Telegram settings.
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
                SettingsError::StepUpRequired(f) => HttpResponse::error_json(
                    403,
                    &format!("Admin authorization required: {}", f.join(", ")),
                ),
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
            Err(SettingsError::StepUpRequired(f)) => HttpResponse::error_json(
                403,
                &format!("Admin authorization required: {}", f.join(", ")),
            ),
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

/// `PUT /api/telegram/commands` (Admin only).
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
