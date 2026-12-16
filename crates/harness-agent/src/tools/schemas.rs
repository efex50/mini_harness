use harness_core::tools::mcp_input_schema;
use serde_json::{Value, json};

use super::{SubagentAction, fleet::FleetToolArgs, subagent::SubagentArgs};

pub(super) fn subagent_schema() -> Value {
    let mut input = mcp_input_schema::<SubagentArgs>();
    let props = &mut input["properties"];
    props["action"]["enum"] = json!(
        SubagentAction::ALL
            .iter()
            .map(|action| action.as_str())
            .collect::<Vec<_>>()
    );
    props["action"]["description"] = json!(
        SubagentAction::ALL
            .iter()
            .map(|action| format!("{} — {}", action.as_str(), action.description()))
            .collect::<Vec<_>>()
            .join("\n")
    );
    props["mode"]["enum"] = json!(["queue", "steer", "interrupt"]);
    props["account_policy"]["enum"] = json!(["auto", "parent", "spread"]);
    let backend_description = props["backend"]["description"]
        .as_str()
        .expect("subagent backend field description");

    json!({
        "name": "subagent",
        "description": format!(
            concat!(
                "Delegate a task to a subagent running on an ACP backend inside the workspace with harness tools. {} ",
                "Always prefer role-based delegation ('coder', 'designer', 'fast', 'advisor', 'research', ",
                "'custom') over monolithic single-session work or raw backend/model so work routes through ",
                "role_candidates.json and spreads quota across accounts; never run external CLI agents via shell ",
                "`-p` unless explicitly requested in the prompt. Use dry_run=true to inspect installed backends ",
                "and available models, background=true to run asynchronously, or resume_session to continue a ",
                "prior session. Reuse a worker with resume_session for sequential tasks; spawn new workers only ",
                "for parallel work. By default (`account_policy=\"auto\"`), a child inherits the parent account ",
                "while its 5h and 7d quota remain >= 25% and spills to other accounts otherwise; pass ",
                "`account_policy=\"spread\"` to always use other accounts' quota via cache_robin, ",
                "`account_policy=\"parent\"` to stick to the parent account while healthy, or `account` to select a ",
                "specific existing account.",
            ),
            backend_description
        ),
        "inputSchema": input
    })
}

pub(super) fn fleet_schema() -> Value {
    json!({
        "name": "fleet",
        "description": "Inspect connected fleet workers or run commands, harness tools, or agent prompts across remote fleet workers via the fleet server.",
        "inputSchema": mcp_input_schema::<FleetToolArgs>()
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn migrated_schemas_match_original_mcp_contracts() {
        let fixtures: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("schema_parity.json")).unwrap();
        for expected in fixtures {
            let name = expected["name"].as_str().unwrap();
            let descriptor = crate::tools::agent_tool_descriptor(name).unwrap();
            let mut actual = (descriptor.schema)();
            if name == "subagent" {
                let original = expected["description"].as_str().unwrap();
                let (intro, _) = original.split_once(". ").unwrap();
                let (_, guidance) = original.split_once(" Always prefer ").unwrap();
                let backend = actual["inputSchema"]["properties"]["backend"]["description"]
                    .as_str()
                    .unwrap();
                assert_eq!(
                    actual["description"],
                    format!("{intro}. {backend} Always prefer {guidance}")
                );
                actual["description"] = expected["description"].clone();

                // These descriptions are checked independently. Compare the rest to the fixture.
                for field in [
                    "backend",
                    "model",
                    "reasoning",
                    "advisor_backend",
                    "advisor_model",
                ] {
                    let description =
                        &mut actual["inputSchema"]["properties"][field]["description"];
                    assert!(description.is_string(), "description for {field}");
                    *description =
                        expected["inputSchema"]["properties"][field]["description"].clone();
                }
            }
            assert_eq!(actual, expected, "MCP schema for {name}");
        }
    }
}
