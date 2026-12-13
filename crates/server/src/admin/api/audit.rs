use super::*;

/// Audit actor for an authenticated admin request: channel, token id/name and admin level.
pub(super) fn admin_actor(identity: &AdminIdentity, peer: SocketAddr) -> AuditActor {
    let role = match identity.kind {
        AuthKind::Bearer => "admin_bearer",
        AuthKind::Cookie { .. } => "admin_web",
    };
    principal_actor(role, &identity.principal, peer)
}

pub(super) fn principal_actor(
    role: &str,
    principal: &AdminPrincipal,
    peer: SocketAddr,
) -> AuditActor {
    AuditActor::new(role)
        .token(principal.token_id.clone(), principal.token_name.clone())
        .admin_level(principal.level.as_str())
        .peer(peer)
}

/// Maps an admin HTTP request to a dotted audit action name.
pub(super) fn admin_audit_action(method: &str, path: &str) -> (String, Option<String>) {
    let segs: Vec<&str> = path
        .trim_start_matches("/api/")
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    match segs.as_slice() {
        ["tunnels"] if method == "POST" => ("tunnel.request".to_string(), None),
        ["tunnels", kind @ ("vnc" | "rdp")] if method == "POST" => {
            (format!("tunnel.{kind}.ticket"), None)
        }
        ["tunnels", id] if method == "DELETE" => {
            ("tunnel.kill".to_string(), Some((*id).to_string()))
        }
        ["tokens"] if method == "POST" => ("token.create".to_string(), None),
        ["settings"] => ("settings.update".to_string(), None),
        ["telegram"] if method == "PUT" => ("telegram.update".to_string(), None),
        ["telegram", "test"] if method == "POST" => ("telegram.test".to_string(), None),
        ["enroll"] if method == "POST" => ("token.enroll".to_string(), None),
        ["pairings", "approve"] if method == "POST" => ("worker.pair.approve".to_string(), None),
        ["pairings", id, "approve"] if method == "POST" => {
            ("worker.pair.approve".to_string(), Some((*id).to_string()))
        }
        ["pairings", id, "deny"] if method == "POST" => {
            ("worker.pair.deny".to_string(), Some((*id).to_string()))
        }
        ["tokens", id, op] => (format!("token.{op}"), Some((*id).to_string())),
        ["connections", id, op] => (format!("conn.{op}"), Some(format!("conn:{id}"))),
        ["workers", id, "shell", "ticket"] if method == "POST" => {
            ("shell.ticket".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "files", "upload"] if method == "POST" => {
            ("file.upload".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "files", "download"] if method == "GET" => {
            ("file.download".to_string(), Some((*id).to_string()))
        }
        ["files", "copy"] if method == "POST" => ("file.copy".to_string(), None),
        ["workers", id, "processes", "kill"] if method == "POST" => {
            ("worker.process.kill".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "sessions"] if method == "GET" => {
            ("session.list".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "sessions", _] if method == "GET" => {
            ("session.history.view".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "sessions", _, "resume"] => {
            ("session.resume".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "sessions", _, "terminate"] => {
            ("session.terminate".to_string(), Some((*id).to_string()))
        }
        ["recordings"] if method == "GET" => ("recording.list".to_string(), None),
        ["recordings", id] if method == "GET" => {
            ("recording.download".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "freeze"] if method == "POST" => (
            "worker.identity.freeze".to_string(),
            Some((*id).to_string()),
        ),
        ["workers", id, "unfreeze"] if method == "POST" => (
            "worker.identity.unfreeze".to_string(),
            Some((*id).to_string()),
        ),
        ["workers", id, "revoke"] if method == "POST" => (
            "worker.identity.revoke".to_string(),
            Some((*id).to_string()),
        ),
        ["workers", id, "reactivate"] if method == "POST" => (
            "worker.identity.reactivate".to_string(),
            Some((*id).to_string()),
        ),
        [
            "workers",
            id,
            op @ ("control" | "prompt" | "exec" | "cancel" | "approve" | "reject"),
        ] => (format!("worker.{op}"), Some((*id).to_string())),
        ["workers", id, "leases"] if method == "POST" => {
            ("worker.lease.grant".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "leases", _] if method == "DELETE" => {
            ("worker.lease.revoke".to_string(), Some((*id).to_string()))
        }
        ["workers", id, "config"] if method == "PATCH" => {
            ("worker.configure".to_string(), Some((*id).to_string()))
        }
        ["workers", id] if method == "PATCH" => {
            ("worker.update".to_string(), Some((*id).to_string()))
        }
        ["workers", id] if method == "DELETE" => {
            ("worker.forget".to_string(), Some((*id).to_string()))
        }
        ["tasks", id, "rerun"] => ("task.rerun".to_string(), Some((*id).to_string())),
        ["runbooks"] if method == "POST" => ("runbook.create".to_string(), None),
        ["runbooks", id] if method == "PUT" => {
            ("runbook.update".to_string(), Some((*id).to_string()))
        }
        ["runbooks", id] if method == "DELETE" => {
            ("runbook.delete".to_string(), Some((*id).to_string()))
        }
        ["runbooks", id, "run"] if method == "POST" => {
            ("runbook.run".to_string(), Some((*id).to_string()))
        }
        ["exec"] if method == "POST" => ("bulk.exec".to_string(), None),
        ["exec", id, "cancel"] => ("bulk.cancel".to_string(), Some((*id).to_string())),
        ["approvals", id] if method == "POST" => {
            ("approval.resolve".to_string(), Some((*id).to_string()))
        }
        ["groups"] if method == "POST" => ("group.create".to_string(), None),
        ["groups", id] if method == "DELETE" => {
            ("group.delete".to_string(), Some((*id).to_string()))
        }
        ["webhooks"] if method == "POST" => ("webhook.create".to_string(), None),
        ["webhooks", id] if method == "DELETE" => {
            ("webhook.delete".to_string(), Some((*id).to_string()))
        }
        ["jobs"] if method == "POST" => ("job.create".to_string(), None),
        ["jobs", id] if method == "DELETE" => ("job.delete".to_string(), Some((*id).to_string())),
        ["device-owners"] if method == "POST" => ("device_owner.set".to_string(), None),
        ["workers", id, "inventory"] if method == "POST" => (
            "worker.inventory.collect".to_string(),
            Some((*id).to_string()),
        ),
        ["agent", op] => (format!("admin_agent.{op}"), None),
        ["accounts", "strategy"] if method == "PATCH" => {
            ("accounts.strategy.update".to_string(), None)
        }
        ["roles"] if method == "PUT" => ("roles.candidates.update".to_string(), None),
        ["main", "schedules", id] if method == "DELETE" => {
            ("main.schedule.cancel".to_string(), Some((*id).to_string()))
        }
        ["main", op] => (format!("main.{op}"), None),
        ["main", "ask", id] => ("main.ask".to_string(), Some((*id).to_string())),
        ["provision", id, op] => (format!("provision.{op}"), Some((*id).to_string())),
        ["projects"] if method == "POST" => ("project.create".to_string(), None),
        ["projects", id] if method == "PUT" => {
            ("project.update".to_string(), Some((*id).to_string()))
        }
        [
            "projects",
            id,
            "escape",
            field @ ("net_policy" | "podman_policy"),
        ] if method == "PUT" => (format!("project.{field}.set"), Some((*id).to_string())),
        ["projects", id] if method == "DELETE" => {
            ("project.delete".to_string(), Some((*id).to_string()))
        }
        ["logout"] => ("admin.logout".to_string(), None),
        ["reauth"] => ("admin.reauth".to_string(), None),
        ["totp", "enroll"] if method == "POST" => ("totp.enroll.start".to_string(), None),
        ["totp", "confirm"] if method == "POST" => ("totp.enroll".to_string(), None),
        ["totp", "disable"] if method == "POST" => ("totp.disable".to_string(), None),
        ["totp", subject] if method == "DELETE" => (
            "totp.admin_reset".to_string(),
            Some(percent_decode(subject)),
        ),
        _ => (
            format!("admin.{}", segs.join("."))
                .trim_end_matches('.')
                .to_string(),
            None,
        ),
    }
}

/// Records a mutating admin request. Only whitelisted, non-secret body fields are kept.
pub(super) fn audit_admin_request(
    app: &AdminAppState,
    req: &HttpRequest,
    actor: AuditActor,
    resp: &HttpResponse,
) {
    record_admin_audit(&app.core.audit, req, actor, resp);
    if let Some(db) = app.core.fleet.db()
        && let Err(err) = app.core.audit.sync_index_with_db(&db)
    {
        eprintln!("[audit] sqlite index sync failed: {err:#}");
    }
}

pub(super) fn record_admin_audit(
    audit: &crate::fleet::audit::AuditLog,
    req: &HttpRequest,
    actor: AuditActor,
    resp: &HttpResponse,
) {
    let (action, mut target) = admin_audit_action(&req.method, &req.path);
    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
    if action == "file.upload"
        && (200..=299).contains(&resp.status)
        && !body
            .get("final_chunk")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return;
    }
    let mut detail = serde_json::Map::new();
    for key in [
        "name",
        "role",
        "backend",
        "model",
        "reasoning",
        "req_id",
        "allow",
        "ttl_secs",
        "max_uses",
        "debug_unlimited",
        "activation",
        "allowed_tags",
        "require_approval",
        "scope",
        "admin_level",
        "action",
        "extra_tags",
        "removed_tags",
        "approved_tags",
        "task_id",
        "exec_id",
        "timeout_ms",
        "timeout_secs",
        "max_parallel",
        "record",
        "worker",
        "port",
        "src_worker",
        "src_path",
        "dst_worker",
        "dst_path",
        "overwrite",
        "mkdir",
        "subject",
        "scope_tags",
        "worker_id",
        "user_sub",
        "kind",
        "schedule",
        "run_if_offline",
        "idempotency_key",
        "expires_at",
        "format",
        "events",
    ] {
        if let Some(v) = body.get(key).filter(|v| !v.is_null()) {
            detail.insert(key.to_string(), v.clone());
        }
    }
    // Only the two policy fields, and only when they hold a policy word.
    let policy_key = match action.as_str() {
        "project.net_policy.set" => Some("net_policy"),
        "project.podman_policy.set" => Some("podman_policy"),
        _ => None,
    };
    if let Some(key) = policy_key {
        let word = |v: Option<&Value>| {
            v.and_then(Value::as_str)
                .filter(|s| matches!(*s, "off" | "ask" | "on"))
                .map(str::to_string)
        };
        if let Some(new) = word(body.get(key)) {
            detail.insert(key.to_string(), Value::String(new));
        }
        let resp_body: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
        if let Some(old) = word(resp_body.get("previous")) {
            detail.insert("previous".to_string(), Value::String(old));
        }
    }
    if action == "token.enroll" {
        if let Some(tags) = body.get("tags").filter(|v| v.is_array()) {
            detail.insert("tags".to_string(), tags.clone());
        }
    } else {
        for key in ["notes", "text", "command", "cwd", "selector"] {
            if let Some(val) = body.get(key).and_then(Value::as_str) {
                detail.insert(key.to_string(), Value::String(truncate_detail(val)));
            }
        }
    }
    if action == "worker.process.kill" {
        if let Some(kind) = body.get("kind").and_then(Value::as_str) {
            detail.insert("kind".to_string(), Value::String(truncate_detail(kind)));
        }
        if let Some(id) = body.get("id").and_then(Value::as_str) {
            detail.insert("id".to_string(), Value::String(truncate_detail(id)));
        }
    }
    if action == "file.copy" {
        if let Ok(v) = serde_json::from_slice::<Value>(&resp.body) {
            if let Some(bytes) = v.get("bytes").and_then(Value::as_u64) {
                detail.insert("bytes".to_string(), json!(bytes));
            }
            if let Some(sha) = v.get("sha256").and_then(Value::as_str) {
                detail.insert("sha256".to_string(), Value::String(truncate_detail(sha)));
            }
        }
    }
    if action == "file.upload" {
        if let Some(p) = body.get("path").and_then(Value::as_str) {
            detail.insert("path".to_string(), Value::String(truncate_detail(p)));
        }
        if let Some(uid) = body.get("upload_id").and_then(Value::as_str) {
            detail.insert("upload_id".to_string(), Value::String(truncate_detail(uid)));
        }
        if let Some(ts) = body.get("total_size").and_then(Value::as_u64) {
            detail.insert("total_size".to_string(), json!(ts));
        }
        if let Some(sha) = body.get("sha256").and_then(Value::as_str) {
            detail.insert("sha256".to_string(), Value::String(truncate_detail(sha)));
        }
        if let Some(ow) = body.get("overwrite").and_then(Value::as_bool) {
            detail.insert("overwrite".to_string(), json!(ow));
        }
    }
    if action.starts_with("session.") {
        let segs: Vec<&str> = req
            .path
            .trim_start_matches("/api/")
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if let Some(raw_sid) = segs.get(3) {
            let sid = percent_decode(raw_sid);
            if !sid.is_empty() {
                detail.insert("session_id".to_string(), Value::String(sid));
            }
        }
    }
    if action == "runbook.run"
        && let Some(params_obj) = body.get("params").and_then(Value::as_object)
    {
        let mut logged_params = serde_json::Map::new();
        for (k, v) in params_obj {
            if let Some(s) = v.as_str() {
                logged_params.insert(k.clone(), Value::String(truncate_chars(s, 200)));
            }
        }
        detail.insert("params".to_string(), Value::Object(logged_params));
    }
    if action == "settings.update"
        && let Some(obj) = body.as_object()
    {
        for (k, v) in obj {
            if v.is_number() || v.is_boolean() || v.as_str().is_some_and(|s| s.len() <= 16) {
                detail.insert(k.clone(), v.clone());
            }
        }
    }
    if action == "worker.lease.grant" {
        for key in ["task_id", "capability"] {
            if let Some(v) = body.get(key).and_then(Value::as_str) {
                detail.insert(key.to_string(), Value::String(truncate_detail(v)));
            }
        }
    }
    if action == "worker.lease.revoke"
        && let Some(id) = req.path.rsplit('/').next()
    {
        detail.insert("lease_id".to_string(), Value::String(truncate_detail(id)));
    }
    if action == "token.renew" {
        for key in ["ttl_secs", "rotate"] {
            if let Some(v) = body.get(key) {
                detail.insert(key.to_string(), v.clone());
            }
        }
    }
    // Response fields worth keeping (never the created token secret or enroll command).
    if let Ok(resp_body) = serde_json::from_slice::<Value>(&resp.body) {
        for key in [
            "kicked",
            "disconnected",
            "resolved",
            "cancelled",
            "task_id",
            "exec_id",
            "bulk_id",
            "rejected",
            "killed",
            "lowered",
            "lease_id",
            "expires_at",
            "revoked",
            "audit_head",
            "created",
            "pair_id",
        ] {
            if let Some(v) = resp_body.get(key) {
                detail.insert(key.to_string(), v.clone());
            }
        }
        if (action == "token.create" || action == "token.enroll")
            && let Some(id) = resp_body.pointer("/token/id").and_then(Value::as_str)
        {
            detail.insert("token_id".to_string(), Value::String(id.to_string()));
            if let Some(exp) = resp_body
                .pointer("/token/expires_at")
                .filter(|v| !v.is_null())
            {
                detail.insert("expires_at".to_string(), exp.clone());
            }
            if resp_body
                .pointer("/token/debug_unlimited")
                .and_then(Value::as_bool)
                == Some(true)
            {
                detail.insert("debug_unlimited".to_string(), json!(true));
            }
        }
        if action == "worker.identity.reactivate"
            && let Some(id) = resp_body.pointer("/token/id").and_then(Value::as_str)
        {
            detail.insert("token_id".to_string(), Value::String(id.to_string()));
            if let Some(exp) = resp_body.get("expires_at").filter(|v| !v.is_null()) {
                detail.insert("expires_at".to_string(), exp.clone());
            }
        }
        if action == "runbook.create"
            && let Some(id) = resp_body.pointer("/runbook/id").and_then(Value::as_str)
        {
            target = Some(id.to_string());
            detail.insert("runbook_id".to_string(), Value::String(id.to_string()));
        }
        if action == "runbook.run"
            && let Some(cmd) = resp_body.get("command").and_then(Value::as_str)
        {
            detail.insert("command".to_string(), Value::String(truncate_detail(cmd)));
        }
        if action == "file.upload" {
            if let Some(size) = resp_body.get("size").and_then(Value::as_u64) {
                detail.insert("size".to_string(), json!(size));
            }
            if let Some(sha) = resp_body.get("sha256").and_then(Value::as_str) {
                detail.insert("sha256".to_string(), Value::String(truncate_detail(sha)));
            }
            if let Some(p) = resp_body.get("path").and_then(Value::as_str) {
                detail.insert("path".to_string(), Value::String(truncate_detail(p)));
            }
        }
    }
    detail.insert("status".to_string(), json!(resp.status));
    let detail = Value::Object(detail);
    let err_msg = || {
        serde_json::from_slice::<Value>(&resp.body)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .unwrap_or_else(|| format!("HTTP {}", resp.status))
    };
    match resp.status {
        200..=299 => audit.ok(&action, actor, target, detail),
        401 | 403 | 429 => audit.denied(&action, actor, target, detail, err_msg()),
        _ => audit.error(&action, actor, target, detail, err_msg()),
    }
}

pub(super) fn handle_audit_query(
    app: &AdminAppState,
    req: &HttpRequest,
    identity: &AdminIdentity,
) -> HttpResponse {
    let mut q = AuditQuery {
        limit: 200,
        ..AuditQuery::default()
    };
    for pair in req.query.as_deref().unwrap_or("").split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = percent_decode(v);
        match k {
            "limit" => q.limit = v.parse().unwrap_or(200),
            "action" if !v.is_empty() => q.action_prefix = Some(v),
            "q" if !v.is_empty() => q.contains = Some(v),
            "before" => q.before_seq = v.parse().ok(),
            "outcome" => {
                q.outcome = match v.as_str() {
                    "ok" => Some(AuditOutcome::Ok),
                    "error" => Some(AuditOutcome::Error),
                    "denied" => Some(AuditOutcome::Denied),
                    _ => None,
                }
            }
            _ => {}
        }
    }
    let mut records = match app.core.fleet.db() {
        Some(db) => match app.core.audit.query_indexed_with_db(&db, &q) {
            Ok(recs) => recs,
            Err(err) => {
                eprintln!("[audit] sqlite index query failed, falling back to ring: {err:#}");
                app.core.audit.recent(&q)
            }
        },
        None => app.core.audit.recent(&q),
    };
    // G9: Viewer-level responses must not leak command text / worker output summaries,
    // which live in audit `detail` and `error`.
    if identity.principal.level == AdminLevel::Viewer {
        for rec in &mut records {
            rec.detail = json!({ "redacted": true });
            rec.error = rec.error.as_ref().map(|_| REDACTED_MARKER.to_string());
        }
    }
    HttpResponse::json(
        200,
        &json!({
            "records": records,
            "path": app.core.audit.path().map(|p| p.display().to_string()),
            "write_errors": app.core.audit.write_errors(),
        }),
    )
}

/// Minimal `application/x-www-form-urlencoded` value decoder (`+` and `%XX`).
pub(super) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn handle_tasks_query(
    app: &AdminAppState,
    req: &HttpRequest,
    identity: &AdminIdentity,
) -> HttpResponse {
    let mut q = TaskQuery {
        limit: 100,
        ..TaskQuery::default()
    };
    for pair in req.query.as_deref().unwrap_or("").split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = percent_decode(v);
        match k {
            "limit" => {
                if let Ok(n) = v.parse::<usize>() {
                    q.limit = n;
                }
            }
            "kind" if !v.is_empty() => {
                q.kind = match v.as_str() {
                    "prompt" => Some(TaskKind::Prompt),
                    "exec" => Some(TaskKind::Exec),
                    "tool" => Some(TaskKind::Tool),
                    _ => return HttpResponse::error_json(400, &format!("invalid task kind `{v}`")),
                };
            }
            "status" if !v.is_empty() => q.status = Some(v),
            "worker" if !v.is_empty() => q.worker = Some(v),
            "q" if !v.is_empty() => q.contains = Some(v),
            "before" if !v.is_empty() => q.before_ms = v.parse().ok(),
            _ => {}
        }
    }
    let mut tasks = app.core.history.query(&q);
    // G9: Viewer-level responses must not leak prompt/command text or output summaries.
    if identity.principal.level == AdminLevel::Viewer {
        for rec in &mut tasks {
            rec.text = REDACTED_MARKER.to_string();
            rec.summary = REDACTED_MARKER.to_string();
            rec.error = rec.error.take().map(|_| REDACTED_MARKER.to_string());
            // G9 (neon review): `params` can carry tool arguments / file paths / prompt
            // parameters — hide it wholesale from Viewers.
            rec.params = json!({ "redacted": true });
            for res in &mut rec.results {
                res.summary = REDACTED_MARKER.to_string();
            }
        }
    }
    HttpResponse::json(200, &json!({ "tasks": tasks }))
}
