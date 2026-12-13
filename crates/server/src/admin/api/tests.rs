use super::*;
use crate::acp::types::ModelInfo;

#[test]
fn admin_html_contains_csp_nonce_placeholders() {
    let count = ADMIN_HTML.matches("__CSP_NONCE__").count();
    assert!(
        count >= 2,
        "expected at least 2 __CSP_NONCE__ placeholders in embedded Vue SPA, found {count}"
    );
}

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
