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
    record_admin_audit(&audit, &req, AuditActor::new("admin_bearer"), &resp);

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
    record_admin_audit(&audit, &mid_req, AuditActor::new("admin_bearer"), &mid_resp);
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
        AuditActor::new("admin_bearer"),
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
    record_admin_audit(&audit, &mid_req, AuditActor::new("admin_bearer"), &err_resp);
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
async fn write_agent_sse_event_redacts_token_secret_for_every_role() {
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

    for level in [AdminLevel::Viewer, AdminLevel::Operator, AdminLevel::Admin] {
        let mut buf = Vec::new();
        write_agent_sse_event(&mut buf, &ev, level).await.unwrap();
        let frame = String::from_utf8(buf).unwrap();
        assert!(!frame.contains("mht_"));
        assert!(frame.contains("\"redacted\":true"));
    }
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
        source: "http".into(),
    };
    assert!(sanitize_fleet_alert(&resolved, None, AdminLevel::Admin).is_none());
}

#[test]
fn pairing_audit_actions_never_log_pair_code() {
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
    record_admin_audit(&audit, &req, AuditActor::new("admin_bearer"), &resp);
    let recs = audit.recent(&AuditQuery::default());
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].action, "worker.pair.approve");
    assert_eq!(recs[0].detail["pair_id"], "pr_deadbeef");
    let serialized = serde_json::to_string(&recs[0]).unwrap();
    assert!(
        !serialized.contains("ZXCV-BNMK"),
        "audit record leaked pair_code: {serialized}"
    );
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

        recordings: RecordingStore::open(None),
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
fn project_policy_routes_have_audit_names() {
    for field in ["net_policy", "podman_policy"] {
        let path = format!("/api/projects/proj-a/escape/{field}");
        assert_eq!(
            admin_audit_action("PUT", &path),
            (format!("project.{field}.set"), Some("proj-a".to_string()))
        );
    }
}

#[tokio::test]
async fn pairing_http_list_masks_pair_code_and_by_id_approve_requires_code() {
    use crate::admin::auth::AdminPrincipal;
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
        principal: AdminPrincipal {
            level: AdminLevel::Admin,
            token_id: "tk_test".into(),
            token_name: "test".into(),
        },
    };
    let actor = AuditActor::new("admin_bearer");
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
fn main_mode_config_and_schedule_routes_have_audit_names() {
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

// ---- S10(a3): freeze tests for the `sanitize_fleet_alert` projection (today's exact output) ----

fn fa_rmm(event: &str, data: Value, ts_ms: u64) -> FleetEvent {
    FleetEvent::RmmAlert {
        event: event.to_string(),
        data,
        ts_ms,
    }
}

fn fa_approval(approval_id: &str, worker_id: &str, created_ms: u64) -> FleetEvent {
    FleetEvent::WorkerApprovalRequested {
        approval_id: approval_id.to_string(),
        worker_id: worker_id.to_string(),
        task_id: Some("t-secret".to_string()),
        owner: "owner-secret".to_string(),
        title: "Bash: cat /etc/shadow".to_string(),
        created_ms,
    }
}

fn fa_enroll(worker_id: &str, ts_ms: u64) -> FleetEvent {
    FleetEvent::EnrollmentPending {
        worker_id: worker_id.to_string(),
        hostname: "internal.corp".to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        peer: "10.99.88.77:54321".to_string(),
        tags: vec!["secret-tag".to_string()],
        ts_ms,
    }
}

fn fa_provision(id: &str, kind: crate::provision::ProvisionKind) -> FleetEvent {
    FleetEvent::ProvisionRequested {
        id: id.to_string(),
        name: "name-secret".to_string(),
        kind,
        origin: "origin-secret".to_string(),
        note: "note-secret".to_string(),
        params_hash: "hash-secret".to_string(),
        expires_at: 1_700_000_000,
    }
}

fn fa_provision_worker(id: &str) -> FleetEvent {
    fa_provision(
        id,
        crate::provision::ProvisionKind::Worker {
            profile: crate::provision::Profile::Restricted,
            tags: vec!["gpu".to_string()],
        },
    )
}

fn fa_pairing(pair_id: &str, fingerprint: &str, hostname: &str, ts_ms: u64) -> FleetEvent {
    FleetEvent::PairingPending {
        pair_id: pair_id.to_string(),
        pair_code: "ABCD-EFGH".to_string(),
        fingerprint: fingerprint.to_string(),
        worker_name: Some("gpu-node".to_string()),
        hostname: hostname.to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        peer: "10.99.88.77:54321".to_string(),
        tags: vec!["gpu".to_string()],
        expires_at: 1_700_000_600,
        ts_ms,
    }
}

#[test]
fn fleet_alert_projection_exact_json_frozen() {
    let w64 = "a".repeat(64);
    let w100 = "a".repeat(100);
    let long_noisy = format!("!!{w100}");

    let cases: Vec<(&str, FleetEvent, Option<Value>)> = vec![
        // ---- worker.offline ----
        (
            "worker.offline",
            fa_rmm(
                "worker.offline",
                json!({"worker": "w1", "ip": "10.0.0.1"}),
                1000,
            ),
            Some(json!({
                "kind": "worker.offline",
                "title": "Worker offline",
                "body": "Worker w1 went offline",
                "tag": "worker.offline:w1",
                "worker_id": "w1",
                "ts_ms": 1000,
            })),
        ),
        (
            "worker.offline without worker => dropped",
            fa_rmm("worker.offline", json!({}), 1001),
            None,
        ),
        (
            "worker.offline non-string worker => dropped",
            fa_rmm("worker.offline", json!({"worker": 5}), 1002),
            None,
        ),
        // ---- safe_id ----
        (
            "safe_id strips weird chars",
            fa_rmm("worker.offline", json!({"worker": "w 1<x>"}), 1003),
            Some(json!({
                "kind": "worker.offline",
                "title": "Worker offline",
                "body": "Worker w1x went offline",
                "tag": "worker.offline:w1x",
                "worker_id": "w1x",
                "ts_ms": 1003,
            })),
        ),
        (
            "safe_id keeps - _ . : and drops non-ascii",
            fa_rmm("worker.offline", json!({"worker": "a-b_c.d:e\u{e9}"}), 1004),
            Some(json!({
                "kind": "worker.offline",
                "title": "Worker offline",
                "body": "Worker a-b_c.d:e went offline",
                "tag": "worker.offline:a-b_c.d:e",
                "worker_id": "a-b_c.d:e",
                "ts_ms": 1004,
            })),
        ),
        (
            "safe_id 64-char cap",
            fa_rmm("worker.offline", json!({"worker": w100.clone()}), 1005),
            Some(json!({
                "kind": "worker.offline",
                "title": "Worker offline",
                "body": format!("Worker {w64} went offline"),
                "tag": format!("worker.offline:{w64}"),
                "worker_id": w64.clone(),
                "ts_ms": 1005,
            })),
        ),
        (
            "safe_id cap applies after filtering",
            fa_rmm("worker.offline", json!({"worker": long_noisy}), 1006),
            Some(json!({
                "kind": "worker.offline",
                "title": "Worker offline",
                "body": format!("Worker {w64} went offline"),
                "tag": format!("worker.offline:{w64}"),
                "worker_id": w64.clone(),
                "ts_ms": 1006,
            })),
        ),
        // ---- disk.high ----
        (
            "disk.high 91.6 rounds to 92%",
            fa_rmm("disk.high", json!({"worker": "w1", "disk_pct": 91.6}), 2000),
            Some(json!({
                "kind": "disk.high",
                "title": "High disk usage",
                "body": "Worker w1 disk usage at 92%",
                "tag": "disk.high:w1",
                "worker_id": "w1",
                "ts_ms": 2000,
            })),
        ),
        (
            "disk.high integer pct",
            fa_rmm("disk.high", json!({"worker": "w1", "disk_pct": 91}), 2001),
            Some(json!({
                "kind": "disk.high",
                "title": "High disk usage",
                "body": "Worker w1 disk usage at 91%",
                "tag": "disk.high:w1",
                "worker_id": "w1",
                "ts_ms": 2001,
            })),
        ),
        (
            "disk.high clamps above 100",
            fa_rmm(
                "disk.high",
                json!({"worker": "w1", "disk_pct": 150.0}),
                2002,
            ),
            Some(json!({
                "kind": "disk.high",
                "title": "High disk usage",
                "body": "Worker w1 disk usage at 100%",
                "tag": "disk.high:w1",
                "worker_id": "w1",
                "ts_ms": 2002,
            })),
        ),
        (
            "disk.high clamps below 0",
            fa_rmm("disk.high", json!({"worker": "w1", "disk_pct": -5.0}), 2003),
            Some(json!({
                "kind": "disk.high",
                "title": "High disk usage",
                "body": "Worker w1 disk usage at 0%",
                "tag": "disk.high:w1",
                "worker_id": "w1",
                "ts_ms": 2003,
            })),
        ),
        (
            "disk.high without disk_pct",
            fa_rmm("disk.high", json!({"worker": "w1"}), 2004),
            Some(json!({
                "kind": "disk.high",
                "title": "High disk usage",
                "body": "Worker w1 disk usage high",
                "tag": "disk.high:w1",
                "worker_id": "w1",
                "ts_ms": 2004,
            })),
        ),
        (
            "disk.high non-numeric disk_pct",
            fa_rmm("disk.high", json!({"worker": "w1", "disk_pct": "91"}), 2005),
            Some(json!({
                "kind": "disk.high",
                "title": "High disk usage",
                "body": "Worker w1 disk usage high",
                "tag": "disk.high:w1",
                "worker_id": "w1",
                "ts_ms": 2005,
            })),
        ),
        (
            "disk.high without worker => dropped",
            fa_rmm("disk.high", json!({"disk_pct": 91.6}), 2006),
            None,
        ),
        // ---- task.failed ----
        (
            "task.failed single worker + task_id",
            fa_rmm(
                "task.failed",
                json!({"worker": "w1", "task_id": "t-9", "command": "curl SECRET", "stderr": "pw=1"}),
                3000,
            ),
            Some(json!({
                "kind": "task.failed",
                "title": "Task failed",
                "body": "Task t-9 failed on worker w1",
                "tag": "task.failed:t-9",
                "worker_id": "w1",
                "ts_ms": 3000,
            })),
        ),
        (
            "task.failed workers array + job_id",
            fa_rmm(
                "task.failed",
                json!({"workers": ["w1", "w2"], "job_id": "j-7"}),
                3001,
            ),
            Some(json!({
                "kind": "task.failed",
                "title": "Task failed",
                "body": "Task j-7 failed on worker w1",
                "tag": "task.failed:j-7",
                "worker_id": "w1",
                "ts_ms": 3001,
            })),
        ),
        (
            "task.failed neither worker nor id (no worker_id key)",
            fa_rmm("task.failed", json!({}), 3002),
            Some(json!({
                "kind": "task.failed",
                "title": "Task failed",
                "body": "Task failed",
                "tag": "task.failed",
                "ts_ms": 3002,
            })),
        ),
        (
            "task.failed worker only",
            fa_rmm("task.failed", json!({"worker": "w1"}), 3003),
            Some(json!({
                "kind": "task.failed",
                "title": "Task failed",
                "body": "Task failed on worker w1",
                "tag": "task.failed:w1",
                "worker_id": "w1",
                "ts_ms": 3003,
            })),
        ),
        (
            "task.failed task_id only (no worker_id key)",
            fa_rmm("task.failed", json!({"task_id": "t-9"}), 3004),
            Some(json!({
                "kind": "task.failed",
                "title": "Task failed",
                "body": "Task t-9 failed",
                "tag": "task.failed:t-9",
                "ts_ms": 3004,
            })),
        ),
        (
            "task.failed task_id wins over job_id",
            fa_rmm(
                "task.failed",
                json!({"worker": "w1", "task_id": "t-1", "job_id": "j-1"}),
                3005,
            ),
            Some(json!({
                "kind": "task.failed",
                "title": "Task failed",
                "body": "Task t-1 failed on worker w1",
                "tag": "task.failed:t-1",
                "worker_id": "w1",
                "ts_ms": 3005,
            })),
        ),
        (
            "task.failed non-string task_id masks job_id (quirk)",
            fa_rmm(
                "task.failed",
                json!({"worker": "w1", "task_id": 5, "job_id": "j-1"}),
                3006,
            ),
            Some(json!({
                "kind": "task.failed",
                "title": "Task failed",
                "body": "Task failed on worker w1",
                "tag": "task.failed:w1",
                "worker_id": "w1",
                "ts_ms": 3006,
            })),
        ),
        (
            "task.failed task_id empty after safe_id masks job_id (quirk)",
            fa_rmm(
                "task.failed",
                json!({"worker": "w1", "task_id": "<>", "job_id": "j-1"}),
                3007,
            ),
            Some(json!({
                "kind": "task.failed",
                "title": "Task failed",
                "body": "Task failed on worker w1",
                "tag": "task.failed:w1",
                "worker_id": "w1",
                "ts_ms": 3007,
            })),
        ),
        (
            "task.failed single worker wins over workers array",
            fa_rmm(
                "task.failed",
                json!({"worker": "w1", "workers": ["w2"]}),
                3008,
            ),
            Some(json!({
                "kind": "task.failed",
                "title": "Task failed",
                "body": "Task failed on worker w1",
                "tag": "task.failed:w1",
                "worker_id": "w1",
                "ts_ms": 3008,
            })),
        ),
        (
            "task.failed empty workers array (no worker_id key)",
            fa_rmm("task.failed", json!({"workers": []}), 3009),
            Some(json!({
                "kind": "task.failed",
                "title": "Task failed",
                "body": "Task failed",
                "tag": "task.failed",
                "ts_ms": 3009,
            })),
        ),
        (
            "task.failed worker empty after safe_id keeps empty worker_id (quirk)",
            fa_rmm("task.failed", json!({"worker": "<>"}), 3010),
            Some(json!({
                "kind": "task.failed",
                "title": "Task failed",
                "body": "Task failed on worker ",
                "tag": "task.failed:",
                "worker_id": "",
                "ts_ms": 3010,
            })),
        ),
        // ---- task.interrupted ----
        (
            "task.interrupted",
            fa_rmm("task.interrupted", json!({"worker": "w1"}), 4000),
            Some(json!({
                "kind": "task.interrupted",
                "title": "Task interrupted",
                "body": "Task interrupted on worker w1",
                "tag": "task.interrupted:w1",
                "worker_id": "w1",
                "ts_ms": 4000,
            })),
        ),
        (
            "task.interrupted without worker => dropped",
            fa_rmm("task.interrupted", json!({}), 4001),
            None,
        ),
        // ---- token.expiring ----
        (
            "token.expiring token_id + name",
            fa_rmm(
                "token.expiring",
                json!({"token_id": "tk_1", "name": "ci-bot", "secret": "mht_nope"}),
                5000,
            ),
            Some(json!({
                "kind": "token.expiring",
                "title": "Token expiring soon",
                "body": "Token ci-bot (tk_1) is expiring soon",
                "tag": "token.expiring:tk_1",
                "ts_ms": 5000,
            })),
        ),
        (
            "token.expiring token_id only (name falls back to id)",
            fa_rmm("token.expiring", json!({"token_id": "tk_1"}), 5001),
            Some(json!({
                "kind": "token.expiring",
                "title": "Token expiring soon",
                "body": "Token tk_1 (tk_1) is expiring soon",
                "tag": "token.expiring:tk_1",
                "ts_ms": 5001,
            })),
        ),
        (
            "token.expiring neither",
            fa_rmm("token.expiring", json!({}), 5002),
            Some(json!({
                "kind": "token.expiring",
                "title": "Token expiring soon",
                "body": "An access token is expiring soon",
                "tag": "token.expiring:",
                "ts_ms": 5002,
            })),
        ),
        (
            "token.expiring name only is ignored for body",
            fa_rmm("token.expiring", json!({"name": "ci-bot"}), 5003),
            Some(json!({
                "kind": "token.expiring",
                "title": "Token expiring soon",
                "body": "An access token is expiring soon",
                "tag": "token.expiring:",
                "ts_ms": 5003,
            })),
        ),
        (
            "token.expiring name sanitized",
            fa_rmm(
                "token.expiring",
                json!({"token_id": "tk 1!", "name": "ci bot<x>"}),
                5004,
            ),
            Some(json!({
                "kind": "token.expiring",
                "title": "Token expiring soon",
                "body": "Token cibotx (tk1) is expiring soon",
                "tag": "token.expiring:tk1",
                "ts_ms": 5004,
            })),
        ),
        // ---- unknown RMM events ----
        (
            "custom.thing with worker",
            fa_rmm("custom.thing", json!({"worker": "w1", "x": "secret"}), 6000),
            Some(json!({
                "kind": "custom.thing",
                "title": "Fleet alert",
                "body": "Alert custom.thing on worker w1",
                "tag": "alert:custom.thing",
                "worker_id": "w1",
                "ts_ms": 6000,
            })),
        ),
        (
            "custom.thing without worker (no worker_id key)",
            fa_rmm("custom.thing", json!({"x": "secret"}), 6001),
            Some(json!({
                "kind": "custom.thing",
                "title": "Fleet alert",
                "body": "Fleet alert: custom.thing",
                "tag": "alert:custom.thing",
                "ts_ms": 6001,
            })),
        ),
        (
            "custom event name sanitized",
            fa_rmm("my event/x<y>", json!({}), 6002),
            Some(json!({
                "kind": "myeventxy",
                "title": "Fleet alert",
                "body": "Fleet alert: myeventxy",
                "tag": "alert:myeventxy",
                "ts_ms": 6002,
            })),
        ),
        (
            "empty event name",
            fa_rmm("", json!({}), 6003),
            Some(json!({
                "kind": "",
                "title": "Fleet alert",
                "body": "Fleet alert: ",
                "tag": "alert:",
                "ts_ms": 6003,
            })),
        ),
        (
            "custom.thing non-string worker treated as absent",
            fa_rmm("custom.thing", json!({"worker": 5}), 6004),
            Some(json!({
                "kind": "custom.thing",
                "title": "Fleet alert",
                "body": "Fleet alert: custom.thing",
                "tag": "alert:custom.thing",
                "ts_ms": 6004,
            })),
        ),
        // ---- typed (non-RMM) variants ----
        (
            "WorkerApprovalRequested (ts_ms = created_ms)",
            fa_approval("ap-42", "w1", 7000),
            Some(json!({
                "kind": "approval.requested",
                "title": "Approval requested",
                "body": "Worker w1 is awaiting approval (ap-42)",
                "tag": "approval:ap-42",
                "worker_id": "w1",
                "ts_ms": 7000,
            })),
        ),
        (
            "WorkerApprovalRequested ids sanitized",
            fa_approval("ap 4/2", "w 1<x>", 7001),
            Some(json!({
                "kind": "approval.requested",
                "title": "Approval requested",
                "body": "Worker w1x is awaiting approval (ap42)",
                "tag": "approval:ap42",
                "worker_id": "w1x",
                "ts_ms": 7001,
            })),
        ),
        (
            "EnrollmentPending",
            fa_enroll("w-new", 8000),
            Some(json!({
                "kind": "enrollment.pending",
                "title": "Worker enrollment pending",
                "body": "Worker w-new is awaiting enrollment approval",
                "tag": "enrollment:w-new",
                "worker_id": "w-new",
                "ts_ms": 8000,
            })),
        ),
        (
            "ProvisionRequested Worker (NO ts_ms, NO worker_id)",
            fa_provision_worker("pv-1"),
            Some(json!({
                "kind": "provision.requested",
                "title": "Provision request",
                "body": "Request pv-1 is awaiting approval",
                "tag": "provision:pv-1",
            })),
        ),
        (
            "ProvisionRequested Reactivate (same shape, no worker_id)",
            fa_provision(
                "pv 2/x",
                crate::provision::ProvisionKind::Reactivate {
                    worker_id: "w-9".to_string(),
                },
            ),
            Some(json!({
                "kind": "provision.requested",
                "title": "Provision request",
                "body": "Request pv2x is awaiting approval",
                "tag": "provision:pv2x",
            })),
        ),
        (
            "PairingPending (ts_ms present, NO worker_id)",
            fa_pairing("pr_a1b2", "sha256:0123", "worker-host-1", 9000),
            Some(json!({
                "kind": "pairing.pending",
                "title": "Worker pairing pending",
                "body": "Host worker-host-1 (sha256:0123) is awaiting pairing approval",
                "tag": "pairing:pr_a1b2",
                "ts_ms": 9000,
            })),
        ),
        (
            "PairingPending fields sanitized",
            fa_pairing("pr a/1", "sha256:ab cd", "my host<1>", 9001),
            Some(json!({
                "kind": "pairing.pending",
                "title": "Worker pairing pending",
                "body": "Host myhost1 (sha256:abcd) is awaiting pairing approval",
                "tag": "pairing:pra1",
                "ts_ms": 9001,
            })),
        ),
        // ---- *Resolved => None ----
        (
            "WorkerApprovalResolved",
            FleetEvent::WorkerApprovalResolved {
                approval_id: "ap-42".to_string(),
                worker_id: "w1".to_string(),
                allowed: true,
                by: "admin".to_string(),
                source: "http".to_string(),
            },
            None,
        ),
        (
            "EnrollmentResolved",
            FleetEvent::EnrollmentResolved {
                worker_id: "w-new".to_string(),
                approved: true,
                by: "admin".to_string(),
            },
            None,
        ),
        (
            "ProvisionResolved",
            FleetEvent::ProvisionResolved {
                id: "pv-1".to_string(),
                approved: true,
                by: "admin".to_string(),
                source: "http".to_string(),
            },
            None,
        ),
        (
            "PairingResolved",
            FleetEvent::PairingResolved {
                pair_id: "pr_a1b2".to_string(),
                worker_id: Some("w-paired".to_string()),
                approved: true,
                by: "admin".to_string(),
                source: "http".to_string(),
            },
            None,
        ),
    ];

    for (label, ev, expected) in cases {
        assert_eq!(
            sanitize_fleet_alert(&ev, None, AdminLevel::Admin),
            expected,
            "case: {label}"
        );
    }
}

#[test]
fn fleet_alert_projection_audience_frozen() {
    let scope: HashSet<String> = ["w1".to_string()].into_iter().collect();
    let names = ["viewer", "operator", "admin"];
    let levels = || [AdminLevel::Viewer, AdminLevel::Operator, AdminLevel::Admin];

    const ALL: [bool; 6] = [true; 6];
    // Worker-scoped kinds: visible to every level when unscoped; scoped only for in-scope workers.
    const IN_SCOPE_ONLY: [bool; 6] = [false, false, false, true, true, true];
    // Admin-only kinds: only unscoped Admin sees them.
    const ADMIN_UNSCOPED_ONLY: [bool; 6] = [false, false, false, false, false, true];
    const NEVER: [bool; 6] = [false; 6];

    // Expected visibility order: [scoped Viewer, scoped Operator, scoped Admin,
    //                             unscoped Viewer, unscoped Operator, unscoped Admin].
    let rows: Vec<(&str, FleetEvent, [bool; 6])> = vec![
        (
            "worker.offline w1",
            fa_rmm("worker.offline", json!({"worker": "w1"}), 1),
            ALL,
        ),
        (
            "worker.offline w2",
            fa_rmm("worker.offline", json!({"worker": "w2"}), 1),
            IN_SCOPE_ONLY,
        ),
        (
            "worker.offline none",
            fa_rmm("worker.offline", json!({}), 1),
            NEVER,
        ),
        (
            "disk.high w1",
            fa_rmm("disk.high", json!({"worker": "w1"}), 1),
            ALL,
        ),
        (
            "disk.high w2",
            fa_rmm("disk.high", json!({"worker": "w2"}), 1),
            IN_SCOPE_ONLY,
        ),
        (
            "task.interrupted w1",
            fa_rmm("task.interrupted", json!({"worker": "w1"}), 1),
            ALL,
        ),
        (
            "task.interrupted w2",
            fa_rmm("task.interrupted", json!({"worker": "w2"}), 1),
            IN_SCOPE_ONLY,
        ),
        (
            "task.failed single w1",
            fa_rmm("task.failed", json!({"worker": "w1"}), 1),
            ALL,
        ),
        (
            "task.failed single w2",
            fa_rmm("task.failed", json!({"worker": "w2"}), 1),
            IN_SCOPE_ONLY,
        ),
        (
            "task.failed workers [w2,w1] (partial)",
            fa_rmm("task.failed", json!({"workers": ["w2", "w1"]}), 1),
            ALL,
        ),
        (
            "task.failed workers [w2,w3] (none visible)",
            fa_rmm("task.failed", json!({"workers": ["w2", "w3"]}), 1),
            IN_SCOPE_ONLY,
        ),
        (
            "task.failed workers []",
            fa_rmm("task.failed", json!({"workers": []}), 1),
            IN_SCOPE_ONLY,
        ),
        (
            "task.failed no worker",
            fa_rmm("task.failed", json!({"task_id": "t-1"}), 1),
            IN_SCOPE_ONLY,
        ),
        (
            "token.expiring",
            fa_rmm("token.expiring", json!({"token_id": "tk_1"}), 1),
            ADMIN_UNSCOPED_ONLY,
        ),
        (
            "custom.thing w1",
            fa_rmm("custom.thing", json!({"worker": "w1"}), 1),
            ALL,
        ),
        (
            "custom.thing w2",
            fa_rmm("custom.thing", json!({"worker": "w2"}), 1),
            IN_SCOPE_ONLY,
        ),
        (
            "custom.thing no worker",
            fa_rmm("custom.thing", json!({}), 1),
            IN_SCOPE_ONLY,
        ),
        ("approval w1", fa_approval("ap-1", "w1", 1), ALL),
        ("approval w2", fa_approval("ap-1", "w2", 1), IN_SCOPE_ONLY),
        (
            "enrollment.pending",
            fa_enroll("w1", 1),
            ADMIN_UNSCOPED_ONLY,
        ),
        (
            "provision.requested",
            fa_provision_worker("pv-1"),
            ADMIN_UNSCOPED_ONLY,
        ),
        (
            "pairing.pending",
            fa_pairing("pr_1", "sha256:0", "h", 1),
            ADMIN_UNSCOPED_ONLY,
        ),
        (
            "WorkerApprovalResolved",
            FleetEvent::WorkerApprovalResolved {
                approval_id: "ap-1".to_string(),
                worker_id: "w1".to_string(),
                allowed: false,
                by: "admin".to_string(),
                source: "http".to_string(),
            },
            NEVER,
        ),
        (
            "EnrollmentResolved",
            FleetEvent::EnrollmentResolved {
                worker_id: "w1".to_string(),
                approved: false,
                by: "admin".to_string(),
            },
            NEVER,
        ),
        (
            "ProvisionResolved",
            FleetEvent::ProvisionResolved {
                id: "pv-1".to_string(),
                approved: false,
                by: "admin".to_string(),
                source: "http".to_string(),
            },
            NEVER,
        ),
        (
            "PairingResolved",
            FleetEvent::PairingResolved {
                pair_id: "pr_1".to_string(),
                worker_id: None,
                approved: false,
                by: "admin".to_string(),
                source: "http".to_string(),
            },
            NEVER,
        ),
    ];

    for (label, ev, expected) in &rows {
        for (i, level) in levels().into_iter().enumerate() {
            let scoped = sanitize_fleet_alert(ev, Some(&scope), level).is_some();
            assert_eq!(
                scoped, expected[i],
                "case: {label} scoped={{w1}} level={}",
                names[i]
            );
            let unscoped = sanitize_fleet_alert(ev, None, level).is_some();
            assert_eq!(
                unscoped,
                expected[3 + i],
                "case: {label} unscoped level={}",
                names[i]
            );
        }
    }

    // Partially in-scope `workers` array keeps the first VISIBLE worker (scoped), while the
    // unscoped projection keeps the first listed worker. Level does not change the payload.
    let partial = fa_rmm(
        "task.failed",
        json!({"workers": ["w2", "w1", "w3"], "job_id": "j-7"}),
        3300,
    );
    for level in levels() {
        assert_eq!(
            sanitize_fleet_alert(&partial, Some(&scope), level),
            Some(json!({
                "kind": "task.failed",
                "title": "Task failed",
                "body": "Task j-7 failed on worker w1",
                "tag": "task.failed:j-7",
                "worker_id": "w1",
                "ts_ms": 3300,
            }))
        );
        assert_eq!(
            sanitize_fleet_alert(&partial, None, level),
            Some(json!({
                "kind": "task.failed",
                "title": "Task failed",
                "body": "Task j-7 failed on worker w2",
                "tag": "task.failed:j-7",
                "worker_id": "w2",
                "ts_ms": 3300,
            }))
        );
    }

    // Scoped unknown alert for an in-scope worker keeps the worker_id; scoped payload equals
    // the unscoped payload (scope only filters, never rewrites).
    let custom = fa_rmm("custom.thing", json!({"worker": "w1"}), 6600);
    assert_eq!(
        sanitize_fleet_alert(&custom, Some(&scope), AdminLevel::Viewer),
        sanitize_fleet_alert(&custom, None, AdminLevel::Admin)
    );
}
