use super::*;

/// Handles a fleet controller connection after its `ctl_hello` handshake line has been parsed.
pub async fn handle_ctl<R, W>(
    reader: R,
    mut writer: W,
    peer: SocketAddr,
    state: Arc<FleetState>,
    hello: CtlHello,
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    if hello.proto != FLEET_PROTO_VERSION {
        let _ = write_welcome(
            &mut writer,
            Welcome {
                msg_type: "welcome".to_string(),
                ok: false,
                proto: Some(FLEET_PROTO_VERSION),
                role: None,
                worker_id: None,
                heartbeat_secs: None,
                server: None,
                error: Some("proto_unsupported".to_string()),
                message: Some(format!("unsupported protocol version {}", hello.proto)),
            },
        )
        .await;
        return Ok(());
    }

    let auth = match state.authenticate_audited(Role::Ctl, hello.token.as_deref(), peer) {
        Ok(auth) => auth,
        Err(err_code) => {
            let _ = write_welcome(
                &mut writer,
                Welcome {
                    msg_type: "welcome".to_string(),
                    ok: false,
                    proto: Some(FLEET_PROTO_VERSION),
                    role: None,
                    worker_id: None,
                    heartbeat_secs: None,
                    server: None,
                    error: Some(err_code.to_string()),
                    message: Some(if err_code == "token_frozen" {
                        "controller token is frozen".to_string()
                    } else if err_code == "token_expired" {
                        "controller token has expired".to_string()
                    } else {
                        "controller authentication failed".to_string()
                    }),
                },
            )
            .await;
            return Ok(());
        }
    };

    let worker_count = {
        let workers = state.workers.lock().expect("workers lock poisoned");
        workers.len()
    };
    let (active_acp, max_acp) = state.acp_counts();

    write_welcome(
        &mut writer,
        Welcome {
            msg_type: "welcome".to_string(),
            ok: true,
            proto: Some(FLEET_PROTO_VERSION),
            role: Some("ctl".to_string()),
            worker_id: None,
            heartbeat_secs: None,
            server: Some(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "workers": worker_count,
                "acp": {
                    "active": active_acp,
                    "max": max_acp,
                }
            })),
            error: None,
            message: None,
        },
    )
    .await?;

    let ctl_conn_id = state.next_conn_id();
    let (kill_tx, mut kill_rx) = watch::channel(false);
    let _conn_guard = state.registry.register(ConnEntry {
        conn_id: ctl_conn_id,
        kind: ConnKind::Ctl {
            client: hello.client.clone(),
        },
        peer,
        token_id: auth.token_id.clone(),
        token_name: auth.token_name.clone(),
        connected_at: Instant::now(),
        kill: kill_tx,
    });

    if !state.tokens.is_token_active(&auth.token_id) {
        return Ok(());
    }

    let abort = AbortHandle::new();
    let killable_reader = KillableRead {
        inner: reader,
        abort: Arc::clone(&abort),
    };
    let killable_writer = KillableWrite {
        inner: writer,
        abort: Arc::clone(&abort),
    };
    let (ctl_rpc, mut req_rx, mut notif_rx) =
        RpcClient::spawn_with_limit(killable_reader, killable_writer, state.cfg.max_frame_bytes);

    let tunnel_state = Arc::clone(&state);
    let notif_drain = tokio::spawn(async move {
        while let Some(notif) = notif_rx.recv().await {
            if notif.method.starts_with("tunnel/") {
                tunnel_state.route_ctl_tunnel(ctl_conn_id, &notif.method, notif.params);
            }
        }
    });

    let mut req_tasks = JoinSet::new();
    loop {
        tokio::select! {
            _ = wait_for_kill_signal(&mut kill_rx) => {
                break;
            }
            maybe_req = req_rx.recv() => {
                let Some(req) = maybe_req else {
                    break;
                };
                let req_state = Arc::clone(&state);
                let req_ctl_rpc = ctl_rpc.clone();
                let req_scope = auth.scope.clone();
                let req_actor = AuditActor::new("ctl")
                    .token(auth.token_id.clone(), auth.token_name.clone())
                    .peer(peer);
                req_tasks.spawn(async move {
                    if req.method == TUNNEL_OPEN {
                        handle_ctl_tunnel_open(
                            req, req_state, req_ctl_rpc, ctl_conn_id, req_actor, req_scope,
                        )
                        .await;
                        return;
                    }
                    handle_ctl_request(req, req_state, req_ctl_rpc, ctl_conn_id, req_actor, req_scope)
                        .await;
                });
            }
        }
        while req_tasks.try_join_next().is_some() {}
    }

    req_tasks.abort_all();
    notif_drain.abort();
    state.close_tunnels_of_ctl(ctl_conn_id);
    abort.abort();

    // Controller disconnected: cancel all active tasks owned by this controller connection.
    let to_cancel: Vec<(String, String)> = {
        let mut tasks = state.tasks.lock().expect("tasks lock poisoned");
        let mut out = Vec::new();
        for (task_id, entry) in tasks.iter_mut() {
            if entry.owner == TaskOwner::Ctl(ctl_conn_id) {
                for kill_tx in &entry.acp_kills {
                    let _ = kill_tx.send(true);
                }
                let _ = entry.first_slot.take();
                if let Some(done_tx) = entry.done.take() {
                    let _ = done_tx.send(json!({
                        "task_id": task_id,
                        "disconnected": true,
                        "stop_reason": "cancelled",
                        "error": "controller disconnected",
                    }));
                }
                out.push((task_id.clone(), entry.worker_id.clone()));
            }
        }
        state
            .approvals
            .lock()
            .expect("approvals lock poisoned")
            .retain(|_, a| a.owner != TaskOwner::Ctl(ctl_conn_id));
        out
    };

    for (task_id, worker_id) in to_cancel {
        let worker = {
            let workers = state.workers.lock().expect("workers lock poisoned");
            workers.get(&worker_id).cloned()
        };
        if let Some(w) = worker {
            tokio::spawn(async move {
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    w.rpc.request("fleet/cancel", json!({ "task_id": task_id })),
                )
                .await;
            });
        }
    }

    Ok(())
}

/// `tunnel/open` from a controller: opens the tunnel, replies, then forwards worker events.
pub(super) async fn handle_ctl_tunnel_open(
    req: IncomingRequest,
    state: Arc<FleetState>,
    ctl_rpc: RpcClient,
    ctl_conn_id: u64,
    actor: AuditActor,
    scope: Option<TokenScope>,
) {
    let worker_id = req.params.get("worker").and_then(Value::as_str);
    let port = req
        .params
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0);
    let (Some(worker_id), Some(port)) = (worker_id, port) else {
        let _ = req
            .responder
            .err(ERR_INVALID_PARAMS, "tunnel/open needs `worker` and `port`")
            .await;
        return;
    };
    let result = async {
        let denied = |reason: String| {
            state.audit.denied(
                "tunnel.open",
                actor.clone(),
                Some(worker_id.to_string()),
                json!({ "port": port }),
                reason.clone(),
            );
            (ERR_DENIED, reason)
        };
        if scope.as_ref().is_some_and(|s| !s.allows_action("tunnel")) {
            return Err(denied(
                "token scope does not permit action `tunnel`".to_string(),
            ));
        }
        let worker = state.worker(worker_id).ok_or_else(|| {
            (
                ERR_NO_WORKERS,
                format!("worker `{worker_id}` is not connected"),
            )
        })?;
        scope_check_workers(scope.as_ref(), std::slice::from_ref(&worker))
            .map_err(|(_, reason)| denied(reason))?;
        state
            .open_tunnel(
                &worker,
                TunnelRequest {
                    port,
                    actor: actor.clone(),
                    record: false,
                    ctl_conn: Some(ctl_conn_id),
                },
            )
            .await
    }
    .await;
    let mut tunnel = match result {
        Ok(tunnel) => tunnel,
        Err((code, msg)) => {
            let _ = req.responder.err(code, msg).await;
            return;
        }
    };
    if req
        .responder
        .ok(json!({ "tunnel_id": tunnel.id }))
        .await
        .is_err()
    {
        return;
    }
    // Detached so it outlives this request task; ends when the registry closes the tunnel.
    tokio::spawn(async move {
        while let Some(event) = tunnel.events.recv().await {
            let id = &tunnel.id;
            let (method, params) = match &event {
                TunnelEvent::Data(data) => (
                    "tunnel/data",
                    json!({ "tunnel_id": id, "b64": b64_encode(data) }),
                ),
                TunnelEvent::Credit(n) => ("tunnel/credit", json!({ "tunnel_id": id, "bytes": n })),
                TunnelEvent::Closed(reason) => {
                    ("tunnel/close", json!({ "tunnel_id": id, "reason": reason }))
                }
            };
            let closed = matches!(event, TunnelEvent::Closed(_));
            if ctl_rpc.notify(method, params).await.is_err() || closed {
                break;
            }
        }
    });
}

/// Builds the audit `detail` object for a ctl request (never includes secrets).
pub(super) fn ctl_audit_detail(method: &str, params: &Value) -> Value {
    let text = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(|s| Value::String(truncate_detail(&redact_secrets(s))))
            .unwrap_or(Value::Null)
    };
    match method {
        "fleet/exec" => json!({
            "command": text("command"),
            "cwd": text("cwd"),
            "timeout_ms": params.get("timeout_ms").cloned().unwrap_or(Value::Null),
        }),
        "fleet/tool" => json!({
            "tool": text("name"),
            "arguments": params
                .get("arguments")
                .map(|a| Value::String(truncate_detail(&redact_secrets(&a.to_string()))))
                .unwrap_or(Value::Null),
        }),
        // Never record the raw single-use `dispatch_id` capability in audit logs.
        "fleet/tool_bound" => json!({ "bound": true }),
        "fleet/prompt" => json!({
            "prompt": text("prompt"),
            "backend": text("backend"),
            "model": text("model"),
            "reasoning": text("reasoning"),
        }),
        "fleet/cancel" => json!({ "task_id": text("task_id") }),
        _ => Value::Null,
    }
}

pub(super) async fn handle_ctl_request(
    req: IncomingRequest,
    state: Arc<FleetState>,
    ctl_rpc: RpcClient,
    ctl_conn_id: u64,
    actor: AuditActor,
    scope: Option<TokenScope>,
) {
    if req.method.starts_with("main/") {
        handle_ctl_main(req, state, ctl_rpc, actor, scope).await;
        return;
    }
    let action_denied = scope_check_action(scope.as_ref(), &req.method, &req.params);
    let is_files = req.method.starts_with("fleet/files_");
    let audited = matches!(
        req.method.as_str(),
        "fleet/exec" | "fleet/tool" | "fleet/tool_bound" | "fleet/prompt" | "fleet/cancel"
    );
    let action = req.method.replace('/', ".");
    let target = req
        .params
        .get("selector")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let detail = if audited {
        ctl_audit_detail(&req.method, &req.params)
    } else {
        Value::Null
    };
    let started = Instant::now();
    let result = if let (Some(denied), false) = (action_denied.clone(), is_files) {
        Err(denied)
    } else {
        match req.method.as_str() {
            "fleet/files_list" | "fleet/files_stat" | "fleet/files_read" | "fleet/files_write" => {
                handle_ctl_files(&req, &state, scope.as_ref(), &actor, action_denied).await
            }
            "fleet/files_copy" => {
                handle_ctl_files_copy(&req.params, &state, scope.as_ref(), &actor).await
            }
            "fleet/list" => handle_ctl_list(&req.params, &state, scope.as_ref()),
            "fleet/exec" | "fleet/tool" => {
                handle_ctl_tool_fanout(
                    &req,
                    Arc::clone(&state),
                    ctl_rpc.clone(),
                    scope.as_ref(),
                    &actor,
                )
                .await
            }
            "fleet/tool_bound" => {
                handle_ctl_tool_bound(&req, Arc::clone(&state), ctl_rpc.clone(), &actor).await
            }
            "fleet/prompt" => {
                handle_ctl_prompt(
                    &req.params,
                    Arc::clone(&state),
                    ctl_rpc.clone(),
                    ctl_conn_id,
                    scope.as_ref(),
                    PromptStartAudit {
                        actor: actor.clone(),
                        target: target.clone(),
                        detail: detail.clone(),
                    },
                )
                .await
            }
            "fleet/cancel" => handle_ctl_cancel(
                &req.params,
                &state,
                scope.as_ref(),
                actor.token_id.as_deref(),
            ),
            "fleet/approve" => handle_ctl_approve(&req.params, &state, ctl_conn_id, actor.clone()),
            other => Err((
                ERR_METHOD_NOT_FOUND,
                format!("unknown fleet method `{other}`"),
            )),
        }
    };

    if audited {
        let mut detail = detail;
        if let Some(obj) = detail.as_object_mut() {
            obj.insert(
                "duration_ms".to_string(),
                json!(started.elapsed().as_millis() as u64),
            );
            if let Ok(val) = &result {
                // The matched worker ids are hoisted to `detail.workers` so they are
                // easy to query; the rest of the summary stays under `detail.result`.
                let mut summary = val.clone();
                if let Some(workers) = summary.as_object_mut().and_then(|o| o.remove("workers")) {
                    obj.insert("workers".to_string(), workers);
                }
                obj.insert("result".to_string(), summary);
            }
        }
        match &result {
            Ok(_) => state.audit.ok(&action, actor, target, detail),
            Err((code, msg)) if *code == ERR_DENIED => {
                state
                    .audit
                    .denied(&action, actor, target, detail, redact_secrets(msg))
            }
            Err((_, msg)) => state
                .audit
                .error(&action, actor, target, detail, redact_secrets(msg)),
        }
    }

    match result {
        Ok(val) => {
            let _ = req.responder.ok(val).await;
        }
        Err((code, msg)) => {
            let _ = req.responder.err(code, msg).await;
        }
    }
}

/// `main/*`: a ctl token whose scope explicitly lists `main` attaches to the Main Agent. It
/// acts at operator level and can neither claim secrets nor resolve scope escalations.
pub(super) async fn handle_ctl_main(
    req: IncomingRequest,
    state: Arc<FleetState>,
    ctl_rpc: RpcClient,
    actor: AuditActor,
    scope: Option<TokenScope>,
) {
    let method = req.method.clone();
    let params = req.params.clone();
    let permitted = scope
        .as_ref()
        .is_some_and(|s| s.actions.iter().any(|a| a == "main"));
    let result: std::result::Result<Value, (i64, String)> = 'run: {
        if !permitted {
            state.audit.denied(
                &method.replace('/', "."),
                actor.clone(),
                None,
                json!({}),
                "token scope does not list `main`".to_string(),
            );
            break 'run Err((ERR_DENIED, "token scope does not list `main`".into()));
        }
        let Some(hub) = state.main_hub() else {
            break 'run Err((ERR_DENIED, "the Main Agent is not running".into()));
        };
        let principal = crate::admin::auth::AdminPrincipal {
            level: crate::fleet::tokens::AdminLevel::Operator,
            token_id: actor.token_id.clone().unwrap_or_default(),
            token_name: actor.token_name.clone().unwrap_or_default(),
        };
        match method.as_str() {
            "main/attach" => {
                let since = params.get("since").and_then(Value::as_u64);
                let (backlog, mut rx) = hub.subscribe(since);
                let status = hub.status();
                tokio::spawn(async move {
                    for ev in backlog {
                        if ctl_rpc.notify("main/event", json!(ev)).await.is_err() {
                            return;
                        }
                    }
                    loop {
                        match rx.recv().await {
                            Ok(ev) => {
                                if ctl_rpc.notify("main/event", json!(ev)).await.is_err() {
                                    return;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => return,
                        }
                    }
                });
                Ok(json!({ "attached": true, "status": status }))
            }
            "main/prompt" => {
                let text = params.get("text").and_then(Value::as_str).unwrap_or("");
                let mode_raw = params
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("queue");
                match harness_core::inbox::InboxKind::parse_mode(mode_raw) {
                    Err(e) => Err((ERR_INVALID_PARAMS, e)),
                    Ok(kind) => hub
                        .prompt_with_mode(text, Vec::new(), principal, "ctl", None, kind)
                        .await
                        .map(|outcome| match outcome {
                            crate::main_agent::PromptOutcome::Started => {
                                json!({ "accepted": true, "queued": false })
                            }
                            crate::main_agent::PromptOutcome::Queued { id, position, kind } => {
                                json!({
                                    "accepted": true,
                                    "queued": true,
                                    "id": id,
                                    "position": position,
                                    "mode": kind.as_str(),
                                })
                            }
                        })
                        .map_err(|e| match e {
                            crate::main_agent::PromptError::Busy => {
                                (ERR_WORKER_BUSY, e.to_string())
                            }
                            crate::main_agent::PromptError::Invalid(msg) => {
                                (ERR_INVALID_PARAMS, msg)
                            }
                        }),
                }
            }
            "main/cancel" => Ok(json!({ "cancelled": hub.cancel().await })),
            "main/approve" => {
                let req_id = params.get("req_id").and_then(Value::as_str).unwrap_or("");
                let allow = params.get("allow").and_then(Value::as_bool) == Some(true);
                match hub.approve(req_id, allow, &principal, "ctl") {
                    crate::admin::agent::ApproveOutcome::Resolved => {
                        Ok(json!({ "resolved": true }))
                    }
                    crate::admin::agent::ApproveOutcome::Unknown => {
                        Ok(json!({ "resolved": false }))
                    }
                    crate::admin::agent::ApproveOutcome::Forbidden { required } => {
                        Err((ERR_DENIED, format!("this approval requires {required}")))
                    }
                }
            }
            "main/history" => {
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100)
                    .min(500) as usize;
                Ok(json!({ "entries": hub.history(limit) }))
            }
            other => Err((
                ERR_METHOD_NOT_FOUND,
                format!("unknown main method `{other}`"),
            )),
        }
    };
    let _ = match result {
        Ok(val) => req.responder.ok(val).await,
        Err((code, msg)) => req.responder.err(code, msg).await,
    };
}

pub(super) async fn handle_ctl_prompt(
    params: &Value,
    state: Arc<FleetState>,
    ctl_rpc: RpcClient,
    ctl_conn_id: u64,
    scope: Option<&TokenScope>,
    start_audit: PromptStartAudit,
) -> std::result::Result<Value, (i64, String)> {
    let actor = start_audit.actor.clone();
    let req = PromptRequest::from_params(params)?;
    let mut handle = state
        .start_prompt(&req, TaskOwner::Ctl(ctl_conn_id), scope, Some(start_audit))
        .await?;
    let task_id = handle.task_id.clone();
    let mut rec = TaskRecord::start(
        &task_id,
        TaskKind::Prompt,
        TaskActor::from_audit("ctl", &actor),
        &req.selector,
        &req.prompt,
        prompt_params_json(
            req.backend.as_deref(),
            req.model.as_deref(),
            req.reasoning.as_deref(),
            req.timeout_secs,
            req.show_thoughts,
            req.resume_session.as_deref(),
        ),
    );
    rec.workers = vec![handle.worker_id.clone()];
    state.history.insert(rec);

    let mut events_rx = handle.take_events();
    let fwd_task_id = task_id.clone();
    let fwd_worker_id = handle.worker_id.clone();
    let fwd_history = Arc::clone(&state.history);
    let agent_tail = Arc::new(std::sync::Mutex::new(String::new()));
    let fwd_tail = Arc::clone(&agent_tail);
    let mut fwd_handle = tokio::spawn(async move {
        let mut seq: u64 = 1;
        while let Some(ev) = events_rx.recv().await {
            if let Some(text) = extract_agent_text(&ev) {
                fwd_history.append_output(&fwd_task_id, text.as_bytes());
                let mut g = fwd_tail.lock().expect("agent tail lock poisoned");
                push_tail_chars(&mut g, text, TASK_SUMMARY_MAX_CHARS);
            }
            let _ = ctl_rpc
                .notify(
                    "fleet/event",
                    json!({
                        "task_id": fwd_task_id,
                        "worker": fwd_worker_id,
                        "seq": seq,
                        "event": ev,
                    }),
                )
                .await;
            seq += 1;
        }
    });
    let res = handle.wait().await;
    let grace = if res.is_ok() {
        Duration::from_secs(2)
    } else {
        Duration::from_millis(200)
    };
    if tokio::time::timeout(grace, &mut fwd_handle).await.is_err() {
        fwd_handle.abort();
    }
    let summary = agent_tail.lock().expect("agent tail lock poisoned").clone();
    let (status, stop_reason, error) = match &res {
        Ok(val) => {
            let sr = val
                .get("stop_reason")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let err = val
                .get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            (prompt_task_status(sr.as_deref(), err.as_deref()), sr, err)
        }
        Err((code, msg)) => {
            if *code == ERR_TIMEOUT {
                ("timeout", Some("timeout".to_string()), Some(msg.clone()))
            } else {
                ("error", Some("error".to_string()), Some(msg.clone()))
            }
        }
    };
    state.history.finish(&task_id, status, |rec| {
        rec.stop_reason = stop_reason;
        rec.error = error;
        rec.summary = summary;
    });
    res
}

pub(super) fn handle_ctl_cancel(
    params: &Value,
    state: &FleetState,
    scope: Option<&TokenScope>,
    caller_token_id: Option<&str>,
) -> std::result::Result<Value, (i64, String)> {
    let parsed: CancelTaskParams = serde_json::from_value(params.clone())
        .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid cancel params: {e}")))?;
    // G12: a ctl token may only cancel tasks it (its token) started.
    let cancelled = state.cancel_task(
        &parsed.task_id,
        CancelAuthority::Ctl,
        scope,
        None,
        caller_token_id,
    )?;
    Ok(json!({ "cancelled": cancelled }))
}

#[derive(serde::Deserialize)]
pub(super) struct CtlApproveParams {
    approval_id: String,
    allow: bool,
}

pub(super) fn handle_ctl_approve(
    params: &Value,
    state: &FleetState,
    ctl_conn_id: u64,
    actor: AuditActor,
) -> std::result::Result<Value, (i64, String)> {
    let parsed: CtlApproveParams = serde_json::from_value(params.clone())
        .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid approve params: {e}")))?;
    if parsed.approval_id.trim().is_empty() {
        return Err((ERR_INVALID_PARAMS, "missing `approval_id`".to_string()));
    }
    let resolved = state.resolve_approval(
        &parsed.approval_id,
        parsed.allow,
        ApprovalAuthority::Ctl(ctl_conn_id),
        actor,
    )?;
    Ok(json!({ "resolved": resolved }))
}
