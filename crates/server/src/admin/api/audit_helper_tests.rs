use super::*;

#[test]
fn percent_decode_handles_plus_hex_and_garbage() {
    assert_eq!(percent_decode("a+b"), "a b");
    assert_eq!(percent_decode("token.%2A"), "token.*");
    assert_eq!(percent_decode("%C3%A7"), "\u{e7}");
    assert_eq!(percent_decode("100%"), "100%");
    assert_eq!(percent_decode("%zz1"), "%zz1");
    assert_eq!(percent_decode(""), "");
}

#[test]
fn admin_audit_action_maps_paths() {
    assert_eq!(
        admin_audit_action("POST", "/api/tokens"),
        ("token.create".to_string(), None)
    );
    assert_eq!(
        admin_audit_action("POST", "/api/enroll"),
        ("token.enroll".to_string(), None)
    );
    assert_eq!(
        admin_audit_action("POST", "/api/workers/w1/approve"),
        ("worker.approve".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/workers/w1/shell/ticket"),
        ("shell.ticket".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/workers/w1/reject"),
        ("worker.reject".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/workers/w1/freeze"),
        ("worker.identity.freeze".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/workers/w1/unfreeze"),
        (
            "worker.identity.unfreeze".to_string(),
            Some("w1".to_string())
        )
    );
    assert_eq!(
        admin_audit_action("POST", "/api/workers/w1/revoke"),
        ("worker.identity.revoke".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/workers/w1/reactivate"),
        (
            "worker.identity.reactivate".to_string(),
            Some("w1".to_string())
        )
    );
    assert_eq!(
        admin_audit_action("POST", "/api/tokens/tok_1/revoke"),
        ("token.revoke".to_string(), Some("tok_1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/connections/7/disconnect"),
        ("conn.disconnect".to_string(), Some("conn:7".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/agent/prompt"),
        ("admin_agent.prompt".to_string(), None)
    );
    assert_eq!(
        admin_audit_action("POST", "/api/logout"),
        ("admin.logout".to_string(), None)
    );
    assert_eq!(
        admin_audit_action("POST", "/api/workers/w1/prompt"),
        ("worker.prompt".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/workers/w1/exec"),
        ("worker.exec".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/workers/w1/cancel"),
        ("worker.cancel".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/tasks/t-1/rerun"),
        ("task.rerun".to_string(), Some("t-1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/exec"),
        ("bulk.exec".to_string(), None)
    );
    assert_eq!(
        admin_audit_action("POST", "/api/exec/b-1/cancel"),
        ("bulk.cancel".to_string(), Some("b-1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/approvals/ap-1"),
        ("approval.resolve".to_string(), Some("ap-1".to_string()))
    );
    assert_eq!(
        admin_audit_action("GET", "/api/workers/w1/sessions"),
        ("session.list".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("GET", "/api/workers/w1/sessions/sess-1"),
        ("session.history.view".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/workers/w1/sessions/sess-1/resume"),
        ("session.resume".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/workers/w1/sessions/sess-1/terminate"),
        ("session.terminate".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/workers/w1/files/upload"),
        ("file.upload".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("GET", "/api/workers/w1/files/download"),
        ("file.download".to_string(), Some("w1".to_string()))
    );
    assert_eq!(
        admin_audit_action("POST", "/api/other/x").0,
        "admin.other.x"
    );
}

#[test]
fn audit_admin_request_for_enroll_never_logs_secret_or_command() {
    let audit = crate::fleet::audit::AuditLog::memory();
    let req = HttpRequest {
        method: "POST".to_string(),
        raw_target: "/api/enroll".to_string(),
        path: "/api/enroll".to_string(),
        query: None,
        version: "HTTP/1.1".to_string(),
        headers: Vec::new(),
        body: serde_json::to_vec(&json!({
            "name": "gpu-box",
            "ttl_secs": 900,
            "tags": ["gpu"],
            "command": "mht_should_not_be_logged"
        }))
        .unwrap(),
    };
    let resp = HttpResponse::json(
        201,
        &json!({
            "token": {
                "id": "tk_deadbeef",
                "name": "gpu-box",
                "expires_at": 1_700_000_900u64,
                "enroll": true,
            },
            "secret": "mht_tk_deadbeef_0123456789abcdef",
            "command": "mini_harness worker --server 127.0.0.1:7878 --token mht_tk_deadbeef_0123456789abcdef --tag gpu",
            "expires_at": 1_700_000_900u64,
        }),
    );
    let actor = AuditActor::new("admin_bearer");
    record_admin_audit(&audit, &req, actor, &resp);

    let recs = audit.recent(&AuditQuery::default());
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].action, "token.enroll");
    assert_eq!(recs[0].detail["token_id"], "tk_deadbeef");
    assert_eq!(recs[0].detail["expires_at"], 1_700_000_900u64);
    assert_eq!(recs[0].detail["name"], "gpu-box");
    let serialized = serde_json::to_string(&recs[0]).unwrap();
    assert!(
        !serialized.contains("mht_"),
        "audit record leaked token secret: {serialized}"
    );
    assert!(
        recs[0].detail.get("secret").is_none() && recs[0].detail.get("command").is_none(),
        "detail should not contain secret or command: {}",
        recs[0].detail
    );
}

#[test]
fn audit_admin_request_for_shell_ticket_never_logs_ticket_or_ws_path() {
    let audit = crate::fleet::audit::AuditLog::memory();
    let req = HttpRequest {
        method: "POST".to_string(),
        raw_target: "/api/workers/w1/shell/ticket".to_string(),
        path: "/api/workers/w1/shell/ticket".to_string(),
        query: None,
        version: "HTTP/1.1".to_string(),
        headers: Vec::new(),
        body: serde_json::to_vec(&json!({ "cols": 100, "rows": 30 })).unwrap(),
    };
    let secret_ticket = "deadbeefcafebabe0123456789abcdef0123456789abcdef0123456789abcdef";
    let resp = HttpResponse::json(
        200,
        &json!({
            "ticket": secret_ticket,
            "expires_in": 30,
            "ws_path": format!("/api/workers/w1/shell?ticket={secret_ticket}"),
        }),
    );
    let actor = AuditActor::new("admin_web");
    record_admin_audit(&audit, &req, actor, &resp);

    let recs = audit.recent(&AuditQuery::default());
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].action, "shell.ticket");
    assert_eq!(recs[0].target.as_deref(), Some("w1"));
    let serialized = serde_json::to_string(&recs[0]).unwrap();
    assert!(
        !serialized.contains(secret_ticket),
        "audit record leaked shell ticket: {serialized}"
    );
    assert!(
        recs[0].detail.get("ticket").is_none() && recs[0].detail.get("ws_path").is_none(),
        "detail should not contain ticket or ws_path: {}",
        recs[0].detail
    );
}

#[test]
fn audit_admin_request_records_session_id_for_session_actions() {
    let audit = crate::fleet::audit::AuditLog::memory();
    let req = HttpRequest {
        method: "POST".to_string(),
        raw_target: "/api/workers/w1/sessions/sess%3A1/resume".to_string(),
        path: "/api/workers/w1/sessions/sess%3A1/resume".to_string(),
        query: None,
        version: "HTTP/1.1".to_string(),
        headers: Vec::new(),
        body: serde_json::to_vec(&json!({ "text": "continue" })).unwrap(),
    };
    let resp = HttpResponse::json(202, &json!({ "task_id": "t-9" }));
    record_admin_audit(&audit, &req, AuditActor::new("admin_web"), &resp);

    let recs = audit.recent(&AuditQuery::default());
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].action, "session.resume");
    assert_eq!(recs[0].target.as_deref(), Some("w1"));
    assert_eq!(recs[0].detail["session_id"], "sess:1");
    assert_eq!(recs[0].detail["task_id"], "t-9");
}

#[test]
fn audit_admin_request_file_upload_skips_intermediate_ok_and_never_logs_b64() {
    let audit = crate::fleet::audit::AuditLog::memory();
    let secret_b64 = "U0VDUkVUX0ZJTEVfQ09OVEVOVA==";
    let mid_req = HttpRequest {
        method: "POST".to_string(),
        raw_target: "/api/workers/w1/files/upload".to_string(),
        path: "/api/workers/w1/files/upload".to_string(),
        query: None,
        version: "HTTP/1.1".to_string(),
        headers: Vec::new(),
        body: serde_json::to_vec(&json!({
            "upload_id": "up1",
            "path": "sub/file.bin",
            "offset": 0,
            "b64": secret_b64,
            "final_chunk": false,
            "total_size": 20,
            "overwrite": true,
        }))
        .unwrap(),
    };
    let mid_resp = HttpResponse::json(200, &json!({ "ok": true, "offset": 10 }));
    record_admin_audit(&audit, &mid_req, AuditActor::new("admin_web"), &mid_resp);
    assert!(audit.recent(&AuditQuery::default()).is_empty());

    let final_req = HttpRequest {
        body: serde_json::to_vec(&json!({
            "upload_id": "up1",
            "path": "sub/file.bin",
            "offset": 10,
            "b64": secret_b64,
            "final_chunk": true,
            "sha256": "abc123",
            "total_size": 20,
            "overwrite": true,
        }))
        .unwrap(),
        ..mid_req.clone()
    };
    let final_resp = HttpResponse::json(
        200,
        &json!({ "path": "sub/file.bin", "size": 20, "sha256": "abc123" }),
    );
    record_admin_audit(
        &audit,
        &final_req,
        AuditActor::new("admin_web"),
        &final_resp,
    );
    let recs = audit.recent(&AuditQuery::default());
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].action, "file.upload");
    assert_eq!(recs[0].target.as_deref(), Some("w1"));
    assert_eq!(recs[0].detail["upload_id"], "up1");
    assert_eq!(recs[0].detail["path"], "sub/file.bin");
    assert_eq!(recs[0].detail["size"], 20);
    assert_eq!(recs[0].detail["total_size"], 20);
    assert_eq!(recs[0].detail["sha256"], "abc123");
    assert_eq!(recs[0].detail["overwrite"], true);
    let serialized = serde_json::to_string(&recs[0]).unwrap();
    assert!(!serialized.contains(secret_b64));
    assert!(recs[0].detail.get("b64").is_none());

    // Failed intermediate chunk IS audited.
    let err_resp = HttpResponse::error_json(400, "unexpected offset");
    record_admin_audit(&audit, &mid_req, AuditActor::new("admin_web"), &err_resp);
    assert_eq!(audit.recent(&AuditQuery::default()).len(), 2);
}

#[test]
fn sanitize_download_filename_strips_unsafe_chars() {
    assert_eq!(
        sanitize_download_filename("dir/sub/he\"ll'o\r\n.txt"),
        "hello.txt"
    );
    assert_eq!(sanitize_download_filename(".."), "download");
    assert_eq!(sanitize_download_filename("\"\""), "download");
}

#[test]
fn audit_admin_request_for_reactivate_never_logs_secret_or_command() {
    let audit = crate::fleet::audit::AuditLog::memory();
    let req = HttpRequest {
        method: "POST".to_string(),
        raw_target: "/api/workers/w1/reactivate".to_string(),
        path: "/api/workers/w1/reactivate".to_string(),
        query: None,
        version: "HTTP/1.1".to_string(),
        headers: Vec::new(),
        body: serde_json::to_vec(&json!({ "ttl_secs": 300 })).unwrap(),
    };
    let resp = HttpResponse::json(
        201,
        &json!({
            "token": {
                "id": "tk_cafe1234",
                "name": "reactivate-w1",
                "expires_at": 1_700_000_300u64,
            },
            "secret": "mht_tk_cafe1234_0123456789abcdef",
            "command": "mini_harness worker --server 127.0.0.1:7878 --activation-token mht_tk_cafe1234_0123456789abcdef --reactivate",
            "expires_at": 1_700_000_300u64,
        }),
    );
    record_admin_audit(&audit, &req, AuditActor::new("admin_bearer"), &resp);
    let recs = audit.recent(&AuditQuery::default());
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].action, "worker.identity.reactivate");
    assert_eq!(recs[0].target.as_deref(), Some("w1"));
    assert_eq!(recs[0].detail["token_id"], "tk_cafe1234");
    assert_eq!(recs[0].detail["expires_at"], 1_700_000_300u64);
    let serialized = serde_json::to_string(&recs[0]).unwrap();
    assert!(!serialized.contains("mht_"));
    assert!(recs[0].detail.get("secret").is_none());
    assert!(recs[0].detail.get("command").is_none());
}

#[tokio::test]
async fn write_agent_sse_event_redacts_token_secret_for_non_admin() {
    let ev = AdminAgentEvent {
        id: 7,
        turn: 1,
        ts_ms: 1_700_000_000_000,
        payload: json!({
            "kind": "token_secret",
            "id": "tk_12345678",
            "name": "w",
            "role": "worker",
            "secret": "mht_tk_12345678_secretvalue",
        }),
    };

    let mut viewer_buf = Vec::new();
    write_agent_sse_event(&mut viewer_buf, &ev, AdminLevel::Viewer)
        .await
        .unwrap();
    let viewer_txt = String::from_utf8(viewer_buf).unwrap();
    assert!(!viewer_txt.contains("mht_"));
    assert!(viewer_txt.contains("\"redacted\":true"));

    let mut op_buf = Vec::new();
    write_agent_sse_event(&mut op_buf, &ev, AdminLevel::Operator)
        .await
        .unwrap();
    let op_txt = String::from_utf8(op_buf).unwrap();
    assert!(!op_txt.contains("mht_"));
    assert!(op_txt.contains("\"redacted\":true"));

    let mut admin_buf = Vec::new();
    write_agent_sse_event(&mut admin_buf, &ev, AdminLevel::Admin)
        .await
        .unwrap();
    let admin_txt = String::from_utf8(admin_buf).unwrap();
    assert!(admin_txt.contains("mht_tk_12345678_secretvalue"));
}

#[tokio::test]
async fn write_agent_sse_event_redacts_content_keys_for_viewer_g9() {
    // G9 (neon review): every payload key that can carry worker/agent content is
    // redacted for Viewers, not just the original four.
    let ev = AdminAgentEvent {
        id: 9,
        turn: 2,
        ts_ms: 1_700_000_000_000,
        payload: json!({
            "kind": "tool",
            "title": "Bash: cargo build",
            "summary": "compiled 140 crates",
            "output": "warning: unused import",
            "text": "agent said something",
            "error": "worker offline",
            "delta": "partial chunk",
            "prompt": "list workers",
            "arguments": { "command": "id" },
            "message": "hello",
            "detail": "paths /etc/shadow",
            "reason": "denied by scope",
            "command": "fleet exec all -- id",
            "req_id": "req-1",
        }),
    };

    let mut buf = Vec::new();
    write_agent_sse_event(&mut buf, &ev, AdminLevel::Viewer)
        .await
        .unwrap();
    let txt = String::from_utf8(buf).unwrap();
    for leak in [
        "cargo build",
        "compiled 140 crates",
        "unused import",
        "agent said something",
        "worker offline",
        "partial chunk",
        "list workers",
        "hello",
        "/etc/shadow",
        "denied by scope",
        "fleet exec",
    ] {
        assert!(!txt.contains(leak), "viewer SSE leaked `{leak}`: {txt}");
    }
    // Non-content metadata stays visible.
    assert!(txt.contains("\"req_id\":\"req-1\""), "{txt}");
    assert!(txt.contains("\"kind\":\"tool\""), "{txt}");

    // Operator and Admin still see the content.
    let mut op_buf = Vec::new();
    write_agent_sse_event(&mut op_buf, &ev, AdminLevel::Operator)
        .await
        .unwrap();
    let op_txt = String::from_utf8(op_buf).unwrap();
    assert!(op_txt.contains("cargo build"), "{op_txt}");
}

#[test]
fn websocket_access_line_strips_the_ticket() {
    let req = HttpRequest {
        method: "GET".to_string(),
        raw_target: "/ws/tunnel?t=SECRET".to_string(),
        path: "/ws/tunnel".to_string(),
        query: Some("t=SECRET".to_string()),
        version: "HTTP/1.1".to_string(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    let line = ws_access_line(&req, "127.0.0.1:1".parse().unwrap(), "101");
    assert!(
        line.contains("/ws/tunnel") && !line.contains("SECRET"),
        "{line}"
    );
}

#[test]
fn sanitize_fleet_alert_strips_sensitive_data_and_enforces_scope() {
    let allowed: HashSet<String> = ["w-in".to_string()].into_iter().collect();

    // WorkerApprovalRequested must never leak command/path in `title`.
    let approval_in = FleetEvent::WorkerApprovalRequested {
        approval_id: "ap-42".into(),
        worker_id: "w-in".into(),
        task_id: Some("t-1".into()),
        owner: "admin".into(),
        title: "Bash: cat /etc/shadow && echo SECRET_PROMPT".into(),
        created_ms: 12345,
    };
    let out = sanitize_fleet_alert(&approval_in, Some(&allowed), AdminLevel::Viewer).unwrap();
    let s = out.to_string();
    assert_eq!(out["kind"], "approval.requested");
    assert_eq!(out["worker_id"], "w-in");
    assert!(!s.contains("/etc/shadow") && !s.contains("SECRET_PROMPT") && !s.contains("Bash:"));

    // Out-of-scope worker alert is dropped.
    let approval_out = FleetEvent::WorkerApprovalRequested {
        approval_id: "ap-43".into(),
        worker_id: "w-other".into(),
        task_id: None,
        owner: "admin".into(),
        title: "ls".into(),
        created_ms: 12346,
    };
    assert!(sanitize_fleet_alert(&approval_out, Some(&allowed), AdminLevel::Admin).is_none());

    // EnrollmentPending never leaks peer IP and is dropped for non-Admin or scoped sessions.
    let enroll = FleetEvent::EnrollmentPending {
        worker_id: "w-new".into(),
        hostname: "internal.corp".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        peer: "10.99.88.77:54321".into(),
        tags: vec!["secret-tag".into()],
        ts_ms: 99999,
    };
    assert!(sanitize_fleet_alert(&enroll, Some(&allowed), AdminLevel::Admin).is_none());
    assert!(sanitize_fleet_alert(&enroll, None, AdminLevel::Operator).is_none());
    let enroll_out = sanitize_fleet_alert(&enroll, None, AdminLevel::Admin).unwrap();
    let es = enroll_out.to_string();
    assert_eq!(enroll_out["kind"], "enrollment.pending");
    assert!(
        !es.contains("10.99.88.77") && !es.contains("internal.corp") && !es.contains("secret-tag")
    );

    // token.expiring is dropped for scoped / non-Admin and never leaks secret fields.
    let tok_ev = FleetEvent::RmmAlert {
        event: "token.expiring".into(),
        data: json!({
            "token_id": "tk_1234",
            "name": "ci-bot",
            "secret": "mht_should_never_leak",
        }),
        ts_ms: 55555,
    };
    assert!(sanitize_fleet_alert(&tok_ev, Some(&allowed), AdminLevel::Admin).is_none());
    assert!(sanitize_fleet_alert(&tok_ev, None, AdminLevel::Viewer).is_none());
    let tok_out = sanitize_fleet_alert(&tok_ev, None, AdminLevel::Admin).unwrap();
    let ts = tok_out.to_string();
    assert_eq!(tok_out["kind"], "token.expiring");
    assert!(ts.contains("tk_1234") && ts.contains("ci-bot") && !ts.contains("mht_"));

    // RmmAlert task.failed never leaks extra command/stdout fields in `data`.
    let task_ev = FleetEvent::RmmAlert {
        event: "task.failed".into(),
        data: json!({
            "worker": "w-in",
            "task_id": "t-9",
            "command": "curl -H 'Authorization: Bearer SECRET_KEY'",
            "stderr": "password=hunter2",
        }),
        ts_ms: 77777,
    };
    let task_out = sanitize_fleet_alert(&task_ev, Some(&allowed), AdminLevel::Viewer).unwrap();
    let ks = task_out.to_string();
    assert_eq!(task_out["kind"], "task.failed");
    assert!(!ks.contains("SECRET_KEY") && !ks.contains("hunter2") && !ks.contains("curl"));
}

#[test]
fn totp_audit_actions_never_log_secrets_or_codes() {
    assert_eq!(
        admin_audit_action("POST", "/api/totp/confirm"),
        ("totp.enroll".to_string(), None)
    );
    assert_eq!(
        admin_audit_action("POST", "/api/totp/disable"),
        ("totp.disable".to_string(), None)
    );
    assert_eq!(
        admin_audit_action("DELETE", "/api/totp/oidc%3Aalice"),
        (
            "totp.admin_reset".to_string(),
            Some("oidc:alice".to_string())
        )
    );

    let audit = crate::fleet::audit::AuditLog::memory();
    let req = HttpRequest {
        method: "POST".to_string(),
        raw_target: "/api/totp/confirm".to_string(),
        path: "/api/totp/confirm".to_string(),
        query: None,
        version: "HTTP/1.1".to_string(),
        headers: Vec::new(),
        body: serde_json::to_vec(&json!({ "code": "654321" })).unwrap(),
    };
    let resp = HttpResponse::json(
        200,
        &json!({
            "enrolled": true,
            "recovery_codes": ["SECRETRECOV1", "SECRETRECOV2"],
        }),
    );
    record_admin_audit(&audit, &req, AuditActor::new("admin_web"), &resp);
    let recs = audit.recent(&AuditQuery::default());
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].action, "totp.enroll");
    let serialized = serde_json::to_string(&recs[0]).unwrap();
    assert!(!serialized.contains("654321"));
    assert!(!serialized.contains("SECRETRECOV1"));
}

#[test]
fn pairing_sse_alert_is_admin_unscoped_only_and_omits_peer_and_pair_code() {
    let allowed: HashSet<String> = ["w-in".to_string()].into_iter().collect();
    let pending = FleetEvent::PairingPending {
        pair_id: "pr_a1b2c3d4".into(),
        pair_code: "ABCD-EFGH".into(),
        fingerprint: "sha256:0123456789abcdef".into(),
        worker_name: Some("gpu-node".into()),
        hostname: "worker-host-1".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        peer: "10.99.88.77:54321".into(),
        tags: vec!["gpu".into()],
        expires_at: 1_700_000_600,
        ts_ms: 88888,
    };
    assert!(sanitize_fleet_alert(&pending, Some(&allowed), AdminLevel::Admin).is_none());
    assert!(sanitize_fleet_alert(&pending, None, AdminLevel::Operator).is_none());
    assert!(sanitize_fleet_alert(&pending, None, AdminLevel::Viewer).is_none());

    let out = sanitize_fleet_alert(&pending, None, AdminLevel::Admin).unwrap();
    let serialized = out.to_string();
    assert_eq!(out["kind"], "pairing.pending");
    assert_eq!(out["tag"], "pairing:pr_a1b2c3d4");
    assert!(
        !serialized.contains("10.99.88.77"),
        "SSE alert leaked peer IP: {serialized}"
    );
    assert!(
        !serialized.contains("ABCD-EFGH") && !serialized.contains("ABCDEFGH"),
        "SSE alert leaked pair_code: {serialized}"
    );

    let resolved = FleetEvent::PairingResolved {
        pair_id: "pr_a1b2c3d4".into(),
        worker_id: Some("w-paired".into()),
        approved: true,
        by: "admin".into(),
        source: "web".into(),
    };
    assert!(sanitize_fleet_alert(&resolved, None, AdminLevel::Admin).is_none());
}

#[test]
fn pairing_audit_actions_never_log_pair_code_and_step_up_is_required_for_approve() {
    assert_eq!(
        admin_audit_action("POST", "/api/pairings/approve"),
        ("worker.pair.approve".to_string(), None)
    );
    assert_eq!(
        admin_audit_action("POST", "/api/pairings/pr_deadbeef/approve"),
        (
            "worker.pair.approve".to_string(),
            Some("pr_deadbeef".to_string())
        )
    );
    assert_eq!(
        admin_audit_action("POST", "/api/pairings/pr_deadbeef/deny"),
        (
            "worker.pair.deny".to_string(),
            Some("pr_deadbeef".to_string())
        )
    );

    let audit = crate::fleet::audit::AuditLog::memory();
    let req = HttpRequest {
        method: "POST".to_string(),
        raw_target: "/api/pairings/approve".to_string(),
        path: "/api/pairings/approve".to_string(),
        query: None,
        version: "HTTP/1.1".to_string(),
        headers: Vec::new(),
        body: serde_json::to_vec(&json!({
            "pair_code": "ZXCV-BNMK",
            "code": "ZXCV-BNMK",
            "fingerprint": "sha256:abcd",
            "approved_tags": ["gpu"],
        }))
        .unwrap(),
    };
    let resp = HttpResponse::json(
        200,
        &json!({
            "ok": true,
            "pair_id": "pr_deadbeef",
            "worker": { "id": "w-new" },
        }),
    );
    record_admin_audit(&audit, &req, AuditActor::new("admin_web"), &resp);
    let recs = audit.recent(&AuditQuery::default());
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].action, "worker.pair.approve");
    assert_eq!(recs[0].detail["pair_id"], "pr_deadbeef");
    let serialized = serde_json::to_string(&recs[0]).unwrap();
    assert!(
        !serialized.contains("ZXCV-BNMK"),
        "audit record leaked pair_code: {serialized}"
    );

    // Step-up is required for pairing approve endpoints, not for list or deny.
    let state = Arc::new(crate::fleet::server::FleetState::new(
        crate::fleet::proto::FleetServerConfig::default(),
        None,
    ));
    let core = state.admin_core();
    let (auth, _) = AdminAuth::new(
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0",
        Some("test-admin-token-0123456789abcdef"),
        &[],
    )
    .unwrap();
    let agent = AdminAgent::new(core.clone(), AdminAgentConfig::default());
    let app = AdminAppState {
        core: core.clone(),
        agent,
        workers: AdminWorkerHub::new(core.clone()),
        bulk: BulkExecManager::new(core),
        auth,
        rate_limiter: TokenRateLimiter::from_rpm(Some(0)),
        shell_tickets: ShellTicketStore::new(),
        shell_limit: Arc::new(Semaphore::new(1)),
        tunnel_tickets: TunnelTicketStore::new(),
        tunnel_limit: Arc::new(Semaphore::new(1)),
        guacd_addr: None,
        recordings: RecordingStore::open(None, false),
        tls_enabled: false,
        scheme: "http",
        fleet_addr: "127.0.0.1:7878".to_string(),
        fleet_tls: false,
        role_candidates_path: None,
    };
    let mk_req = |method: &str, path: &str| HttpRequest {
        method: method.to_string(),
        raw_target: path.to_string(),
        path: path.to_string(),
        query: None,
        version: "HTTP/1.1".to_string(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    assert!(step_up_reason(&app, &mk_req("POST", "/api/pairings/approve")).is_some());
    assert!(step_up_reason(&app, &mk_req("POST", "/api/pairings/pr_deadbeef/approve")).is_some());
    assert!(step_up_reason(&app, &mk_req("POST", "/api/pairings/pr_deadbeef/deny")).is_none());
    assert!(step_up_reason(&app, &mk_req("GET", "/api/pairings")).is_none());
}

fn build_test_app(role_candidates_path: Option<std::path::PathBuf>) -> Arc<AdminAppState> {
    let state = Arc::new(crate::fleet::server::FleetState::new(
        crate::fleet::proto::FleetServerConfig::default(),
        None,
    ));
    let core = state.admin_core();
    let (auth, _) = AdminAuth::new(
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0",
        Some("test-admin-token-0123456789abcdef"),
        &[],
    )
    .unwrap();
    let agent = AdminAgent::new(core.clone(), AdminAgentConfig::default());
    Arc::new(AdminAppState {
        core: core.clone(),
        agent,
        workers: AdminWorkerHub::new(core.clone()),
        bulk: BulkExecManager::new(core),
        auth,
        rate_limiter: TokenRateLimiter::from_rpm(Some(0)),
        shell_tickets: ShellTicketStore::new(),
        shell_limit: Arc::new(Semaphore::new(1)),
        tunnel_tickets: TunnelTicketStore::new(),
        tunnel_limit: Arc::new(Semaphore::new(1)),
        guacd_addr: None,
        recordings: RecordingStore::open(None, false),
        tls_enabled: false,
        scheme: "http",
        fleet_addr: "127.0.0.1:7878".to_string(),
        fleet_tls: false,
        role_candidates_path,
    })
}

pub(in crate::admin) fn test_app() -> Arc<AdminAppState> {
    build_test_app(None)
}

pub(in crate::admin) fn test_app_with_role_candidates_path(
    path: std::path::PathBuf,
) -> Arc<AdminAppState> {
    build_test_app(Some(path))
}

pub(in crate::admin) fn test_req(method: &str, path: &str, body: Value) -> HttpRequest {
    HttpRequest {
        method: method.to_string(),
        raw_target: path.to_string(),
        path: path.to_string(),
        query: None,
        version: "HTTP/1.1".to_string(),
        headers: Vec::new(),
        body: if body.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(&body).unwrap()
        },
    }
}

#[test]
fn project_policy_routes_need_step_up_and_audit_names() {
    let app = test_app();
    for field in ["net_policy", "podman_policy"] {
        let path = format!("/api/projects/proj-a/escape/{field}");
        let req = test_req("PUT", &path, Value::Null);
        assert!(step_up_reason(&app, &req).is_some(), "{path}");
        assert_eq!(
            admin_audit_action("PUT", &path),
            (format!("project.{field}.set"), Some("proj-a".to_string()))
        );
    }
}

#[tokio::test]
async fn pairing_http_list_masks_pair_code_and_by_id_approve_requires_code() {
    use crate::admin::auth::{AdminIdentity, AdminPrincipal, AuthKind};
    use crate::fleet::pairing::CreatePairingParams;

    let app = test_app();
    let created = app
        .core
        .fleet
        .pairings
        .create(
            CreatePairingParams {
                pubkey_b64: "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".into(),
                fingerprint: "sha256:feedface".into(),
                worker_name: Some("box".into()),
                hostname: "host-1".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
                version: "0.1.0".into(),
                peer: "10.1.2.3:40000".parse().unwrap(),
                tags: vec!["gpu".into()],
            },
            600,
        )
        .unwrap();
    let id = created.view.id.clone();
    let code = created.view.pair_code.clone();
    let identity = AdminIdentity {
        kind: AuthKind::Bearer,
        principal: AdminPrincipal {
            level: AdminLevel::Admin,
            token_id: "tk_test".into(),
            token_name: "test".into(),
        },
    };
    let actor = AuditActor::new("admin_web");
    let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let call = |method: &str, path: String, body: Value| {
        let req = test_req(method, &path, body);
        let (app, identity, actor) = (app.clone(), identity.clone(), actor.clone());
        async move {
            routes_admin::dispatch(&app, &req, peer, &identity, &actor)
                .await
                .expect("route handled")
        }
    };

    // GET /api/pairings and GET /api/enroll: hint only, never the plaintext code.
    for path in ["/api/pairings", "/api/enroll"] {
        let resp = call("GET", path.to_string(), Value::Null).await;
        assert_eq!(resp.status, 200, "{path}");
        let text = String::from_utf8(resp.body).unwrap();
        assert!(!text.contains(&code), "{path} leaked pair_code: {text}");
        assert!(!text.contains("\"pair_code\""), "{path}: {text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        let hint = v["pairings"][0]["pair_code_hint"].as_str().unwrap();
        assert_eq!(hint, format!("****{}", &code[code.len() - 2..]));
        assert_eq!(v["pairings"][0]["id"], id.as_str());
        assert_eq!(v["pairings"][0]["fingerprint"], "sha256:feedface");
    }
    // The internal (Telegram) view still carries the full code.
    assert_eq!(app.core.list_pairings()[0].pair_code, code);

    // By-id approval without a code is rejected and does not consume the entry.
    let by_id = format!("/api/pairings/{id}/approve");
    for body in [Value::Null, json!({}), json!({ "pair_code": "  " })] {
        let resp = call("POST", by_id.clone(), body).await;
        assert_eq!(resp.status, 400);
    }
    assert_eq!(app.core.list_pairings().len(), 1);
    // A wrong code goes through the constant-time check and does not burn the entry.
    let resp = call("POST", by_id.clone(), json!({ "pair_code": "0000-0000" })).await;
    assert_eq!(resp.status, 409);
    assert_eq!(app.core.list_pairings().len(), 1);
    // The right code approves.
    let resp = call("POST", by_id, json!({ "pair_code": code })).await;
    assert_eq!(resp.status, 200);
    assert!(app.core.list_pairings().is_empty());
}

#[test]
fn main_mode_config_and_schedule_routes_need_step_up_and_audit_names() {
    let app = test_app();
    let mk = |m: &str, p: &str| test_req(m, p, Value::Null);
    assert!(step_up_reason(&app, &mk("PUT", "/api/main/mode")).is_some());
    assert!(step_up_reason(&app, &mk("PATCH", "/api/main/config")).is_some());
    assert!(step_up_reason(&app, &mk("PATCH", "/api/accounts/strategy")).is_some());
    assert!(step_up_reason(&app, &mk("PUT", "/api/roles")).is_some());
    assert!(step_up_reason(&app, &mk("DELETE", "/api/main/schedules/sch-1")).is_some());
    assert!(step_up_reason(&app, &mk("GET", "/api/main/config")).is_none());
    assert!(step_up_reason(&app, &mk("GET", "/api/main/schedules")).is_none());
    assert!(step_up_reason(&app, &mk("GET", "/api/accounts")).is_none());
    assert!(step_up_reason(&app, &mk("GET", "/api/roles")).is_none());
    // Existing rules are unchanged.
    assert!(step_up_reason(&app, &mk("PATCH", "/api/workers/w1/config")).is_some());
    assert!(step_up_reason(&app, &mk("PATCH", "/api/settings")).is_none());

    assert_eq!(
        admin_audit_action("PUT", "/api/main/mode"),
        ("main.mode".to_string(), None)
    );
    assert_eq!(
        admin_audit_action("PATCH", "/api/main/config"),
        ("main.config".to_string(), None)
    );
    assert_eq!(
        admin_audit_action("PATCH", "/api/accounts/strategy"),
        ("accounts.strategy.update".to_string(), None)
    );
    assert_eq!(
        admin_audit_action("PUT", "/api/roles"),
        ("roles.candidates.update".to_string(), None)
    );
    assert_eq!(
        admin_audit_action("DELETE", "/api/main/schedules/sch-1"),
        (
            "main.schedule.cancel".to_string(),
            Some("sch-1".to_string())
        )
    );
}
