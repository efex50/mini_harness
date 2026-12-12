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

#[tokio::test]
async fn main_agent_auto_all_approves_fleet_with_level_check_and_never_skips_update_request() {
    use crate::main_agent::{MainAgentOptions, MainApprovalMode};

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let cfg = AdminAgentConfig {
        default_backend: BackendPreset::Custom,
        custom_cmd: Some("false".to_string()),
        fleet_addr: "127.0.0.1:1".to_string(),
        fleet_tls: None,
        ..AdminAgentConfig::default()
    };
    let options = MainAgentOptions {
        root: Some(dir.path().join("main_agent")),
        ..Default::default()
    };
    let hub = MainAgentHub::new(state.admin_core(), cfg, options).unwrap();
    state.set_main_hub(Arc::clone(&hub));

    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("Cargo.toml"), "[workspace]").unwrap();
    hub.configure_update(
        crate::update::UpdateConfig {
            source_repo: repo.to_string_lossy().into_owned(),
            ..Default::default()
        },
        dir.path().to_path_buf(),
    );

    hub.set_approval_mode(MainApprovalMode::AutoAll).unwrap();

    // G11: even in AutoAll, a Viewer prompt does not satisfy fleet exec's Operator requirement.
    set_principal(hub.agent(), AdminLevel::Viewer);
    let a_viewer = Arc::clone(hub.agent());
    let viewer_run = tokio::spawn(async move {
        a_viewer
            .handle_admin_tool_call(&json!({
                "name": "fleet",
                "arguments": { "action": "exec", "selector": "all", "command": "id" }
            }))
            .await
            .unwrap()
    });
    let req_id = wait_pending(hub.agent()).await;
    assert_eq!(
        hub.agent().status().pending_approvals[0].required_level,
        AdminLevel::Operator
    );
    assert_eq!(
        hub.agent()
            .approve(&req_id, false, &principal(AdminLevel::Operator)),
        ApproveOutcome::Resolved
    );
    let viewer_out = viewer_run.await.unwrap();
    assert_eq!(viewer_out["isError"], true);
    assert_eq!(viewer_out["output"], "Action denied by operator.");

    // Operator principal satisfies G11 -> fleet exec auto-approves under AutoAll.
    set_principal(hub.agent(), AdminLevel::Operator);
    let _op_out = hub
        .agent()
        .handle_admin_tool_call(&json!({
            "name": "fleet",
            "arguments": { "action": "exec", "selector": "all", "command": "id" }
        }))
        .await
        .unwrap();
    assert!(hub.agent().pending_approvals.lock().unwrap().is_empty());
    let approval_recs = records(&state, "admin_agent.approval");
    assert!(
        approval_recs.iter().any(|r| {
            r.outcome == AuditOutcome::Ok
                && r.detail["tool"] == "fleet"
                && r.detail["by"] == "policy"
                && r.detail["source"] == "main-mode:auto-all"
        }),
        "expected policy auto-approval audit for fleet: {approval_recs:?}"
    );

    // `update_request` is NEVER skipped by AutoAll, even for an Admin principal.
    set_principal(hub.agent(), AdminLevel::Admin);
    let a_admin = Arc::clone(hub.agent());
    let update_run = tokio::spawn(async move {
        a_admin
            .handle_admin_tool_call(&json!({
                "name": "update_request",
                "arguments": { "action": "request", "mode": "source", "pull": false }
            }))
            .await
            .unwrap()
    });
    let upd_req_id = wait_pending(hub.agent()).await;
    let upd_view = &hub.agent().status().pending_approvals[0];
    assert_eq!(upd_view.tool, "update_request");
    assert_eq!(upd_view.required_level, AdminLevel::Admin);
    assert_eq!(
        hub.agent()
            .approve(&upd_req_id, false, &principal(AdminLevel::Admin)),
        ApproveOutcome::Resolved
    );
    let upd_out = update_run.await.unwrap();
    assert_eq!(upd_out["isError"], true);
    assert_eq!(upd_out["output"], "Action denied by operator.");

    // `admin_tokens` remains strictly read-only for Main Agent even in AutoAll.
    let tok_out = hub
        .agent()
        .handle_admin_tool_call(&json!({
            "name": "admin_tokens",
            "arguments": { "action": "create", "name": "x", "role": "worker", "ttl_secs": 3600 }
        }))
        .await
        .unwrap();
    assert_eq!(tok_out["isError"], true);
    assert!(
        tok_out["output"]
            .as_str()
            .unwrap()
            .contains("The Main Agent can only list tokens")
    );
}

#[tokio::test]
async fn live_mode_switch_resolves_pending_fleet_approval_but_not_update_request() {
    use crate::main_agent::{MainAgentOptions, MainApprovalMode};

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let cfg = AdminAgentConfig {
        default_backend: BackendPreset::Custom,
        custom_cmd: Some("false".to_string()),
        fleet_addr: "127.0.0.1:1".to_string(),
        fleet_tls: None,
        ..AdminAgentConfig::default()
    };
    let options = MainAgentOptions {
        root: Some(dir.path().join("main_agent")),
        ..Default::default()
    };
    let hub = MainAgentHub::new(state.admin_core(), cfg, options).unwrap();
    state.set_main_hub(Arc::clone(&hub));

    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("Cargo.toml"), "[workspace]").unwrap();
    hub.configure_update(
        crate::update::UpdateConfig {
            source_repo: repo.to_string_lossy().into_owned(),
            ..Default::default()
        },
        dir.path().to_path_buf(),
    );

    set_principal(hub.agent(), AdminLevel::Admin);

    let a1 = Arc::clone(hub.agent());
    let fleet_run = tokio::spawn(async move {
        a1.handle_admin_tool_call(&json!({
            "name": "fleet",
            "arguments": { "action": "exec", "selector": "all", "command": "id" }
        }))
        .await
        .unwrap()
    });

    let a2 = Arc::clone(hub.agent());
    let update_run = tokio::spawn(async move {
        a2.handle_admin_tool_call(&json!({
            "name": "update_request",
            "arguments": { "action": "request", "mode": "source", "pull": false }
        }))
        .await
        .unwrap()
    });

    let pending = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let list = hub.agent().status().pending_approvals;
            if list.len() == 2 {
                break list;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected both approvals pending");
    assert!(pending.iter().any(|p| p.tool == "fleet"));
    assert!(pending.iter().any(|p| p.tool == "update_request"));

    let resolved = hub
        .agent()
        .resolve_pending_approvals_by_policy("main-mode:auto-all", |tool, args| {
            MainApprovalMode::AutoAll.allows(tool, args)
        });
    assert_eq!(resolved, 1);

    let fleet_out = tokio::time::timeout(Duration::from_secs(5), fleet_run)
        .await
        .expect("fleet task must finish after policy resolution")
        .unwrap();
    assert!(
        fleet_out["output"]
            .as_str()
            .is_none_or(|s| !s.contains("denied")),
        "{fleet_out}"
    );

    let remaining = hub.agent().status().pending_approvals;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].tool, "update_request");

    let approval_recs = records(&state, "admin_agent.approval");
    assert!(
        approval_recs.iter().any(|r| {
            r.outcome == AuditOutcome::Ok
                && r.detail["tool"] == "fleet"
                && r.detail["by"] == "policy"
                && r.detail["source"] == "main-mode:auto-all"
        }),
        "expected fleet policy approval audit: {approval_recs:?}"
    );

    assert_eq!(
        hub.agent()
            .approve(&remaining[0].req_id, false, &principal(AdminLevel::Admin)),
        ApproveOutcome::Resolved
    );
    let upd_out = tokio::time::timeout(Duration::from_secs(5), update_run)
        .await
        .expect("update task must finish after operator denial")
        .unwrap();
    assert_eq!(upd_out["isError"], true);
    assert_eq!(upd_out["output"], "Action denied by operator.");
}

#[tokio::test]
async fn acp_blocked_non_admin_tool_is_audited_without_secrets() {
    let (state, agent) = agent(false);
    set_principal(&agent, AdminLevel::Admin);
    let (_sr, mut events_rx) = agent.subscribe(None);

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_r, client_w) = tokio::io::split(client_io);
    let (server_r, server_w) = tokio::io::split(server_io);
    let (agent_rpc, mut req_rx, _agent_notifs) = RpcClient::spawn(client_r, client_w);
    let (peer_rpc, _peer_reqs, _peer_notifs) = RpcClient::spawn(server_r, server_w);

    let handler_agent = Arc::clone(&agent);
    let handler_task = tokio::spawn(async move {
        while let Some(req) = req_rx.recv().await {
            handler_agent.handle_acp_request(req).await;
        }
    });

    let title_secret = "mht_title_secret_0123456789abcdef";
    let input_secret = "mht_input_secret_fedcba9876543210";
    let options = json!([
        { "optionId": "allow_1", "name": "Allow once", "kind": "allow_once" },
        { "optionId": "reject_1", "name": "Reject once", "kind": "reject_once" }
    ]);

    let blocked_resp = peer_rpc
        .request(
            "session/request_permission",
            json!({
                "toolCall": {
                    "title": format!("Bash: run {title_secret}"),
                    "kind": "execute",
                    "rawInput": { "command": format!("echo {input_secret}") },
                    "_meta": { "claudeCode": { "toolName": "Bash" } }
                },
                "options": options,
            }),
        )
        .await
        .unwrap();
    assert_eq!(blocked_resp["outcome"]["outcome"], "selected");
    assert_eq!(blocked_resp["outcome"]["optionId"], "reject_1");

    let recs = records(&state, "admin_agent.acp_blocked");
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].outcome, AuditOutcome::Denied);
    assert_eq!(
        recs[0].error.as_deref(),
        Some("non-admin tool blocked by policy")
    );
    assert_eq!(recs[0].detail["kind"], "execute");
    assert_eq!(recs[0].detail["meta_keys"], json!(["claudeCode"]));
    assert_eq!(recs[0].detail["on_behalf_of"]["level"], "admin");
    assert!(recs[0].detail.get("rawInput").is_none());
    assert!(recs[0].detail.get("raw_input").is_none());
    let rec_json = serde_json::to_string(&recs[0]).unwrap();
    assert!(
        !rec_json.contains(title_secret),
        "title secret leaked in audit: {rec_json}"
    );
    assert!(
        !rec_json.contains(input_secret),
        "rawInput secret leaked in audit: {rec_json}"
    );
    assert!(
        recs[0].detail["title"]
            .as_str()
            .is_some_and(|t| t.contains("Bash") && t.contains("[REDACTED]")),
        "{:?}",
        recs[0].detail
    );

    let mut saw_blocked_ev = false;
    while let Ok(ev) = events_rx.try_recv() {
        let raw = serde_json::to_string(&ev).unwrap();
        assert!(!raw.contains(title_secret), "secret in event: {raw}");
        assert!(!raw.contains(input_secret), "secret in event: {raw}");
        if ev.payload["kind"] == "blocked" {
            assert_eq!(ev.payload["reason"], "non-admin tool blocked by policy");
            saw_blocked_ev = true;
        }
    }
    assert!(saw_blocked_ev);

    let allowed_resp = peer_rpc
        .request(
            "session/request_permission",
            json!({
                "toolCall": {
                    "title": "mcp(mini-harness-admin/knowledge)",
                    "kind": "other",
                    "rawInput": { "action": "search", "query": "architecture" }
                },
                "options": options,
            }),
        )
        .await
        .unwrap();
    assert_eq!(allowed_resp["outcome"]["outcome"], "selected");
    assert_eq!(allowed_resp["outcome"]["optionId"], "allow_1");
    assert_eq!(records(&state, "admin_agent.acp_blocked").len(), 1);

    drop(peer_rpc);
    drop(agent_rpc);
    handler_task.abort();
}

// ---- BUG-005: malformed admin tool args are rejected BEFORE any approval exists ----

fn validate_err(name: &str, args: Value) -> String {
    match super::helpers::validate_admin_tool_args(name, &args) {
        Ok(()) => panic!("expected {name} {args} to be rejected"),
        Err(err) => format!("{err:#}"),
    }
}

fn validate_ok(name: &str, args: Value) {
    if let Err(err) = super::helpers::validate_admin_tool_args(name, &args) {
        panic!("expected {name} {args} to be accepted: {err:#}");
    }
}

#[test]
fn validate_admin_tool_args_matrix() {
    // fleet
    validate_ok("fleet", json!({}));
    validate_ok("fleet", json!({ "action": "list" }));
    assert!(validate_err("fleet", json!({ "action": "exec" })).contains("selector"));
    assert!(
        validate_err("fleet", json!({ "action": "exec", "selector": "w" })).contains("command")
    );
    validate_ok(
        "fleet",
        json!({ "action": "exec", "selector": "w", "command": "id" }),
    );
    assert!(
        validate_err("fleet", json!({ "action": "tool", "selector": "w" })).contains("tool_name")
    );
    assert!(
        validate_err("fleet", json!({ "action": "prompt", "selector": "w" })).contains("prompt")
    );
    assert!(validate_err("fleet", json!({ "action": "bogus" })).contains("unknown fleet action"));
    assert!(validate_err("fleet", json!({ "action": 5 })).contains("must be a string"));

    // admin_connections
    assert!(
        validate_err("admin_connections", json!({ "action": "disconnect" })).contains("conn_id")
    );
    assert!(
        validate_err(
            "admin_connections",
            json!({ "action": "disconnect", "conn_id": "4" })
        )
        .contains("conn_id")
    );
    validate_ok(
        "admin_connections",
        json!({ "action": "disconnect", "conn_id": 4 }),
    );
    validate_ok("admin_connections", json!({ "action": "list" }));

    // admin_tokens
    assert!(
        validate_err(
            "admin_tokens",
            json!({ "action": "create", "role": "worker" })
        )
        .contains("'name'")
    );
    assert!(
        validate_err("admin_tokens", json!({ "action": "create", "name": "x" })).contains("'role'")
    );
    assert!(validate_err("admin_tokens", json!({ "action": "freeze" })).contains("'id'"));
    validate_ok("admin_tokens", json!({ "action": "list" }));
    validate_ok("admin_tokens", json!({}));

    // Tools not covered by the validator are left to their own guards.
    validate_ok("telegram", json!({}));
    validate_ok("telegram", json!({ "action": 5 }));
    validate_ok("ask_human", json!({}));
}

/// Main Agent fixture (same wiring as the existing Main-agent tests above).
fn main_hub_fixture() -> (tempfile::TempDir, Arc<FleetState>, Arc<MainAgentHub>) {
    use crate::main_agent::MainAgentOptions;

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let cfg = AdminAgentConfig {
        default_backend: BackendPreset::Custom,
        custom_cmd: Some("false".to_string()),
        fleet_addr: "127.0.0.1:1".to_string(),
        fleet_tls: None,
        ..AdminAgentConfig::default()
    };
    let options = MainAgentOptions {
        root: Some(dir.path().join("main_agent")),
        ..Default::default()
    };
    let hub = MainAgentHub::new(state.admin_core(), cfg, options).unwrap();
    state.set_main_hub(Arc::clone(&hub));
    (dir, state, hub)
}

/// Asserts that no `approval_request` event is buffered or pending on `rx`.
fn assert_no_approval_request_event(
    replay: &[AdminAgentEvent],
    rx: &mut broadcast::Receiver<AdminAgentEvent>,
) {
    for ev in replay {
        assert!(ev.payload["kind"] != "approval_request", "{ev:?}");
    }
    while let Ok(ev) = rx.try_recv() {
        assert!(ev.payload["kind"] != "approval_request", "{ev:?}");
    }
}

#[tokio::test]
async fn invalid_fleet_args_never_create_an_approval() {
    let malformed = [
        json!({ "action": "exec" }),
        json!({ "action": "exec", "selector": "w1" }),
        json!({ "action": "tool", "selector": "w1" }),
        json!({ "action": "prompt", "selector": "w1" }),
    ];

    // Non-main AdminAgent: Operator and Admin principals must both be refused up front.
    let (state, agent) = agent(false);
    for level in [AdminLevel::Operator, AdminLevel::Admin] {
        set_principal(&agent, level);
        let (replay, mut rx) = agent.subscribe(None);
        for args in &malformed {
            let params = json!({ "name": "fleet", "arguments": args });
            let out = tokio::time::timeout(
                Duration::from_secs(5),
                agent.handle_admin_tool_call_for_test(&params),
            )
            .await
            .expect("malformed args must return without waiting for approval")
            .unwrap();
            assert_eq!(out["isError"], true, "{args}");
            assert!(
                out["output"]
                    .as_str()
                    .unwrap()
                    .contains("requires non-empty"),
                "{out}"
            );
        }
        assert!(agent.pending_approvals.lock().unwrap().is_empty());
        assert!(agent.status().pending_approvals.is_empty());
        assert_no_approval_request_event(&replay, &mut rx);
    }
    assert!(records(&state, "admin_agent.approval").is_empty());

    // Main Agent: fleet is validated before the hub's approval gate as well.
    let (_dir, main_state, hub) = main_hub_fixture();
    let main = Arc::clone(hub.agent());
    set_principal(&main, AdminLevel::Operator);
    let (replay, mut rx) = main.subscribe(None);
    for args in &malformed {
        let params = json!({ "name": "fleet", "arguments": args });
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            main.handle_admin_tool_call_for_test(&params),
        )
        .await
        .expect("malformed main fleet args must return without waiting for approval")
        .unwrap();
        assert_eq!(out["isError"], true, "{args}");
    }
    assert!(main.pending_approvals.lock().unwrap().is_empty());
    assert_no_approval_request_event(&replay, &mut rx);
    assert!(records(&main_state, "admin_agent.approval").is_empty());
}

#[tokio::test]
async fn valid_fleet_args_still_require_approval() {
    let (state, agent) = agent(false);
    set_principal(&agent, AdminLevel::Operator);
    let (_replay, mut rx) = agent.subscribe(None);

    let a2 = Arc::clone(&agent);
    let run = tokio::spawn(async move {
        a2.handle_admin_tool_call_for_test(&json!({
            "name": "fleet",
            "arguments": { "action": "exec", "selector": "w1", "command": "id" }
        }))
        .await
        .unwrap()
    });
    let req_id = wait_pending(&agent).await;

    let pending = agent.status().pending_approvals;
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(pending[0].tool, "fleet");
    assert_eq!(pending[0].required_level, AdminLevel::Operator);

    // Deny so the spawned task finishes without executing anything.
    assert_eq!(
        agent.approve(&req_id, false, &principal(AdminLevel::Operator)),
        ApproveOutcome::Resolved
    );
    let out = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("fleet task must finish after denial")
        .unwrap();
    assert_eq!(out["isError"], true);
    assert_eq!(out["output"], "Action denied by operator.");

    let mut requests = 0;
    while let Ok(ev) = rx.try_recv() {
        if ev.payload["kind"] == "approval_request" {
            requests += 1;
        }
    }
    assert_eq!(requests, 1);
    assert_eq!(records(&state, "admin_agent.approval").len(), 1);
}

#[tokio::test]
async fn full_auto_caps_human_prompts_at_prompter_level_and_uses_enabler_only_without_prompter() {
    use crate::main_agent::MainApprovalMode;

    let (dir, state, hub) = main_hub_fixture();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("Cargo.toml"), "[workspace]").unwrap();
    hub.configure_update(
        crate::update::UpdateConfig {
            source_repo: repo.to_string_lossy().into_owned(),
            ..Default::default()
        },
        dir.path().to_path_buf(),
    );

    // Operator turn starts both an Admin-gated `update_request` and an Operator-gated `fleet`
    // call while mode is Ask -> both stay pending.
    set_principal(hub.agent(), AdminLevel::Operator);
    let a1 = Arc::clone(hub.agent());
    let pending_upd = tokio::spawn(async move {
        a1.handle_admin_tool_call(&json!({
            "name": "update_request",
            "arguments": { "action": "request", "mode": "source", "pull": false }
        }))
        .await
        .unwrap()
    });
    let a2 = Arc::clone(hub.agent());
    let pending_fleet = tokio::spawn(async move {
        a2.handle_admin_tool_call(&json!({
            "name": "fleet",
            "arguments": { "action": "exec", "selector": "all", "command": "id" }
        }))
        .await
        .unwrap()
    });
    let (upd_req_id, _fleet_req_id) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let list = hub.status().pending_approvals;
            if list.len() == 2 {
                let upd = list
                    .iter()
                    .find(|p| p.tool == "update_request")
                    .unwrap()
                    .req_id
                    .clone();
                let flt = list
                    .iter()
                    .find(|p| p.tool == "fleet")
                    .unwrap()
                    .req_id
                    .clone();
                break (upd, flt);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both approvals must become pending");

    // Admin enables FullAuto -> pending Operator-gated `fleet` resolves live, whereas pending
    // Admin-gated `update_request` remains pending because G11 caps the Operator turn at
    // Operator level (never elevates to the enabling Admin's level).
    let admin = principal(AdminLevel::Admin);
    hub.set_approval_mode_by(MainApprovalMode::FullAuto, Some(admin.clone()))
        .unwrap();
    let _fleet_pending_out = tokio::time::timeout(Duration::from_secs(5), pending_fleet)
        .await
        .expect("full-auto must resolve pending Operator-gated fleet approval")
        .unwrap();
    let remaining = hub.status().pending_approvals;
    assert_eq!(remaining.len(), 1, "{remaining:?}");
    assert_eq!(remaining[0].req_id, upd_req_id);
    assert_eq!(remaining[0].tool, "update_request");
    assert_eq!(remaining[0].required_level, AdminLevel::Admin);

    // Operator cannot approve the pending Admin-only tool; Admin denial completes it.
    assert_eq!(
        hub.agent()
            .approve(&upd_req_id, true, &principal(AdminLevel::Operator)),
        ApproveOutcome::Forbidden {
            required: AdminLevel::Admin,
        }
    );
    assert_eq!(
        hub.agent().approve(&upd_req_id, false, &admin),
        ApproveOutcome::Resolved
    );
    let denied_upd = pending_upd.await.unwrap();
    assert_eq!(denied_upd["isError"], true);
    assert_eq!(denied_upd["output"], "Action denied by operator.");

    // Under FullAuto with an Operator prompt:
    // - New Admin-only tool (`update_request`) STILL requires human Admin approval.
    let a3 = Arc::clone(hub.agent());
    let op_upd = tokio::spawn(async move {
        a3.handle_admin_tool_call(&json!({
            "name": "update_request",
            "arguments": { "action": "request", "mode": "source", "pull": false }
        }))
        .await
        .unwrap()
    });
    let op_upd_req = wait_pending(hub.agent()).await;
    let pending_view = hub.status().pending_approvals;
    assert_eq!(pending_view.len(), 1);
    assert_eq!(pending_view[0].tool, "update_request");
    assert_eq!(pending_view[0].required_level, AdminLevel::Admin);
    assert_eq!(
        hub.agent().approve(&op_upd_req, false, &admin),
        ApproveOutcome::Resolved
    );
    assert_eq!(
        op_upd.await.unwrap()["output"],
        "Action denied by operator."
    );

    // - Operator-gated `fleet` and un-gated `provision` auto-approve under Operator prompt.
    let prov_out = hub
        .agent()
        .handle_admin_tool_call(&json!({
            "name": "provision",
            "arguments": { "action": "request", "name": "w-full-auto" }
        }))
        .await
        .unwrap();
    assert_ne!(prov_out["isError"], true, "{prov_out}");
    let _fleet_out = hub
        .agent()
        .handle_admin_tool_call(&json!({
            "name": "fleet",
            "arguments": { "action": "exec", "selector": "all", "command": "id" }
        }))
        .await
        .unwrap();
    assert!(hub.agent().pending_approvals.lock().unwrap().is_empty());

    // System/internal turn with NO human prompter (`active_principal == None`) under FullAuto
    // uses the enabling Admin's level: both live-switching a pending `update_request` and calling
    // `update_request` directly auto-approve with `by="auto:full-auto"`.
    hub.set_approval_mode(MainApprovalMode::Ask).unwrap();
    *hub.agent().active_principal.lock().unwrap() = None;
    let a4 = Arc::clone(hub.agent());
    let sys_pending_upd = tokio::spawn(async move {
        a4.handle_admin_tool_call(&json!({
            "name": "update_request",
            "arguments": { "action": "request", "mode": "source", "pull": false }
        }))
        .await
        .unwrap()
    });
    let _sys_req = wait_pending(hub.agent()).await;
    hub.set_approval_mode_by(MainApprovalMode::FullAuto, Some(admin.clone()))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), sys_pending_upd)
        .await
        .expect("full-auto must resolve un-prompted system update_request using enabler level")
        .unwrap();

    let _sys_direct_upd = hub
        .agent()
        .handle_admin_tool_call(&json!({
            "name": "update_request",
            "arguments": { "action": "request", "mode": "source", "pull": false }
        }))
        .await
        .unwrap();
    assert!(hub.agent().pending_approvals.lock().unwrap().is_empty());

    // Admin-prompted turn under FullAuto also auto-approves Admin-gated tools.
    set_principal(hub.agent(), AdminLevel::Admin);
    let _admin_upd = hub
        .agent()
        .handle_admin_tool_call(&json!({
            "name": "update_request",
            "arguments": { "action": "request", "mode": "source", "pull": false }
        }))
        .await
        .unwrap();
    assert!(hub.agent().pending_approvals.lock().unwrap().is_empty());

    // Web Admin Agent (`main_tools == false`) NEVER auto-approves even on the same FleetState
    // while MainAgentHub is in FullAuto, and mints `internal:admin-agent` rather than `internal:main-agent`.
    let web_agent = AdminAgent::new(state.admin_core(), AdminAgentConfig::default());
    let tg_agent = AdminAgent::new_for_telegram(state.admin_core(), AdminAgentConfig::default());
    let loopback: std::net::SocketAddr = "127.0.0.1:7777".parse().unwrap();
    let main_tok = hub.agent().get_or_mint_internal_ctl_token().unwrap();
    let web_tok = web_agent.get_or_mint_internal_ctl_token().unwrap();
    let tg_tok = tg_agent.get_or_mint_internal_ctl_token().unwrap();
    assert_eq!(
        state
            .tokens
            .authenticate(Role::Ctl, Some(&main_tok), loopback)
            .unwrap()
            .token_id,
        "internal:main-agent"
    );
    assert_eq!(
        state
            .tokens
            .authenticate(Role::Ctl, Some(&web_tok), loopback)
            .unwrap()
            .token_id,
        "internal:admin-agent"
    );
    assert_eq!(
        state
            .tokens
            .authenticate(Role::Ctl, Some(&tg_tok), loopback)
            .unwrap()
            .token_id,
        "internal:admin-agent"
    );

    set_principal(&web_agent, AdminLevel::Admin);
    let wa = Arc::clone(&web_agent);
    let web_call = tokio::spawn(async move {
        wa.handle_admin_tool_call(&json!({
            "name": "fleet",
            "arguments": { "action": "exec", "selector": "w1", "command": "id" }
        }))
        .await
        .unwrap()
    });
    let web_req = wait_pending(&web_agent).await;
    assert_eq!(
        web_agent.approve(&web_req, false, &admin),
        ApproveOutcome::Resolved
    );
    assert_eq!(
        web_call.await.unwrap()["output"],
        "Action denied by operator."
    );

    let approval_recs = records(&state, "admin_agent.approval");
    assert!(
        approval_recs.iter().any(|r| {
            r.outcome == AuditOutcome::Ok
                && r.actor.token_id.as_deref() == Some("internal:main-agent")
                && r.detail["tool"] == "update_request"
                && r.detail["by"] == "auto:full-auto"
                && r.detail["source"] == "main-mode:full-auto"
        }),
        "expected full-auto audit for update_request: {approval_recs:?}"
    );
    assert!(
        approval_recs.iter().any(|r| {
            r.outcome == AuditOutcome::Ok
                && r.actor.token_id.as_deref() == Some("internal:main-agent")
                && r.detail["tool"] == "fleet"
                && r.detail["by"] == "auto:full-auto"
                && r.detail["source"] == "main-mode:full-auto"
                && r.detail["mode_enabled_by"] == admin.token_name
        }),
        "expected full-auto audit for fleet: {approval_recs:?}"
    );
}
