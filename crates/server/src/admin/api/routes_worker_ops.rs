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
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/prompt") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/prompt") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let body: WorkerPromptBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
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
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let body: WorkerExecBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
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
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let body: WorkerCancelBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
            };
            match app.workers.cancel(id, body, identity.principal.level) {
                Ok(cancelled) => HttpResponse::json(200, &json!({ "cancelled": cancelled })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/control") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/control") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let body: ControlBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => {
                    return Some(HttpResponse::error_json(
                        400,
                        "invalid JSON body (action: drain|undrain|shutdown|restart)",
                    ));
                }
            };
            if body.action.is_terminal() && identity.principal.level < AdminLevel::Admin {
                return Some(HttpResponse::error_json(
                    403,
                    &format!(
                        "insufficient role: `{}` requires admin",
                        body.action.as_str()
                    ),
                ));
            }
            match app.core.worker_control(id, body.action).await {
                Ok(v) => HttpResponse::json(200, &v),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("GET", p) if p.starts_with("/api/workers/") && p.ends_with("/sessions") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/sessions") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let limit = match query_param(req.query.as_deref(), "limit").filter(|s| !s.is_empty()) {
                Some(raw) => match raw.parse::<usize>() {
                    Ok(v) => Some(v.clamp(1, SESSIONS_LIST_MAX)),
                    Err(_) => {
                        return Some(HttpResponse::error_json(
                            400,
                            "invalid `limit` query parameter",
                        ));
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
                return Some(HttpResponse::error_json(
                    400,
                    &format!("invalid session id: {err}"),
                ));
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
                            return Some(HttpResponse::error_json(
                                400,
                                "invalid `max_bytes` query parameter",
                            ));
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
                return Some(HttpResponse::error_json(
                    400,
                    &format!("invalid session id: {err}"),
                ));
            }
            let body: WorkerPromptBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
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
                return Some(HttpResponse::error_json(
                    400,
                    &format!("invalid session id: {err}"),
                ));
            }
            let listed = match app.core.worker_sessions(id, Some(SESSIONS_LIST_MAX)).await {
                Ok(v) => v,
                Err((status, msg)) => return Some(HttpResponse::error_json(status, &msg)),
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
                return Some(HttpResponse::error_json(404, "session is not running"));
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
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let since = match query_param(req.query.as_deref(), "since").filter(|s| !s.is_empty()) {
                Some(raw) => match raw.parse::<u64>() {
                    Ok(v) => Some(v),
                    Err(_) => {
                        return Some(HttpResponse::error_json(
                            400,
                            "invalid `since` query parameter",
                        ));
                    }
                },
                None => None,
            };
            let limit = match query_param(req.query.as_deref(), "limit").filter(|s| !s.is_empty()) {
                Some(raw) => match raw.parse::<usize>() {
                    Ok(v) => Some(v.min(1000)),
                    Err(_) => {
                        return Some(HttpResponse::error_json(
                            400,
                            "invalid `limit` query parameter",
                        ));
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
                return Some(HttpResponse::error_json(404, "not found"));
            };
            if let Err(err) = validate_worker_id(id) {
                return Some(HttpResponse::error_json(
                    400,
                    &format!("invalid worker id: {err}"),
                ));
            }
            if app.core.fleet.worker(id).is_none() {
                return Some(HttpResponse::error_json(
                    404,
                    &format!("worker `{id}` is not connected"),
                ));
            }
            HttpResponse::json(200, &json!({ "shells": app.core.fleet.list_shells(id) }))
        }
        ("GET", p) if p.starts_with("/api/workers/") && p.ends_with("/processes") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/processes") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            match app.core.worker_processes(id).await {
                Ok(v) => HttpResponse::json(200, &v),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/processes/kill") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/processes/kill") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let body: KillProcessBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
            };
            if !matches!(body.kind.as_str(), "prompt" | "exec" | "shell") {
                return Some(HttpResponse::error_json(
                    400,
                    "invalid process kind (expected prompt|exec|shell)",
                ));
            }
            if body.id.trim().is_empty() {
                return Some(HttpResponse::error_json(
                    400,
                    "process id must be non-empty",
                ));
            }
            if body.kind == "shell" && identity.principal.level < AdminLevel::Admin {
                return Some(HttpResponse::error_json(
                    403,
                    "insufficient role: killing a shell requires admin",
                ));
            }
            match app.core.worker_kill_process(id, &body.kind, &body.id).await {
                Ok(v) => HttpResponse::json(200, &v),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("GET", p) if p.starts_with("/api/workers/") && p.ends_with("/files") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/files") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            if let Err(err) = validate_worker_id(id) {
                return Some(HttpResponse::error_json(
                    400,
                    &format!("invalid worker id: {err}"),
                ));
            }
            let file_path = query_param(req.query.as_deref(), "path").unwrap_or_default();
            if file_path.len() > 4096 {
                return Some(HttpResponse::error_json(
                    400,
                    "path exceeds maximum length (4096 bytes)",
                ));
            }
            match app.core.worker_file_list(id, &file_path).await {
                Ok(v) => HttpResponse::json(200, &v),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("GET", p) if p.starts_with("/api/workers/") && p.ends_with("/files/download") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/files/download") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            if let Err(err) = validate_worker_id(id) {
                app.core.audit.error(
                    "file.download",
                    actor.clone(),
                    Some(truncate_detail(id)),
                    json!({ "status": 400 }),
                    format!("invalid worker id: {err}"),
                );
                return Some(HttpResponse::error_json(
                    400,
                    &format!("invalid worker id: {err}"),
                ));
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
                return Some(HttpResponse::error_json(400, msg));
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
                return Some(HttpResponse::error_json(404, "not found"));
            };
            if let Err(err) = validate_worker_id(id) {
                return Some(HttpResponse::error_json(
                    400,
                    &format!("invalid worker id: {err}"),
                ));
            }
            let body: FileWriteParams = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
            };
            if body.path.len() > 4096 {
                return Some(HttpResponse::error_json(
                    400,
                    "path exceeds maximum length (4096 bytes)",
                ));
            }
            match app.core.worker_file_write(id, body).await {
                Ok(v) => HttpResponse::json(200, &v),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", "/api/files/copy") => {
            let body: FileCopyBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
            };
            if body.src_path.len() > 4096 || body.dst_path.len() > 4096 {
                return Some(HttpResponse::error_json(
                    400,
                    "path exceeds maximum length (4096 bytes)",
                ));
            }
            if let Err(err) = validate_worker_id(&body.src_worker) {
                return Some(HttpResponse::error_json(
                    400,
                    &format!("invalid source worker: {err}"),
                ));
            }
            if let Err(err) = validate_worker_id(&body.dst_worker) {
                return Some(HttpResponse::error_json(
                    400,
                    &format!("invalid destination worker: {err}"),
                ));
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
        _ => return None,
    })
}
