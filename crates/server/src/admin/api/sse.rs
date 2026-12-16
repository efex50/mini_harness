use super::*;
use harness_core::fleet::redact::redact_secrets;
use harness_wire::fleet_alert::{FleetAlert, kinds};

/// Authenticates an SSE request, charges 1 token on connect, and enforces the RBAC table.
fn authorize_sse(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
) -> Result<AdminIdentity, HttpResponse> {
    let identity = match app.auth.authenticate_request(req, app.scheme, peer) {
        Ok(i) => i,
        Err(AuthFailure::Unauthorized(m)) => return Err(HttpResponse::error_json(401, m)),
        Err(AuthFailure::Forbidden(m)) => return Err(HttpResponse::error_json(403, m)),
        Err(AuthFailure::RateLimited) => {
            return Err(HttpResponse::error_json(429, "too many attempts"));
        }
    };
    if app.rate_limiter.is_enabled()
        && let RateLimitDecision::Limited { retry_after_secs } = app
            .rate_limiter
            .check(&identity.principal.token_id, COST_STANDARD)
    {
        app.core.audit.denied_coalesced(
            "admin.rate_limited",
            admin_actor(&identity, peer),
            peer.ip(),
            json!({
                "method": req.method,
                "path": req.path,
                "cost": COST_STANDARD,
                "retry_after": retry_after_secs,
            }),
            "rate limit exceeded".to_string(),
        );
        return Err(HttpResponse::json(
            429,
            &json!({
                "error": "rate limit exceeded",
                "retry_after": retry_after_secs,
            }),
        )
        .header("Retry-After", retry_after_secs.to_string())
        .header("X-RateLimit-Remaining", "0"));
    }
    let needed = required_level(&req.method, &req.path);
    if identity.principal.level < needed {
        return Err(HttpResponse::error_json(
            403,
            &format!("insufficient role: requires {needed}"),
        ));
    }
    rmm_api::scope_gate(app, req, identity)
}

/// JSON form of [`project_fleet_alert`] (`{ kind, title, body, tag, worker_id?, ts_ms? }`),
/// used for the SSE `alert` frame. Going through a `Value` keeps the key order (sorted) that the
/// frame has always had.
pub(super) fn sanitize_fleet_alert(
    ev: &FleetEvent,
    allowed: Option<&HashSet<String>>,
    level: AdminLevel,
) -> Option<Value> {
    project_fleet_alert(ev, allowed, level).and_then(|a| serde_json::to_value(a).ok())
}

/// Maps a [`FleetEvent`] to a strictly sanitized public [`FleetAlert`] for fleet
/// notifications.
///
/// Contains NO command strings, file paths, stdout/stderr, prompt text, token secrets, or
/// peer IPs. Enforces worker scope (`allowed_workers`) and drops `token.expiring` /
/// `enrollment.pending` for scoped or non-Admin principals.
pub(super) fn project_fleet_alert(
    ev: &FleetEvent,
    allowed: Option<&HashSet<String>>,
    level: AdminLevel,
) -> Option<FleetAlert> {
    let safe_id = |raw: &str| -> String {
        raw.chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
            .take(64)
            .collect()
    };
    let in_scope = |wid: &str| allowed.is_none_or(|a| a.contains(wid));

    match ev {
        FleetEvent::RmmAlert { event, data, ts_ms } => match event.as_str() {
            kinds::WORKER_OFFLINE => {
                let wid = data.get("worker").and_then(Value::as_str)?;
                if !in_scope(wid) {
                    return None;
                }
                let sid = safe_id(wid);
                Some(FleetAlert {
                    kind: kinds::WORKER_OFFLINE.to_string(),
                    title: "Worker offline".to_string(),
                    body: format!("Worker {sid} went offline"),
                    tag: format!("worker.offline:{sid}"),
                    worker_id: Some(sid),
                    ts_ms: Some(*ts_ms),
                })
            }
            kinds::DISK_HIGH => {
                let wid = data.get("worker").and_then(Value::as_str)?;
                if !in_scope(wid) {
                    return None;
                }
                let sid = safe_id(wid);
                let body = match data.get("disk_pct").and_then(Value::as_f64) {
                    Some(pct) if pct.is_finite() => format!(
                        "Worker {sid} disk usage at {}%",
                        pct.clamp(0.0, 100.0).round() as u64
                    ),
                    _ => format!("Worker {sid} disk usage high"),
                };
                Some(FleetAlert {
                    kind: kinds::DISK_HIGH.to_string(),
                    title: "High disk usage".to_string(),
                    body,
                    tag: format!("disk.high:{sid}"),
                    worker_id: Some(sid),
                    ts_ms: Some(*ts_ms),
                })
            }
            kinds::TASK_FAILED => {
                let single_wid = data.get("worker").and_then(Value::as_str);
                let matched_wid: Option<String> = if let Some(w) = single_wid {
                    if !in_scope(w) {
                        return None;
                    }
                    Some(safe_id(w))
                } else if let Some(arr) = data.get("workers").and_then(Value::as_array) {
                    let visible: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|w| in_scope(w))
                        .map(safe_id)
                        .collect();
                    if allowed.is_some() && visible.is_empty() {
                        return None;
                    }
                    visible.into_iter().next()
                } else if allowed.is_some() {
                    return None;
                } else {
                    None
                };
                let ref_id = data
                    .get("task_id")
                    .or_else(|| data.get("job_id"))
                    .and_then(Value::as_str)
                    .map(safe_id)
                    .filter(|s| !s.is_empty());
                let body = match (&matched_wid, &ref_id) {
                    (Some(w), Some(id)) => format!("Task {id} failed on worker {w}"),
                    (Some(w), None) => format!("Task failed on worker {w}"),
                    (None, Some(id)) => format!("Task {id} failed"),
                    (None, None) => "Task failed".to_string(),
                };
                let tag = ref_id
                    .as_deref()
                    .or(matched_wid.as_deref())
                    .map(|s| format!("task.failed:{s}"))
                    .unwrap_or_else(|| "task.failed".to_string());
                Some(FleetAlert {
                    kind: kinds::TASK_FAILED.to_string(),
                    title: "Task failed".to_string(),
                    body,
                    tag,
                    worker_id: matched_wid,
                    ts_ms: Some(*ts_ms),
                })
            }
            kinds::TASK_INTERRUPTED => {
                let wid = data.get("worker").and_then(Value::as_str)?;
                if !in_scope(wid) {
                    return None;
                }
                let sid = safe_id(wid);
                Some(FleetAlert {
                    kind: kinds::TASK_INTERRUPTED.to_string(),
                    title: "Task interrupted".to_string(),
                    body: format!("Task interrupted on worker {sid}"),
                    tag: format!("task.interrupted:{sid}"),
                    worker_id: Some(sid),
                    ts_ms: Some(*ts_ms),
                })
            }
            kinds::TOKEN_EXPIRING => {
                if allowed.is_some() || level < AdminLevel::Admin {
                    return None;
                }
                let tid = data
                    .get("token_id")
                    .and_then(Value::as_str)
                    .map(safe_id)
                    .unwrap_or_default();
                let name = data
                    .get("name")
                    .and_then(Value::as_str)
                    .map(safe_id)
                    .unwrap_or_else(|| tid.clone());
                let body = if tid.is_empty() {
                    "An access token is expiring soon".to_string()
                } else {
                    format!("Token {name} ({tid}) is expiring soon")
                };
                Some(FleetAlert {
                    kind: kinds::TOKEN_EXPIRING.to_string(),
                    title: "Token expiring soon".to_string(),
                    body,
                    tag: format!("token.expiring:{tid}"),
                    worker_id: None,
                    ts_ms: Some(*ts_ms),
                })
            }
            other => {
                let wid = data.get("worker").and_then(Value::as_str);
                if allowed.is_some() && wid.is_none_or(|w| !in_scope(w)) {
                    return None;
                }
                let kind = safe_id(other);
                let sid = wid.map(safe_id);
                let body = match &sid {
                    Some(w) => format!("Alert {kind} on worker {w}"),
                    None => format!("Fleet alert: {kind}"),
                };
                let tag = format!("alert:{kind}");
                Some(FleetAlert {
                    kind,
                    title: "Fleet alert".to_string(),
                    body,
                    tag,
                    worker_id: sid,
                    ts_ms: Some(*ts_ms),
                })
            }
        },
        FleetEvent::WorkerApprovalRequested {
            approval_id,
            worker_id,
            created_ms,
            ..
        } => {
            if !in_scope(worker_id) {
                return None;
            }
            let wid = safe_id(worker_id);
            let aid = safe_id(approval_id);
            Some(FleetAlert {
                kind: kinds::APPROVAL_REQUESTED.to_string(),
                title: "Approval requested".to_string(),
                body: format!("Worker {wid} is awaiting approval ({aid})"),
                tag: format!("approval:{aid}"),
                worker_id: Some(wid),
                ts_ms: Some(*created_ms),
            })
        }
        FleetEvent::EnrollmentPending {
            worker_id, ts_ms, ..
        } => {
            if allowed.is_some() || level < AdminLevel::Admin {
                return None;
            }
            let wid = safe_id(worker_id);
            Some(FleetAlert {
                kind: kinds::ENROLLMENT_PENDING.to_string(),
                title: "Worker enrollment pending".to_string(),
                body: format!("Worker {wid} is awaiting enrollment approval"),
                tag: format!("enrollment:{wid}"),
                worker_id: Some(wid),
                ts_ms: Some(*ts_ms),
            })
        }
        FleetEvent::ProvisionRequested { id, .. } => {
            if allowed.is_some() || level < AdminLevel::Admin {
                return None;
            }
            let id = safe_id(id);
            Some(FleetAlert {
                kind: kinds::PROVISION_REQUESTED.to_string(),
                title: "Provision request".to_string(),
                body: format!("Request {id} is awaiting approval"),
                tag: format!("provision:{id}"),
                worker_id: None,
                ts_ms: None,
            })
        }
        FleetEvent::PairingPending {
            pair_id,
            fingerprint,
            hostname,
            ts_ms,
            ..
        } => {
            if allowed.is_some() || level < AdminLevel::Admin {
                return None;
            }
            let pid = safe_id(pair_id);
            let fp = safe_id(fingerprint);
            let host = safe_id(hostname);
            Some(FleetAlert {
                kind: kinds::PAIRING_PENDING.to_string(),
                title: "Worker pairing pending".to_string(),
                body: format!("Host {host} ({fp}) is awaiting pairing approval"),
                tag: format!("pairing:{pid}"),
                worker_id: None,
                ts_ms: Some(*ts_ms),
            })
        }
        FleetEvent::WorkerApprovalResolved { .. }
        | FleetEvent::EnrollmentResolved { .. }
        | FleetEvent::PairingResolved { .. }
        | FleetEvent::ProvisionResolved { .. } => None,
    }
}

pub(super) async fn handle_fleet_sse<W: AsyncWrite + Unpin>(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    writer: &mut W,
) {
    let identity = match authorize_sse(app, req, peer) {
        Ok(i) => i,
        Err(resp) => {
            let _ = resp.write_to(writer).await;
            return;
        }
    };

    if write_sse_headers(writer).await.is_err() {
        return;
    }

    let mut rx = app.core.subscribe_events();
    let mut fleet_rx = app.core.subscribe_fleet_events();
    let mut fleet_open = true;
    let start = tokio::time::Instant::now() + SSE_KEEPALIVE_INTERVAL;
    let mut ping_tick = tokio::time::interval_at(start, SSE_KEEPALIVE_INTERVAL);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut auth_tick = tokio::time::interval(SSE_REVALIDATE_INTERVAL);
    auth_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(ev) => {
                        if matches!(ev, ConnEvent::TokenChanged { .. })
                            && !app.auth.identity_still_valid(&identity)
                        {
                            break;
                        }
                        let event_name = match &ev {
                            ConnEvent::Connected(_) | ConnEvent::Disconnected { .. } => "conn",
                            ConnEvent::TokenChanged { .. } => "token",
                        };
                        let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_string());
                        let frame = format_sse_event(None, Some(event_name), &data);
                        if writer.write_all(frame.as_bytes()).await.is_err() {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_))
                    | Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            fleet_res = fleet_rx.recv(), if fleet_open => {
                match fleet_res {
                    Ok(fleet_ev) => {
                        let allowed = rmm_api::allowed_workers(app, &identity, AdminLevel::Viewer);
                        if let Some(payload) = sanitize_fleet_alert(
                            &fleet_ev,
                            allowed.as_ref(),
                            identity.principal.level,
                        ) {
                            let data = payload.to_string();
                            let frame = format_sse_event(None, Some("alert"), &data);
                            if writer.write_all(frame.as_bytes()).await.is_err() {
                                break;
                            }
                            if writer.flush().await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        fleet_open = false;
                    }
                }
            }
            _ = auth_tick.tick() => {
                if !app.auth.identity_still_valid(&identity) {
                    break;
                }
            }
            _ = ping_tick.tick() => {
                if !app.auth.identity_still_valid(&identity) {
                    break;
                }
                if writer.write_all(b": ping\n\n").await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
        }
    }
}

pub(super) async fn handle_agent_sse<W: AsyncWrite + Unpin>(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    writer: &mut W,
) {
    let identity = match authorize_sse(app, req, peer) {
        Ok(i) => i,
        Err(resp) => {
            let _ = resp.write_to(writer).await;
            return;
        }
    };

    let last_event_id = req
        .header("last-event-id")
        .and_then(|s| s.trim().parse::<u64>().ok());
    let (backlog, mut rx) = app
        .agent
        .subscribe_for(identity.principal.level, last_event_id);

    if write_sse_headers(writer).await.is_err() {
        return;
    }

    for ev in &backlog {
        if write_agent_sse_event(writer, ev, identity.principal.level)
            .await
            .is_err()
        {
            return;
        }
    }
    if !backlog.is_empty() && writer.flush().await.is_err() {
        return;
    }

    let start = tokio::time::Instant::now() + SSE_KEEPALIVE_INTERVAL;
    let mut ping_tick = tokio::time::interval_at(start, SSE_KEEPALIVE_INTERVAL);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut auth_tick = tokio::time::interval(SSE_REVALIDATE_INTERVAL);
    auth_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut fleet_rx = app.core.subscribe_events();

    loop {
        tokio::select! {
            fleet_ev = fleet_rx.recv() => {
                match fleet_ev {
                    Ok(ConnEvent::TokenChanged { .. })
                    | Err(broadcast::error::RecvError::Lagged(_)) => {
                        if !app.auth.identity_still_valid(&identity) {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = auth_tick.tick() => {
                if !app.auth.identity_still_valid(&identity) {
                    break;
                }
            }
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(ev) => {
                        if write_agent_sse_event(writer, &ev, identity.principal.level)
                            .await
                            .is_err()
                        {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_))
                    | Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ping_tick.tick() => {
                if !app.auth.identity_still_valid(&identity) {
                    break;
                }
                if writer.write_all(b": ping\n\n").await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
        }
    }
}

pub(super) async fn write_agent_sse_event<W: AsyncWrite + Unpin>(
    writer: &mut W,
    ev: &AdminAgentEvent,
    level: AdminLevel,
) -> std::io::Result<()> {
    let mut payload = ev.payload.clone();
    // G1: redact any legacy token-secret event for every subscriber.
    if payload.get("kind").and_then(Value::as_str) == Some("token_secret")
        && let Some(obj) = payload.as_object_mut()
    {
        obj.remove("secret");
        obj.insert("redacted".to_string(), Value::Bool(true));
    }
    // G9: Viewer connections must not see command text / output summaries / approval args.
    // Blocklist covers the keys used across AdminAgentEvent payload variants (neon
    // review): streaming deltas, errors, prompts, tool arguments/titles and messages all
    // can carry worker/agent content.
    if level == AdminLevel::Viewer
        && let Some(obj) = payload.as_object_mut()
    {
        for key in [
            "summary",
            "args",
            "output",
            "text",
            "title",
            "error",
            "delta",
            "prompt",
            "arguments",
            "message",
            "detail",
            "reason",
            "command",
        ] {
            if obj.contains_key(key) {
                obj.insert(key.to_string(), Value::String(REDACTED_MARKER.to_string()));
            }
        }
    }
    redact_payload(&mut payload);
    let redacted_ev = AdminAgentEvent {
        id: ev.id,
        ts_ms: ev.ts_ms,
        turn: ev.turn,
        payload,
    };
    let data = serde_json::to_string(&redacted_ev).unwrap_or_else(|_| "{}".to_string());
    let frame = format_sse_event(Some(ev.id), None, &data);
    writer.write_all(frame.as_bytes()).await
}

fn redact_payload(value: &mut Value) {
    match value {
        Value::String(text) => *text = redact_secrets(text),
        Value::Array(items) => items.iter_mut().for_each(redact_payload),
        Value::Object(fields) => fields.values_mut().for_each(redact_payload),
        _ => {}
    }
}

pub(super) fn parse_worker_last_event_id(s: &str) -> Option<(u64, u64)> {
    let (epoch, seq) = s.trim().split_once(':')?;
    Some((epoch.parse::<u64>().ok()?, seq.parse::<u64>().ok()?))
}

pub(super) async fn handle_worker_sse<W: AsyncWrite + Unpin>(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    worker_id: &str,
    writer: &mut W,
) {
    let identity = match authorize_sse(app, req, peer) {
        Ok(i) => i,
        Err(resp) => {
            let _ = resp.write_to(writer).await;
            return;
        }
    };

    if let Err(err) = validate_worker_id(worker_id) {
        let _ = HttpResponse::error_json(400, &format!("invalid worker id: {err}"))
            .write_to(writer)
            .await;
        return;
    }

    let last_event = req
        .header("last-event-id")
        .and_then(parse_worker_last_event_id);
    let (backlog, mut rx) = app.workers.subscribe(worker_id, last_event);

    if write_sse_headers(writer).await.is_err() {
        return;
    }

    for ev in &backlog {
        if write_worker_sse_event(writer, ev).await.is_err() {
            return;
        }
    }
    if !backlog.is_empty() && writer.flush().await.is_err() {
        return;
    }

    let start = tokio::time::Instant::now() + SSE_KEEPALIVE_INTERVAL;
    let mut ping_tick = tokio::time::interval_at(start, SSE_KEEPALIVE_INTERVAL);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut auth_tick = tokio::time::interval(SSE_REVALIDATE_INTERVAL);
    auth_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut fleet_rx = app.core.subscribe_events();

    loop {
        tokio::select! {
            fleet_ev = fleet_rx.recv() => {
                match fleet_ev {
                    Ok(ConnEvent::TokenChanged { .. })
                    | Err(broadcast::error::RecvError::Lagged(_)) => {
                        if !app.auth.identity_still_valid(&identity) {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = auth_tick.tick() => {
                if !app.auth.identity_still_valid(&identity) {
                    break;
                }
            }
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(ev) => {
                        if write_worker_sse_event(writer, &ev).await.is_err() {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_))
                    | Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ping_tick.tick() => {
                if !app.auth.identity_still_valid(&identity) {
                    break;
                }
                if writer.write_all(b": ping\n\n").await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
        }
    }
}

pub(super) async fn write_worker_sse_event<W: AsyncWrite + Unpin>(
    writer: &mut W,
    ev: &WorkerStreamEvent,
) -> std::io::Result<()> {
    let data = serde_json::to_string(ev).unwrap_or_else(|_| "{}".to_string());
    let id_str = (ev.seq > 0).then(|| format!("{}:{}", ev.epoch, ev.seq));
    let frame = format_sse_event_str(id_str.as_deref(), None, &data);
    writer.write_all(frame.as_bytes()).await
}

pub(super) async fn handle_bulk_sse<W: AsyncWrite + Unpin>(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    bulk_id: &str,
    writer: &mut W,
) {
    let identity = match authorize_sse(app, req, peer) {
        Ok(i) => i,
        Err(resp) => {
            let _ = resp.write_to(writer).await;
            return;
        }
    };

    let last_seq = req
        .header("last-event-id")
        .and_then(|s| s.trim().parse::<u64>().ok());
    let Some((backlog, mut rx)) = app.bulk.subscribe(bulk_id, last_seq) else {
        let _ = HttpResponse::error_json(404, &format!("bulk exec `{bulk_id}` not found"))
            .write_to(writer)
            .await;
        return;
    };

    if write_sse_headers(writer).await.is_err() {
        return;
    }

    for ev in &backlog {
        if write_bulk_sse_event(writer, ev).await.is_err() {
            return;
        }
    }
    if !backlog.is_empty() && writer.flush().await.is_err() {
        return;
    }

    let start = tokio::time::Instant::now() + SSE_KEEPALIVE_INTERVAL;
    let mut ping_tick = tokio::time::interval_at(start, SSE_KEEPALIVE_INTERVAL);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut auth_tick = tokio::time::interval(SSE_REVALIDATE_INTERVAL);
    auth_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut fleet_rx = app.core.subscribe_events();

    loop {
        tokio::select! {
            fleet_ev = fleet_rx.recv() => {
                match fleet_ev {
                    Ok(ConnEvent::TokenChanged { .. })
                    | Err(broadcast::error::RecvError::Lagged(_)) => {
                        if !app.auth.identity_still_valid(&identity) {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = auth_tick.tick() => {
                if !app.auth.identity_still_valid(&identity) {
                    break;
                }
            }
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(ev) => {
                        if write_bulk_sse_event(writer, &ev).await.is_err() {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_))
                    | Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ping_tick.tick() => {
                if !app.auth.identity_still_valid(&identity) {
                    break;
                }
                if writer.write_all(b": ping\n\n").await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
        }
    }
}

pub(super) async fn write_bulk_sse_event<W: AsyncWrite + Unpin>(
    writer: &mut W,
    ev: &BulkStreamEvent,
) -> std::io::Result<()> {
    let data = serde_json::to_string(ev).unwrap_or_else(|_| "{}".to_string());
    let frame = format_sse_event((ev.seq > 0).then_some(ev.seq), None, &data);
    writer.write_all(frame.as_bytes()).await
}
