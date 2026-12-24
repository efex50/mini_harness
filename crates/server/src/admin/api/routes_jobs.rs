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
        ("POST", "/api/exec") => {
            let body: BulkExecBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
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
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let cancelled = app.bulk.cancel(id);
            HttpResponse::json(200, &json!({ "cancelled": cancelled }))
        }
        ("GET", p) if p.starts_with("/api/exec/") => {
            let Some(id) = p
                .strip_prefix("/api/exec/")
                .filter(|id| !id.is_empty() && !id.contains('/'))
            else {
                return Some(HttpResponse::error_json(404, "not found"));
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
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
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
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let body: RunRunbookBody = if req.body.iter().all(u8::is_ascii_whitespace) {
                RunRunbookBody::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(b) => b,
                    Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
                }
            };
            let Some(rb) = app.core.runbooks.get(id) else {
                return Some(HttpResponse::error_json(
                    404,
                    &format!("runbook `{id}` not found"),
                ));
            };
            let effective_selector = match body.selector.as_deref().map(str::trim) {
                Some(sel) if sel != rb.selector => {
                    if !rb.allow_selector_override {
                        return Some(HttpResponse::error_json(
                            403,
                            "selector override is not allowed for this runbook",
                        ));
                    }
                    sel.to_string()
                }
                _ => rb.selector.clone(),
            };
            let rendered = match app.core.runbooks.render(&rb, &body.params) {
                Ok(cmd) => cmd,
                Err(msg) => return Some(HttpResponse::error_json(400, &msg)),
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
                return Some(HttpResponse::error_json(404, "not found"));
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
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let body: RunbookInput = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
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
                return Some(HttpResponse::error_json(404, "not found"));
            };
            match app.core.runbooks.delete(id) {
                Ok(true) => HttpResponse::json(200, &json!({ "deleted": true })),
                Ok(false) => HttpResponse::error_json(404, &format!("runbook `{id}` not found")),
                Err(err) => map_runbook_err(err),
            }
        }
        ("GET", "/api/tasks") => handle_tasks_query(app, req, identity),
        ("GET", "/api/agents") => HttpResponse::json(200, &app.core.live_agents_tree()),
        ("GET", p) if p.starts_with("/api/tasks/") && p.ends_with("/output") => {
            let Some(id) = strip_segment(p, "/api/tasks/", "/output") else {
                return Some(HttpResponse::error_json(404, "not found"));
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
                return Some(HttpResponse::error_json(404, "not found"));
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
                return Some(HttpResponse::error_json(404, "not found"));
            };
            handle_task_rerun(app, id, identity, actor).await
        }
        _ => return None,
    })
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
