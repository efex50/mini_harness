use super::*;

pub(super) async fn dispatch(
    app: &Arc<AdminAppState>,
    req: &HttpRequest,
    peer: SocketAddr,
    identity: &AdminIdentity,
    actor: &AuditActor,
) -> Option<HttpResponse> {
    let method = req.method.as_str();
    let path = req.path.as_str();

    Some(match (method, path) {
        ("GET", "/api/totp/status") => {
            let status = app.auth.totp().status(&identity.principal.token_id);
            HttpResponse::json(200, &status)
        }
        ("POST", "/api/totp/enroll") => {
            match app.auth.totp().start_enroll(
                &identity.principal.token_id,
                &identity.principal.token_name,
                now_unix(),
            ) {
                Ok(challenge) => HttpResponse::json(200, &challenge),
                Err(TotpError::AlreadyEnrolled) => {
                    HttpResponse::error_json(409, "TOTP is already enrolled")
                }
                Err(err) => HttpResponse::error_json(500, &err.to_string()),
            }
        }
        ("POST", "/api/totp/confirm") => {
            if app.auth.is_totp_rate_limited(peer.ip()) {
                return Some(HttpResponse::error_json(429, "too many attempts"));
            }
            let body: TotpConfirmBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
            };
            match app.auth.totp().confirm_enroll(
                &identity.principal.token_id,
                &body.code,
                now_unix(),
            ) {
                Ok(recovery_codes) => {
                    app.auth.clear_totp_failures(peer.ip());
                    app.auth.refresh_reauth(identity);
                    HttpResponse::json(
                        200,
                        &json!({
                            "enrolled": true,
                            "recovery_codes": recovery_codes,
                        }),
                    )
                }
                Err(TotpError::AlreadyEnrolled) => {
                    HttpResponse::error_json(409, "TOTP is already enrolled")
                }
                Err(TotpError::NoPendingEnrollment) => {
                    HttpResponse::error_json(400, &TotpError::NoPendingEnrollment.to_string())
                }
                Err(TotpError::InvalidCode) => {
                    app.auth.note_totp_failure(peer.ip());
                    HttpResponse::error_json(401, "invalid TOTP code")
                }
                Err(err) => HttpResponse::error_json(500, &err.to_string()),
            }
        }
        ("POST", "/api/totp/disable") => {
            if app.auth.is_totp_rate_limited(peer.ip()) {
                return Some(HttpResponse::error_json(429, "too many attempts"));
            }
            let body: TotpDisableBody = if req.body.iter().all(u8::is_ascii_whitespace) {
                TotpDisableBody::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(b) => b,
                    Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
                }
            };
            match app.auth.totp().disable(
                &identity.principal.token_id,
                body.code.as_deref(),
                body.recovery_code.as_deref(),
                now_unix(),
            ) {
                Ok(()) => {
                    app.auth.clear_totp_failures(peer.ip());
                    HttpResponse::json(200, &json!({ "enrolled": false, "ok": true }))
                }
                Err(TotpError::MissingCode) => {
                    HttpResponse::error_json(400, "TOTP code or recovery code is required")
                }
                Err(TotpError::NotEnrolled) => {
                    HttpResponse::error_json(404, "TOTP is not enrolled")
                }
                Err(TotpError::InvalidCode) => {
                    app.auth.note_totp_failure(peer.ip());
                    HttpResponse::error_json(401, "invalid TOTP or recovery code")
                }
                Err(err) => HttpResponse::error_json(500, &err.to_string()),
            }
        }
        ("DELETE", p) if p.starts_with("/api/totp/") => {
            let Some(raw_subject) = p
                .strip_prefix("/api/totp/")
                .filter(|s| !s.is_empty() && !s.contains('/'))
            else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let subject = percent_decode(raw_subject);
            if subject.is_empty() {
                return Some(HttpResponse::error_json(400, "subject must not be empty"));
            }
            if subject == identity.principal.token_id {
                return Some(HttpResponse::error_json(
                    400,
                    "cannot admin-reset your own TOTP; use POST /api/totp/disable",
                ));
            }
            match app.auth.totp().admin_reset(&subject) {
                Ok(true) => HttpResponse::json(
                    200,
                    &json!({ "ok": true, "reset": true, "subject": subject }),
                ),
                Ok(false) => HttpResponse::error_json(404, "TOTP is not enrolled for subject"),
                Err(err) => HttpResponse::error_json(500, &format!("{err:#}")),
            }
        }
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
        _ => return None,
    })
}
