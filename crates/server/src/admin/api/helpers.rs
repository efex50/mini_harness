use super::*;

/// `GET /api/workers`, limited to the caller's group scope.
pub(super) fn visible_workers(
    app: &AdminAppState,
    identity: &AdminIdentity,
) -> Vec<crate::fleet::inventory::WorkerInventoryView> {
    let mut workers = app.core.list_workers();
    if let Some(allowed) = rmm_api::allowed_workers(app, identity, AdminLevel::Viewer) {
        workers.retain(|w| allowed.contains(&w.id));
    }
    workers
}

pub(super) fn map_runbook_err(err: RunbookError) -> HttpResponse {
    match err {
        RunbookError::Invalid(msg) => HttpResponse::error_json(400, &msg),
        RunbookError::NotFound(msg) => HttpResponse::error_json(404, &msg),
        RunbookError::Io(msg) => HttpResponse::error_json(500, &msg),
    }
}

pub(super) fn serve_admin_html(host: &str) -> HttpResponse {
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

pub(super) fn build_clear_cookie(tls_enabled: bool) -> String {
    if tls_enabled {
        format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0; Secure")
    } else {
        format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
    }
}

pub(super) fn strip_segment<'a>(path: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let mid = path.strip_prefix(prefix)?.strip_suffix(suffix)?;
    if mid.is_empty() || mid.contains('/') {
        return None;
    }
    Some(mid)
}

pub(super) fn parse_worker_session_id(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/api/workers/")?;
    let (id, tail) = rest.split_once("/sessions/")?;
    if id.is_empty() || id.contains('/') || tail.is_empty() || tail.contains('/') {
        return None;
    }
    Some((id, tail))
}

pub(super) fn parse_worker_session_action<'a>(
    path: &'a str,
    action: &str,
) -> Option<(&'a str, &'a str)> {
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

pub(super) fn sanitize_download_filename(raw: &str) -> String {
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

pub(super) fn map_token_err(err: &anyhow::Error) -> HttpResponse {
    let msg = format!("{err:#}");
    let status = if msg.to_ascii_lowercase().contains("not found") {
        404
    } else {
        400
    };
    HttpResponse::error_json(status, &msg)
}

pub(super) fn ensure_safe_bind_addr(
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

pub(super) fn is_loopback_host_str(listen: &str) -> bool {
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

pub(super) fn backend_matches_status(
    b: &dyn crate::backends::BackendProvider,
    status_backend: &str,
) -> bool {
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

pub(super) fn build_agent_config_payload(status: &AdminAgentStatus) -> Value {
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
