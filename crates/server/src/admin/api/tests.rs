use super::*;
use crate::acp::types::ModelInfo;

#[test]
fn agent_config_payload_reports_per_model_reasoning_levels() {
    let status = AdminAgentStatus {
        busy: false,
        backend: "agy".to_string(),
        model: Some("gemini-3.8-flash".to_string()),
        reasoning: Some("medium".to_string()),
        available_models: Vec::new(),
        available_reasoning: Vec::new(),
        has_live_config: false,
        pending_approvals: Vec::new(),
        turn_started_at_ms: None,
    };
    let payload = build_agent_config_payload(&status);
    assert_eq!(
        payload["reasoning_levels"],
        json!(["low", "medium", "high"])
    );

    let backends = payload["backends"].as_array().unwrap();
    let agy = backends.iter().find(|b| b["id"] == "agy").unwrap();
    let agy_models = agy["models"].as_array().unwrap();
    let flash = agy_models
        .iter()
        .find(|m| m["id"] == "gemini-3.8-flash")
        .unwrap();
    assert_eq!(flash["reasoning_levels"], json!(["low", "medium", "high"]));
    let flash_levels: Vec<&str> = flash["reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(!flash_levels.contains(&"max"));
    assert!(!flash_levels.contains(&"xhigh"));

    let neon = agy_models
        .iter()
        .find(|m| m["id"] == "gemini-4-neon")
        .unwrap();
    assert_eq!(
        neon["reasoning_levels"],
        json!(["low", "medium", "high", "xhigh"])
    );

    let claude = backends.iter().find(|b| b["id"] == "claude").unwrap();
    let opus = claude["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "opus")
        .unwrap();
    assert_eq!(
        opus["reasoning_levels"],
        json!(["default", "low", "medium", "high", "xhigh", "max"])
    );

    let codex = backends.iter().find(|b| b["id"] == "codex").unwrap();
    let astra = codex["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "gpt-6.3-astra")
        .unwrap();
    assert_eq!(
        astra["reasoning_levels"],
        json!([
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "ultra",
            "persistent"
        ])
    );

    // Live ACP config overrides active model's reasoning levels (even if empty!).
    let live_status = AdminAgentStatus {
        busy: false,
        backend: "agy".to_string(),
        model: Some("gpt-oss-120b-medium".to_string()),
        reasoning: None,
        available_models: vec![ModelInfo {
            id: "gpt-oss-120b-medium".to_string(),
            name: "GPT OSS 120B Medium".to_string(),
            description: None,
        }],
        available_reasoning: Vec::new(),
        has_live_config: true,
        pending_approvals: Vec::new(),
        turn_started_at_ms: None,
    };
    let live_payload = build_agent_config_payload(&live_status);
    assert_eq!(live_payload["reasoning_levels"], json!([]));
    let live_agy = live_payload["backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == "agy")
        .unwrap();
    let gpt_oss = live_agy["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "gpt-oss-120b-medium")
        .unwrap();
    assert_eq!(gpt_oss["reasoning_levels"], json!([]));
}

#[tokio::test]
async fn get_api_agents_permissions_and_payload() {
    use crate::admin::groups::GroupBinding;
    use crate::fleet::proto::FleetServerConfig;
    use crate::fleet::server::FleetState;

    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let viewer = core
        .tokens
        .create_with(
            "viewer-tok",
            Role::Admin,
            CreateTokenOpts {
                admin_level: Some(AdminLevel::Viewer),
                ..Default::default()
            },
        )
        .unwrap();
    let operator = core
        .tokens
        .create_with(
            "op-tok",
            Role::Admin,
            CreateTokenOpts {
                admin_level: Some(AdminLevel::Operator),
                ..Default::default()
            },
        )
        .unwrap();
    let admin = core
        .tokens
        .create_with(
            "adm-tok",
            Role::Admin,
            CreateTokenOpts {
                admin_level: Some(AdminLevel::Admin),
                ..Default::default()
            },
        )
        .unwrap();
    let scoped = core
        .tokens
        .create_with(
            "scoped-viewer",
            Role::Admin,
            CreateTokenOpts {
                admin_level: Some(AdminLevel::Viewer),
                ..Default::default()
            },
        )
        .unwrap();
    core.fleet
        .rmm
        .groups
        .add(GroupBinding {
            id: String::new(),
            subject: "token:scoped-viewer".into(),
            role: AdminLevel::Viewer,
            scope_tags: vec!["env:prod".into()],
        })
        .unwrap();

    let (auth, _) = AdminAuth::new(
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0",
        Some("test-admin-token-0123456789abcdef"),
        &[],
    )
    .unwrap();
    let auth = auth.with_tokens(Arc::clone(&core.tokens));
    let agent = AdminAgent::new(core.clone(), AdminAgentConfig::default());
    let app = Arc::new(AdminAppState {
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
        role_candidates_path: None,
    });
    let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();

    let call = |method: &str, path: &str, token: Option<&str>| {
        let mut req = test_req(method, path, Value::Null);
        if let Some(tok) = token {
            req.headers
                .push(("authorization".into(), format!("Bearer {tok}")));
        }
        let app = Arc::clone(&app);
        async move { dispatch_request(&app, &req, peer).await }
    };

    // Unauthenticated -> 401.
    assert_eq!(call("GET", "/api/agents", None).await.status, 401);

    // Viewer, Operator, Admin -> 200.
    for tok in [&viewer.secret, &operator.secret, &admin.secret] {
        let resp = call("GET", "/api/agents", Some(tok)).await;
        assert_eq!(resp.status, 200);
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body.get("tasks").is_some());
    }

    // Group-scoped principal -> 403 (same as /api/tasks).
    assert_eq!(
        call("GET", "/api/agents", Some(&scoped.secret))
            .await
            .status,
        403
    );

    // Mutating / unknown subpaths remain Admin-only -> 403 for Viewer/Operator.
    assert_eq!(
        call("POST", "/api/agents", Some(&viewer.secret))
            .await
            .status,
        403
    );
    assert_eq!(
        call("GET", "/api/agents/foo", Some(&operator.secret))
            .await
            .status,
        403
    );
}
