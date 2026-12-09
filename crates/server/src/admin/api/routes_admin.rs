use harness_core::fleet::redact::redact_secrets;

use super::*;

pub(super) async fn dispatch(
    app: &Arc<AdminAppState>,
    req: &HttpRequest,
    _peer: SocketAddr,
    identity: &AdminIdentity,
    actor: &AuditActor,
) -> Option<HttpResponse> {
    let method = req.method.as_str();
    let path = req.path.as_str();

    Some(match (method, path) {
        ("GET", "/api/recordings") => handle_recordings_list(app, req),
        ("GET", p) if p.starts_with("/api/recordings/") => handle_recording_download(app, p, actor),
        ("GET", "/api/settings") => HttpResponse::json(200, &app.core.fleet.settings.view()),
        ("PATCH", "/api/settings") => handle_settings_patch(app, req, identity, actor),
        ("GET", "/api/telegram") => handle_telegram_get(app),
        ("PUT", "/api/telegram") => handle_telegram_put(app, req),
        ("POST", "/api/telegram/test") => handle_telegram_test(app, req).await,
        ("GET", "/api/telegram/commands") => handle_telegram_commands_get(app).await,
        ("PUT", "/api/telegram/commands") => handle_telegram_commands_put(app, req, actor).await,
        ("GET", "/api/tokens/presets") => {
            HttpResponse::json(200, &json!({ "presets": token_presets() }))
        }
        ("POST", p) if p.starts_with("/api/tokens/") && p.ends_with("/renew") => {
            let Some(id) = strip_segment(p, "/api/tokens/", "/renew") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            handle_token_renew(app, req, id)
        }
        ("GET", "/api/tokens") => {
            HttpResponse::json(200, &json!({ "tokens": app.core.list_tokens() }))
        }
        ("GET", "/api/pairings") => {
            HttpResponse::json(200, &json!({ "pairings": app.core.list_pairings_public() }))
        }
        ("POST", "/api/pairings/approve") => {
            let body: PairApproveBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
            };
            let Some(code) = body
                .pair_code
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Some(HttpResponse::error_json(400, "pair_code is required"));
            };
            if let Some(ref tags) = body.approved_tags
                && let Err(msg) = validate_tag_list("approved_tags", tags)
            {
                return Some(HttpResponse::error_json(400, &msg));
            }
            match app.core.approve_pairing(
                None,
                Some(code),
                body.fingerprint.as_deref(),
                body.approved_tags,
                &identity.principal.token_name,
                "web",
            ) {
                Ok((worker, pair_id)) => HttpResponse::json(
                    200,
                    &json!({ "ok": true, "pair_id": pair_id, "worker": worker }),
                ),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/pairings/") && p.ends_with("/approve") => {
            let Some(id) = strip_segment(p, "/api/pairings/", "/approve") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let body: PairApproveBody = if req.body.iter().all(u8::is_ascii_whitespace) {
                PairApproveBody::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(b) => b,
                    Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
                }
            };
            if let Some(ref tags) = body.approved_tags
                && let Err(msg) = validate_tag_list("approved_tags", tags)
            {
                return Some(HttpResponse::error_json(400, &msg));
            }
            // The code is read off the worker's own screen: a by-id approval without it would
            // turn that out-of-band check into a single click.
            let Some(code) = body
                .pair_code
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Some(HttpResponse::error_json(400, "pair_code is required"));
            };
            match app.core.approve_pairing(
                Some(id),
                Some(code),
                body.fingerprint.as_deref(),
                body.approved_tags,
                &identity.principal.token_name,
                "web",
            ) {
                Ok((worker, pair_id)) => HttpResponse::json(
                    200,
                    &json!({ "ok": true, "pair_id": pair_id, "worker": worker }),
                ),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/pairings/") && p.ends_with("/deny") => {
            let Some(id) = strip_segment(p, "/api/pairings/", "/deny") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            match app
                .core
                .deny_pairing(id, &identity.principal.token_name, "web")
            {
                Ok(view) => HttpResponse::json(200, &json!({ "ok": true, "pair_id": view.id })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("GET", "/api/enroll") => {
            let pairings = app.core.list_pairings_public();
            let pending_workers: Vec<_> = app
                .core
                .list_workers()
                .into_iter()
                .filter(|w| !w.approved)
                .collect();
            HttpResponse::json(
                200,
                &json!({
                    "pairings": pairings,
                    "pending_workers": pending_workers,
                }),
            )
        }
        ("POST", "/api/enroll") => {
            let body: EnrollBody = if req.body.iter().all(u8::is_ascii_whitespace) {
                EnrollBody::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(b) => b,
                    Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
                }
            };
            if let Some(tags) = &body.tags
                && let Err(msg) = validate_tag_list("tags", tags)
            {
                return Some(HttpResponse::error_json(400, &msg));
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
                    let command = install_command(
                        &app.fleet_addr,
                        app.fleet_tls,
                        &created.secret,
                        InstallStyle::Run,
                        body.tags.as_deref().unwrap_or_default(),
                    );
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
                Err(err) => HttpResponse::error_json(400, &redact_secrets(&format!("{err:#}"))),
            }
        }
        ("POST", "/api/tokens") => {
            let mut body: CreateTokenBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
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
                return Some(HttpResponse::error_json(
                    403,
                    &format!(
                        "cannot create an admin token with level {requested} above your own ({})",
                        identity.principal.level
                    ),
                ));
            }
            if body.activation && body.role != Role::Worker {
                return Some(HttpResponse::error_json(
                    400,
                    "activation tokens are only supported for role=worker",
                ));
            }
            if let Some(ref tags) = body.allowed_tags
                && let Err(msg) = validate_tag_list("allowed_tags", tags)
            {
                return Some(HttpResponse::error_json(400, &msg));
            }
            let unlimited_expiry = body.ttl_secs.is_none();
            let unlimited_uses =
                body.role == Role::Worker && body.activation && body.max_uses.is_none();
            if (unlimited_expiry || unlimited_uses) && !body.debug_unlimited {
                return Some(HttpResponse::error_json(
                    400,
                    "unlimited tokens (no expiry or unlimited uses) require explicit debug_unlimited=true confirmation",
                ));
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
                Err(err) => HttpResponse::error_json(400, &redact_secrets(&format!("{err:#}"))),
            }
        }
        ("POST", p) if p.starts_with("/api/tokens/") && p.ends_with("/freeze") => {
            let Some(id) = strip_segment(p, "/api/tokens/", "/freeze") else {
                return Some(HttpResponse::error_json(404, "not found"));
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
                return Some(HttpResponse::error_json(404, "not found"));
            };
            match app.core.unfreeze_token(id) {
                Ok(view) => HttpResponse::json(200, &json!({ "token": view })),
                Err(err) => map_token_err(&err),
            }
        }
        ("POST", p) if p.starts_with("/api/tokens/") && p.ends_with("/revoke") => {
            let Some(id) = strip_segment(p, "/api/tokens/", "/revoke") else {
                return Some(HttpResponse::error_json(404, "not found"));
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
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
            };
            if body.text.trim().is_empty() {
                return Some(HttpResponse::error_json(
                    400,
                    "prompt text must not be empty",
                ));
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
                    let msg = redact_secrets(&format!("{err:#}"));
                    let status = if msg.to_ascii_lowercase().contains("busy")
                        || msg.to_ascii_lowercase().contains("already running")
                    {
                        409
                    } else {
                        500
                    };
                    HttpResponse::error_json(status, &redact_secrets(&msg))
                }
            }
        }
        ("POST", "/api/agent/cancel") => match app.agent.cancel().await {
            Ok(cancelled) => HttpResponse::json(200, &json!({ "cancelled": cancelled })),
            Err(err) => HttpResponse::error_json(500, &redact_secrets(&format!("{err:#}"))),
        },
        ("POST", "/api/agent/reset") => match app.agent.reset().await {
            Ok(()) => HttpResponse::json(200, &json!({ "ok": true })),
            Err(err) => HttpResponse::error_json(500, &redact_secrets(&format!("{err:#}"))),
        },
        ("POST", "/api/agent/approve") => {
            let body: ApproveBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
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
                return Some(HttpResponse::error_json(404, "not found"));
            };
            #[derive(Deserialize)]
            struct ApprovalDecisionBody {
                allow: bool,
            }
            let body: ApprovalDecisionBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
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
        _ => return None,
    })
}
