use super::*;
use crate::fleet::audit::AuditQuery;
use crate::fleet::proto::FleetServerConfig;
use crate::fleet::server::FleetState;

#[test]
fn untrusted_worker_report_is_bannered_and_capped_g11() {
    // Short output keeps its content, prefixed with the untrusted banner.
    let out = format_untrusted_worker_report("hello\nworld");
    assert!(out.starts_with("[untrusted worker output]\n"), "{out}");
    assert!(out.contains("hello\nworld"));

    // Oversized output is truncated on a char boundary under the cap.
    let big = "x".repeat(ADMIN_AGENT_WORKER_OUTPUT_MAX_BYTES + 100);
    let capped = format_untrusted_worker_report(&big);
    assert_eq!(
        capped.len(),
        "[untrusted worker output]\n".len() + ADMIN_AGENT_WORKER_OUTPUT_MAX_BYTES
    );

    // Multi-byte characters are never split.
    let unicode = "é".repeat(ADMIN_AGENT_WORKER_OUTPUT_MAX_BYTES);
    let capped_unicode = format_untrusted_worker_report(&unicode);
    let body = capped_unicode
        .strip_prefix("[untrusted worker output]\n")
        .unwrap();
    assert!(body.chars().all(|c| c == 'é'));
}

fn agent(autoapprove: bool) -> (Arc<FleetState>, Arc<AdminAgent>) {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let agent = AdminAgent::new(
        state.admin_core(),
        AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: Some("cat".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            autoapprove,
            ..AdminAgentConfig::default()
        },
    );
    (state, agent)
}

fn opt(id: &str, kind: &str) -> PermissionOption {
    PermissionOption {
        option_id: id.to_string(),
        name: id.to_string(),
        kind: kind.to_string(),
    }
}

#[test]
fn reject_permission_response_never_picks_always_or_allow() {
    // reject_once wins even when reject_always is listed first.
    let r = reject_permission_response(&[
        opt("a", "reject_always"),
        opt("b", "allow_once"),
        opt("c", "reject_once"),
    ]);
    assert_eq!(r["outcome"]["outcome"], "selected");
    assert_eq!(r["outcome"]["optionId"], "c");

    // Other non-"always" reject kinds are the fallback.
    let r = reject_permission_response(&[opt("a", "reject_always"), opt("d", "reject_temp")]);
    assert_eq!(r["outcome"]["optionId"], "d");

    // Only reject_always available -> cancelled (never persist a deny).
    let r = reject_permission_response(&[opt("a", "reject_always")]);
    assert_eq!(r["outcome"]["outcome"], "cancelled");

    // Only allow options -> cancelled, never allow.
    let r = reject_permission_response(&[opt("a", "allow_once"), opt("b", "allow_always")]);
    assert_eq!(r["outcome"]["outcome"], "cancelled");

    // No options -> cancelled.
    let r = reject_permission_response(&[]);
    assert_eq!(r["outcome"]["outcome"], "cancelled");
}

#[tokio::test]
async fn unknown_admin_tool_returns_tool_error_not_rpc_error() {
    let (_state, agent) = agent(false);
    let res = agent
        .handle_admin_tool_call(&json!({ "name": "no_such_tool", "arguments": {} }))
        .await
        .expect("unknown tool must be a normal tool result");
    assert_eq!(res["isError"], true);
    assert!(
        res["output"]
            .as_str()
            .unwrap()
            .contains("unknown admin tool: no_such_tool")
    );

    // Missing `name` stays a protocol error.
    let err = agent
        .handle_admin_tool_call(&json!({ "arguments": {} }))
        .await
        .unwrap_err();
    assert_eq!(err.0, -32602);
}

fn principal(level: AdminLevel) -> AdminPrincipal {
    AdminPrincipal {
        level,
        token_id: format!("tk_{level}"),
        token_name: format!("{level}-user"),
    }
}

fn set_principal(agent: &AdminAgent, level: AdminLevel) {
    *agent.active_principal.lock().unwrap() = Some(principal(level));
}

async fn wait_pending(agent: &AdminAgent) -> String {
    loop {
        let id = agent
            .pending_approvals
            .lock()
            .unwrap()
            .keys()
            .next()
            .cloned();
        if let Some(id) = id {
            return id;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Runs a tool call and resolves its approval as an admin-level approver.
async fn call_approved(agent: &Arc<AdminAgent>, name: &str, args: Value) -> Value {
    let a2 = Arc::clone(agent);
    let params = json!({ "name": name, "arguments": args });
    let run = tokio::spawn(async move { a2.handle_admin_tool_call(&params).await.unwrap() });
    let req_id = wait_pending(agent).await;
    assert_eq!(
        agent.approve(&req_id, true, &principal(AdminLevel::Admin)),
        ApproveOutcome::Resolved
    );
    run.await.unwrap()
}

fn records(state: &FleetState, prefix: &str) -> Vec<crate::fleet::audit::AuditRecord> {
    state.audit.recent(&AuditQuery {
        action_prefix: Some(prefix.to_string()),
        ..Default::default()
    })
}

#[tokio::test]
async fn agent_mutations_are_audited_without_secrets() {
    let (state, agent) = agent(true);
    set_principal(&agent, AdminLevel::Admin);

    // No operator UI is connected: create fails, token is auto-revoked, secret never logged.
    // Token mutations need approval even with autoapprove on.
    let out = call_approved(
        &agent,
        "admin_tokens",
        json!({ "action": "create", "name": "box", "role": "worker", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(out["isError"], true);
    let create = records(&state, "token.create");
    assert_eq!(create.len(), 1);
    assert_eq!(create[0].actor.role.as_deref(), Some("admin_agent"));
    assert_eq!(
        create[0].actor.token_id.as_deref(),
        Some("internal:admin-agent")
    );
    assert_eq!(create[0].detail["name"], "box");
    assert_eq!(create[0].detail["on_behalf_of"]["level"], "admin");
    assert_eq!(create[0].detail["on_behalf_of"]["token_id"], "tk_admin");
    assert!(
        create[0]
            .target
            .as_deref()
            .is_some_and(|t| t.starts_with("tk_")),
        "{:?}",
        create[0]
    );
    assert_eq!(create[0].outcome, AuditOutcome::Error);
    assert!(!serde_json::to_string(&create).unwrap().contains("mht_"));

    let out = call_approved(
        &agent,
        "admin_tokens",
        json!({ "action": "freeze", "id": "tok_missing" }),
    )
    .await;
    assert_eq!(out["isError"], true);
    let freeze = records(&state, "token.freeze");
    assert_eq!(freeze.len(), 1);
    assert_eq!(freeze[0].target.as_deref(), Some("tok_missing"));
    assert_eq!(freeze[0].outcome, AuditOutcome::Error);

    // G11: even with autoapprove on, a mutating call (disconnect) needs approval.
    let out = call_approved(
        &agent,
        "admin_connections",
        json!({ "action": "disconnect", "conn_id": 4242 }),
    )
    .await;
    assert_eq!(out["isError"], true);
    let disc = records(&state, "conn.disconnect");
    assert_eq!(disc.len(), 1);
    assert_eq!(disc[0].target.as_deref(), Some("conn:4242"));
}

#[tokio::test]
async fn approval_decisions_are_audited_with_summary() {
    let (state, agent) = agent(false);
    let a2 = Arc::clone(&agent);
    let run = tokio::spawn(async move {
        a2.handle_admin_tool_call(&json!({
            "name": "admin_connections",
            "arguments": { "action": "disconnect", "conn_id": 1 }
        }))
        .await
        .unwrap()
    });
    let req_id = loop {
        let id = agent
            .pending_approvals
            .lock()
            .unwrap()
            .keys()
            .next()
            .cloned();
        if let Some(id) = id {
            break id;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(
        agent.approve(&req_id, false, &principal(AdminLevel::Operator)),
        ApproveOutcome::Resolved
    );
    let out = run.await.unwrap();
    assert_eq!(out["isError"], true);

    let recs = records(&state, "admin_agent.approval");
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].outcome, AuditOutcome::Denied);
    assert_eq!(recs[0].detail["tool"], "admin_connections");
    assert_eq!(recs[0].detail["allowed"], false);
    assert_eq!(recs[0].detail["timed_out"], false);
    assert_eq!(recs[0].detail["cancelled"], false);
    assert_eq!(recs[0].detail["req_id"], req_id.as_str());
    assert!(
        recs[0].detail["summary"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    assert!(records(&state, "conn.disconnect").is_empty());
}

#[tokio::test]
async fn approval_cancelled_by_reset_is_audited_as_cancelled() {
    let (state, agent) = agent(false);
    let a2 = Arc::clone(&agent);
    let run = tokio::spawn(async move {
        a2.handle_admin_tool_call(&json!({
            "name": "admin_connections",
            "arguments": { "action": "disconnect", "conn_id": 1 }
        }))
        .await
        .unwrap()
    });
    let req_id = loop {
        let id = agent
            .pending_approvals
            .lock()
            .unwrap()
            .keys()
            .next()
            .cloned();
        if let Some(id) = id {
            break id;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    agent.reject_all_pending_approvals(false);
    let out = run.await.unwrap();
    assert_eq!(out["isError"], true);
    let recs = records(&state, "admin_agent.approval");
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].detail["cancelled"], true);
    assert_eq!(recs[0].detail["allowed"], false);
    assert_eq!(recs[0].detail["req_id"], req_id.as_str());
    assert_eq!(recs[0].error.as_deref(), Some("cancelled (agent reset)"));
}

#[tokio::test]
async fn operator_prompt_cannot_mutate_tokens() {
    let (state, agent) = agent(true);
    set_principal(&agent, AdminLevel::Operator);
    for args in [
        json!({
            "action": "create",
            "name": "x",
            "role": "ctl",
            "ttl_secs": 3600,
            "scope": { "actions": ["list"] }
        }),
        json!({ "action": "freeze", "id": "tk_1" }),
        json!({ "action": "unfreeze", "id": "tk_1" }),
        json!({ "action": "revoke", "id": "tk_1" }),
    ] {
        let out = agent
            .handle_admin_tool_call(&json!({ "name": "admin_tokens", "arguments": args }))
            .await
            .unwrap();
        assert_eq!(out["isError"], true, "{args}");
        assert!(
            out["output"].as_str().unwrap().contains("admin-level"),
            "{out}"
        );
    }
    assert!(agent.pending_approvals.lock().unwrap().is_empty());
    assert!(state.admin_core().list_tokens().is_empty());
    let refused = records(&state, "admin_agent.refused");
    assert_eq!(refused.len(), 4);
    assert_eq!(refused[0].detail["on_behalf_of"]["level"], "operator");
    // Read-only list stays allowed.
    let out = agent
        .handle_admin_tool_call(
            &json!({ "name": "admin_tokens", "arguments": { "action": "list" } }),
        )
        .await
        .unwrap();
    assert_eq!(out["isError"], false);
}

#[tokio::test]
async fn admin_prompt_token_mutation_needs_admin_approver() {
    let (state, agent) = agent(true);
    let core = state.admin_core();
    let created = core
        .create_token_with("w", Role::Worker, CreateTokenOpts::default())
        .unwrap();
    set_principal(&agent, AdminLevel::Admin);

    let a2 = Arc::clone(&agent);
    let id = created.view.id.clone();
    let run = tokio::spawn(async move {
        a2.handle_admin_tool_call(&json!({
            "name": "admin_tokens",
            "arguments": { "action": "freeze", "id": id }
        }))
        .await
        .unwrap()
    });
    let req_id = wait_pending(&agent).await;
    let view = agent.status().pending_approvals.remove(0);
    assert_eq!(view.required_level, AdminLevel::Admin);

    // Operator approver is refused and the entry stays pending.
    assert_eq!(
        agent.approve(&req_id, true, &principal(AdminLevel::Operator)),
        ApproveOutcome::Forbidden {
            required: AdminLevel::Admin
        }
    );
    assert_eq!(agent.status().pending_approvals.len(), 1);
    assert_eq!(
        agent.approve(&req_id, true, &principal(AdminLevel::Viewer)),
        ApproveOutcome::Forbidden {
            required: AdminLevel::Admin
        }
    );

    assert_eq!(
        agent.approve(&req_id, true, &principal(AdminLevel::Admin)),
        ApproveOutcome::Resolved
    );
    let out = run.await.unwrap();
    assert_eq!(out["isError"], false, "{out}");
    let tok = core
        .list_tokens()
        .into_iter()
        .find(|t| t.id == created.view.id)
        .unwrap();
    assert_eq!(tok.status, crate::fleet::tokens::TokenStatus::Frozen);
    assert_eq!(
        records(&state, "token.freeze")[0].detail["on_behalf_of"]["token_name"],
        "admin-user"
    );
}

#[tokio::test]
async fn operator_can_approve_non_token_tools() {
    let (_state, agent) = agent(false);
    set_principal(&agent, AdminLevel::Operator);
    let a2 = Arc::clone(&agent);
    let run = tokio::spawn(async move {
        a2.handle_admin_tool_call(&json!({
            "name": "admin_connections",
            "arguments": { "action": "disconnect", "conn_id": 1 }
        }))
        .await
        .unwrap()
    });
    let req_id = wait_pending(&agent).await;
    assert_eq!(
        agent.status().pending_approvals[0].required_level,
        AdminLevel::Operator
    );
    assert_eq!(
        agent.approve(&req_id, true, &principal(AdminLevel::Operator)),
        ApproveOutcome::Resolved
    );
    run.await.unwrap();
}

#[tokio::test]
async fn agent_never_touches_admin_panel_tokens() {
    let (state, agent) = agent(true);
    let core = state.admin_core();
    let panel = core
        .create_token_with(
            "panel",
            Role::Admin,
            CreateTokenOpts {
                admin_level: Some(AdminLevel::Operator),
                ..Default::default()
            },
        )
        .unwrap();
    set_principal(&agent, AdminLevel::Admin);
    for action in ["freeze", "unfreeze", "revoke"] {
        let out = agent
            .handle_admin_tool_call(&json!({
                "name": "admin_tokens",
                "arguments": { "action": action, "id": panel.view.id }
            }))
            .await
            .unwrap();
        assert_eq!(out["isError"], true, "{action}");
        assert!(out["output"].as_str().unwrap().contains("admin-panel"));
    }
    assert!(agent.pending_approvals.lock().unwrap().is_empty());
    let tok = core
        .list_tokens()
        .into_iter()
        .find(|t| t.id == panel.view.id)
        .unwrap();
    assert_eq!(tok.status, crate::fleet::tokens::TokenStatus::Active);
}

#[tokio::test]
async fn g1_secret_only_delivered_to_admin_subscribers_never_viewer_or_operator() {
    let (state, agent) = agent(false);
    set_principal(&agent, AdminLevel::Admin);

    let (_vr, mut viewer_rx) = agent.subscribe_for(AdminLevel::Viewer, None);
    let (_or, mut operator_rx) = agent.subscribe_for(AdminLevel::Operator, None);
    let (_ar, mut admin_rx) = agent.subscribe_for(AdminLevel::Admin, None);
    // Default subscribe() must also be fail-safe (Viewer).
    let (_dr, mut default_rx) = agent.subscribe(None);

    let out = call_approved(
        &agent,
        "admin_tokens",
        json!({ "action": "create", "name": "scoped-w", "role": "worker", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(out["isError"], false, "{out}");

    let mut admin_secret_ev = None;
    while let Ok(ev) = admin_rx.try_recv() {
        if ev.payload["kind"] == "token_secret" {
            admin_secret_ev = Some(ev);
            break;
        }
    }
    let admin_ev = admin_secret_ev.expect("admin must receive token_secret");
    let secret = admin_ev.payload["secret"].as_str().unwrap();
    assert!(secret.starts_with("mht_"));

    for (label, rx) in [
        ("viewer", &mut viewer_rx),
        ("operator", &mut operator_rx),
        ("default", &mut default_rx),
    ] {
        let mut found = None;
        while let Ok(ev) = rx.try_recv() {
            if ev.payload["kind"] == "token_secret" {
                found = Some(ev);
                break;
            }
        }
        let ev = found.unwrap_or_else(|| panic!("{label} must receive redacted event"));
        assert_eq!(ev.id, admin_ev.id);
        assert_eq!(ev.payload["redacted"], true);
        assert!(ev.payload.get("secret").is_none());
        let raw = serde_json::to_string(&ev).unwrap();
        assert!(
            !raw.contains("mht_"),
            "{label} received plaintext secret: {raw}"
        );
    }
    assert!(
        state
            .admin_core()
            .list_tokens()
            .iter()
            .any(|t| t.name == "scoped-w" && t.status == crate::fleet::tokens::TokenStatus::Active)
    );
}

#[tokio::test]
async fn g1_viewer_and_operator_only_subscribers_cause_auto_revoke() {
    let (state, agent) = agent(false);
    set_principal(&agent, AdminLevel::Admin);

    let (_vr, mut viewer_rx) = agent.subscribe_for(AdminLevel::Viewer, None);
    let (_or, mut operator_rx) = agent.subscribe_for(AdminLevel::Operator, None);

    let out = call_approved(
        &agent,
        "admin_tokens",
        json!({ "action": "create", "name": "no-admin-sub", "role": "worker", "ttl_secs": 3600 }),
    )
    .await;
    assert_eq!(out["isError"], true, "{out}");
    assert!(
        out["output"]
            .as_str()
            .unwrap()
            .contains("automatically revoked")
    );

    for (label, rx) in [("viewer", &mut viewer_rx), ("operator", &mut operator_rx)] {
        while let Ok(ev) = rx.try_recv() {
            let raw = serde_json::to_string(&ev).unwrap();
            assert!(
                !raw.contains("mht_"),
                "{label} must never see secret: {raw}"
            );
            if ev.payload["kind"] == "token_secret" {
                assert_eq!(ev.payload["redacted"], true);
                assert!(ev.payload.get("secret").is_none());
            }
        }
    }

    let tok = state
        .admin_core()
        .list_tokens()
        .into_iter()
        .find(|t| t.name == "no-admin-sub")
        .expect("expected auto-revoked token record");
    assert_eq!(tok.status, crate::fleet::tokens::TokenStatus::Revoked);
}

#[tokio::test]
async fn g16_agent_cannot_create_never_expiring_or_unscoped_tokens() {
    let (state, agent) = agent(true);
    set_principal(&agent, AdminLevel::Admin);
    let (_ar, _admin_rx) = agent.subscribe_for(AdminLevel::Admin, None);

    let refused_cases = [
        // Missing ttl_secs
        json!({ "action": "create", "name": "forever", "role": "worker" }),
        // Null ttl_secs
        json!({ "action": "create", "name": "forever-null", "role": "worker", "ttl_secs": null }),
        // ttl_secs > 30 days
        json!({ "action": "create", "name": "too-long", "role": "worker", "ttl_secs": AGENT_MAX_TOKEN_TTL_SECS + 1 }),
        // ttl_secs < 60
        json!({ "action": "create", "name": "too-short", "role": "worker", "ttl_secs": 59 }),
        // debug_unlimited: true
        json!({ "action": "create", "name": "dbg", "role": "worker", "ttl_secs": 3600, "debug_unlimited": true }),
        // ctl without scope
        json!({ "action": "create", "name": "unscoped-ctl", "role": "ctl", "ttl_secs": 3600 }),
        // ctl with empty scope.actions
        json!({ "action": "create", "name": "empty-actions", "role": "ctl", "ttl_secs": 3600, "scope": { "actions": [] } }),
        // ctl with workers only and no actions
        json!({ "action": "create", "name": "workers-only", "role": "ctl", "ttl_secs": 3600, "scope": { "workers": ["w-1"] } }),
        // max_uses null / 0 / > 100
        json!({ "action": "create", "name": "unlim-uses-null", "role": "worker", "ttl_secs": 3600, "max_uses": null }),
        json!({ "action": "create", "name": "unlim-uses-zero", "role": "worker", "ttl_secs": 3600, "max_uses": 0 }),
        json!({ "action": "create", "name": "too-many-uses", "role": "worker", "ttl_secs": 3600, "max_uses": 101 }),
    ];

    for args in &refused_cases {
        let out = agent
            .handle_admin_tool_call(&json!({ "name": "admin_tokens", "arguments": args }))
            .await
            .unwrap();
        assert_eq!(out["isError"], true, "expected refusal for {args}");
    }
    assert!(agent.pending_approvals.lock().unwrap().is_empty());
    assert!(state.admin_core().list_tokens().is_empty());
    assert_eq!(
        records(&state, "admin_agent.refused").len(),
        refused_cases.len()
    );

    // Valid scoped ctl token with finite ttl_secs succeeds once Admin approves.
    let ok_out = call_approved(
        &agent,
        "admin_tokens",
        json!({
            "action": "create",
            "name": "scoped-ctl",
            "role": "ctl",
            "ttl_secs": 3600,
            "scope": { "actions": ["list"] }
        }),
    )
    .await;
    assert_eq!(ok_out["isError"], false, "{ok_out}");
    let tok = state
        .admin_core()
        .list_tokens()
        .into_iter()
        .find(|t| t.name == "scoped-ctl")
        .expect("expected created scoped ctl token");
    assert!(tok.expires_at.is_some());
    assert_eq!(
        tok.scope.as_ref().map(|s| s.actions.clone()),
        Some(vec!["list".to_string()])
    );
}
