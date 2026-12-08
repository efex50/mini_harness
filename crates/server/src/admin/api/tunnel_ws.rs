use super::*;

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TunnelBody {
    worker: String,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    record: bool,
}

pub(super) fn parse_tunnel_body(req: &HttpRequest) -> Result<TunnelBody, HttpResponse> {
    let body: TunnelBody = serde_json::from_slice(&req.body)
        .map_err(|_| HttpResponse::error_json(400, "invalid JSON body (worker, port)"))?;
    if validate_worker_id(&body.worker).is_err() || body.port == Some(0) {
        return Err(HttpResponse::error_json(400, "invalid worker or port"));
    }
    Ok(body)
}

/// The Origin the WebSocket upgrade must present: the caller's, else the panel's own.
pub(super) fn ticket_origin(app: &AdminAppState, req: &HttpRequest) -> String {
    req.header("origin").map_or_else(
        || format!("{}://{}", app.scheme, req.header("host").unwrap_or("")),
        |o| o.trim().to_string(),
    )
}

pub(super) fn issue_tunnel_ticket(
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
pub(super) async fn handle_tunnel_create(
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
pub(super) fn handle_screen_ticket(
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
pub(super) fn ws_access_line(req: &HttpRequest, peer: SocketAddr, outcome: &str) -> String {
    format!("[admin] {} {} from {peer}: {outcome}", req.method, req.path)
}

pub(super) async fn reject_tunnel_ws<W: AsyncWrite + Unpin>(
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
pub(super) async fn handle_tunnel_ws<R, W>(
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
