use super::*;

pub(super) fn handle_shell_ticket(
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

pub(super) enum ShellAuthContext {
    Bearer(AdminIdentity),
    Ticket(TicketGrant),
}

pub(super) fn shell_auth_still_valid(auth: &AdminAuth, ctx: &ShellAuthContext) -> bool {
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

pub(super) fn shell_mode_open_action(mode: &ShellTicketMode) -> &'static str {
    match mode {
        ShellTicketMode::Open => "shell.open",
        ShellTicketMode::Reattach(_) => "shell.reattach",
        ShellTicketMode::Shadow(_) => "shell.shadow.open",
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn reject_shell_open<W: AsyncWrite + Unpin>(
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

pub(super) async fn handle_worker_shell<R, W>(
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

pub(super) enum ShellWsEnd {
    Detached(String),
    Closed(String),
}

pub(super) async fn detach_or_close_shell(app: &AdminAppState, shell_id: &str) -> bool {
    if app.core.fleet.detach_shell(shell_id) {
        true
    } else {
        app.core.fleet.close_shell(shell_id).await;
        false
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_primary_shell_ws<R, W>(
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
pub(super) async fn run_shadow_shell_ws<R, W>(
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
