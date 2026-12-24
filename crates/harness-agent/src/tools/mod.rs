pub mod agent_tracker;
pub mod browser;
pub mod bug_report;
pub mod container;
mod descriptor;
pub mod design;
pub mod fleet;
pub mod inbox;
pub mod knowledge;
pub mod role_catalog;
pub mod roles;
mod schemas;
pub mod scope;
pub mod subagent;
pub mod subagent_broker;
pub mod subagent_pool;
pub mod tg_reply;
pub mod web;

// The explicit agent catalog and the local `browser` and `web` modules shadow the core glob.
pub use agent_tracker::{
    AgentGuard, AgentNodeHandle, AgentStep, AgentTracker, AgentTrackerContext,
    current_agent_tracker, with_agent_tracker,
};
pub use bug_report::{BUG_REPORT_TOOL, BugFuture, BugReport, BugSink};
pub use descriptor::{
    AGENT_TOOL_DESCRIPTORS, AgentAccess, AgentOffer, AgentToolDescriptor, EXTRA_TOOL_NAMES,
    HARNESS_TOOL_NAMES, agent_tool_descriptor,
};
pub use harness_core::tools::*;
pub use inbox::{INBOX_TOOL, current_inbox, with_inbox};
pub use knowledge::{KNOWLEDGE_TOOL, KnowledgeFuture, KnowledgeSink};
pub use tg_reply::{TELEGRAM_REPLY_TOOL, TgReplyFuture, TgReplySink};

/// Env var on an MCP server entry naming the opt-in tools of that session. The `--tools` flag
/// selects only the default catalog from [`tool_schemas`].
pub const MCP_EXTRA_TOOLS_ENV: &str = "MINI_HARNESS_MCP_EXTRA_TOOLS";

/// Known names of a comma-separated [`MCP_EXTRA_TOOLS_ENV`] value, in [`EXTRA_TOOL_NAMES`] order.
pub fn parse_extra_tools(raw: &str) -> Vec<&'static str> {
    EXTRA_TOOL_NAMES
        .iter()
        .copied()
        .filter(|name| raw.split(',').any(|r| r.trim() == *name))
        .collect()
}

pub fn extra_tool_schema(name: &str) -> Option<serde_json::Value> {
    agent_tool_descriptor(name)
        .filter(|descriptor| descriptor.is_extra())
        .map(|descriptor| (descriptor.schema)())
}
pub use crate::skills::SKILL_READ_TOOL;
pub use subagent::{AdvisorRuntime, RemoteSubagentTarget};

#[path = "subagent/action.rs"]
mod subagent_action;
pub use subagent_action::SubagentAction;

/// Resolves a normalized name from the default ACP catalog.
pub(crate) fn canonical_acp_tool_name(normalized: &str) -> Option<&'static str> {
    if let Some(descriptor) = agent_tool_descriptor(normalized) {
        return (descriptor.offer == AgentOffer::Default).then_some(descriptor.name);
    }
    let descriptor = workspace_tool_descriptor(normalized)?;
    descriptor
        .supports(WorkspaceSurface::Acp)
        .then_some(descriptor.meta.name)
}

/// Lists the core LocalMcp schemas and the default agent tool schemas.
pub fn tool_schemas() -> Vec<serde_json::Value> {
    let mut schemas = core_tool_schemas();
    schemas.extend(
        AGENT_TOOL_DESCRIPTORS
            .iter()
            .filter(|descriptor| descriptor.offer == AgentOffer::Default)
            .map(|descriptor| (descriptor.schema)()),
    );
    schemas
}

pub async fn execute_tool(
    guard: &WorkspaceGuard,
    name: &str,
    args: serde_json::Value,
) -> ToolResult {
    execute_tool_with_context(guard, name, args, subagent::current_depth_from_env(), None).await
}

pub async fn execute_tool_with_depth(
    guard: &WorkspaceGuard,
    name: &str,
    args: serde_json::Value,
    subagent_depth: usize,
) -> ToolResult {
    execute_tool_with_context(guard, name, args, subagent_depth, None).await
}

pub async fn execute_tool_with_context(
    guard: &WorkspaceGuard,
    name: &str,
    args: serde_json::Value,
    subagent_depth: usize,
    remote: Option<RemoteSubagentTarget>,
) -> ToolResult {
    execute_tool_full(guard, name, args, subagent_depth, remote, None).await
}

pub async fn execute_tool_full(
    guard: &WorkspaceGuard,
    name: &str,
    args: serde_json::Value,
    subagent_depth: usize,
    remote: Option<RemoteSubagentTarget>,
    advisor_runtime: Option<std::sync::Arc<AdvisorRuntime>>,
) -> ToolResult {
    execute_tool_with_allowed(
        guard,
        name,
        args,
        subagent_depth,
        remote,
        advisor_runtime,
        None,
    )
    .await
}

pub async fn execute_tool_with_allowed(
    guard: &WorkspaceGuard,
    name: &str,
    args: serde_json::Value,
    subagent_depth: usize,
    remote: Option<RemoteSubagentTarget>,
    advisor_runtime: Option<std::sync::Arc<AdvisorRuntime>>,
    parent_allowed_tools: Option<Vec<String>>,
) -> ToolResult {
    let result = match name {
        "subagent" => {
            let parsed: subagent::SubagentArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => {
                    return ToolResult::err(format!("invalid arguments for subagent: {e}"));
                }
            };
            subagent::run_subagent_with_allowed(
                guard,
                parsed,
                subagent_depth,
                remote,
                advisor_runtime,
                parent_allowed_tools,
            )
            .await
        }
        "fleet" => {
            let parsed: fleet::FleetToolArgs = if args.is_null() {
                fleet::FleetToolArgs::default()
            } else {
                match serde_json::from_value(args) {
                    Ok(v) => v,
                    Err(e) => return ToolResult::err(format!("invalid arguments for fleet: {e}")),
                }
            };
            fleet::run_fleet_tool_mcp(parsed, remote.as_ref()).await
        }
        _ => return execute_core_tool(guard, name, args).await,
    };

    match result {
        Ok(output) => ToolResult::ok(output),
        Err(err) => ToolResult::err(format!("{err:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_inventory_preserves_names_order_and_schema_surfaces() {
        let default_names = ["ls", "read", "edit", "shell", "search", "subagent", "fleet"];
        let extras = [
            "scope_request",
            "design_review",
            "design_edit",
            "skill_read",
            "container_run",
            "web_search",
            "web_fetch",
            "browser",
            "telegram_reply",
            "knowledge",
            "bug_report",
            "inbox",
        ];
        assert_eq!(HARNESS_TOOL_NAMES, default_names);
        assert_eq!(HARNESS_TOOL_NAMES, harness_core::tools::HARNESS_TOOL_NAMES);
        assert_eq!(
            harness_core::tools::Toolset::All.harness_tools().as_slice(),
            HARNESS_TOOL_NAMES,
        );
        assert_eq!(EXTRA_TOOL_NAMES, extras);
        assert_eq!(
            parse_extra_tools("inbox, Scope_Request, fleet, scope_request, inbox, web_fetch"),
            ["scope_request", "web_fetch", "inbox"],
        );

        let expected = ["subagent", "fleet"]
            .into_iter()
            .chain(extras)
            .collect::<Vec<_>>();
        let names = AGENT_TOOL_DESCRIPTORS
            .iter()
            .map(|descriptor| descriptor.name)
            .collect::<Vec<_>>();
        assert_eq!(names, expected);

        let mut unique: std::collections::HashSet<_> =
            CORE_WORKSPACE_TOOLS.iter().copied().collect();
        unique.extend(
            WORKSPACE_TOOL_DESCRIPTORS
                .iter()
                .flat_map(|descriptor| descriptor.meta.aliases.iter().copied()),
        );
        let defaults = tool_schemas();
        for name in default_names {
            assert_eq!(canonical_acp_tool_name(name), Some(name));
        }
        for descriptor in AGENT_TOOL_DESCRIPTORS {
            let name = descriptor.name;
            assert!(
                unique.insert(name),
                "agent tool {name} overlaps a tool name or workspace alias",
            );
            assert!(std::ptr::eq(
                agent_tool_descriptor(name).unwrap(),
                descriptor
            ));
            assert!(agent_tool_descriptor(&name.to_ascii_uppercase()).is_none());
            let schema = (descriptor.schema)();
            assert_eq!(schema["name"], name);
            let default_schema = defaults.iter().find(|schema| schema["name"] == name);
            if extras.contains(&name) {
                let plan_allowed = !matches!(name, "scope_request" | "container_run" | "browser");
                assert_eq!(descriptor.access, AgentAccess::Extra { plan_allowed });
                assert!(descriptor.is_extra());
                assert_ne!(descriptor.offer, AgentOffer::Default);
                assert_eq!(extra_tool_schema(name), Some(schema));
                assert!(default_schema.is_none());
                assert_eq!(canonical_acp_tool_name(name), None);
            } else {
                assert_eq!(descriptor.offer, AgentOffer::Default);
                assert!(!descriptor.is_extra());
                assert!(extra_tool_schema(name).is_none());
                assert_eq!(default_schema, Some(&schema));
            }
        }

        for (name, schema) in [
            (DESIGN_REVIEW_TOOL, design::review_schema()),
            (DESIGN_EDIT_TOOL, design::edit_schema()),
            (KNOWLEDGE_TOOL, knowledge::schema()),
            (BUG_REPORT_TOOL, bug_report::schema()),
            (INBOX_TOOL, inbox::schema()),
        ] {
            assert_eq!(extra_tool_schema(name), Some(schema), "schema for {name}");
        }
    }

    #[test]
    fn tool_schemas_are_deterministic_and_free_of_volatile_values() {
        let first = serde_json::to_string(&tool_schemas()).unwrap();
        assert_eq!(first, serde_json::to_string(&tool_schemas()).unwrap());
        let cwd = std::env::current_dir().unwrap();
        assert!(!first.contains(&*cwd.to_string_lossy()));
        assert!(!first.contains('\r'));
    }

    #[test]
    fn tool_schemas_follow_workspace_descriptor_metadata() {
        let schemas = tool_schemas();
        for descriptor in WORKSPACE_TOOL_DESCRIPTORS {
            let meta = descriptor.meta;
            let schema = schemas.iter().find(|schema| schema["name"] == meta.name);
            if descriptor.supports(WorkspaceSurface::LocalMcp) {
                assert_eq!(
                    schema,
                    Some(&serde_json::json!({
                        "name": meta.name,
                        "description": meta.summary,
                        "inputSchema": (meta.input_schema)(),
                    }))
                );
            } else {
                assert!(schema.is_none(), "unexpected MCP tool {}", meta.name);
            }
        }
    }

    #[test]
    fn subagent_backend_description_matches_catalog() {
        use crate::backends::{all_backends, preset_id, primary_backends, role_id};
        use crate::config::BackendPreset;

        let schema = schemas::subagent_schema();
        let backend = schema["inputSchema"]["properties"]["backend"]["description"]
            .as_str()
            .unwrap();
        let sections: Vec<_> = backend.split(". ").collect();
        let default = preset_id(BackendPreset::Agy);
        let primary: Vec<_> = primary_backends()
            .into_iter()
            .map(|provider| {
                let id = provider.id();
                let suffix = if id == default { " (default)" } else { "" };
                format!("'{id}'{suffix}")
            })
            .collect();
        let providers = all_backends();
        let aliases: Vec<_> = providers
            .iter()
            .flat_map(|provider| {
                let id = provider.id();
                provider
                    .aliases()
                    .iter()
                    .filter(move |&&alias| alias != id)
                    .map(move |alias| format!("'{alias}' -> '{id}'"))
            })
            .collect();
        let role_mappings: Vec<_> = providers
            .iter()
            .filter_map(|provider| {
                let id = provider.id();
                let role_backend = role_id(provider.preset())?;
                (role_backend != id).then(|| format!("'{id}' -> '{role_backend}'"))
            })
            .collect();
        let custom = preset_id(BackendPreset::Custom);
        assert_eq!(
            sections,
            [
                format!("Primary ACP backends: {}", primary.join(", ")),
                format!("Preset aliases: {}", aliases.join(", ")),
                format!("Role backend normalization: {}", role_mappings.join(", ")),
                format!("Use '{custom}' with cmd."),
            ]
        );
    }

    #[test]
    fn tool_schemas_cover_all_tools() {
        let schemas = tool_schemas();
        let names: Vec<&str> = schemas
            .iter()
            .filter_map(|s| s.get("name").and_then(|v| v.as_str()))
            .collect();
        let expected: Vec<_> = workspace_tool_names(WorkspaceSurface::LocalMcp)
            .chain(["subagent", "fleet"])
            .collect();
        assert_eq!(names, expected);

        let edit_props =
            schemas.iter().find(|s| s["name"] == "edit").unwrap()["inputSchema"]["properties"]
                .as_object()
                .unwrap();
        assert!(edit_props.contains_key("expected_hash"));

        let search_props =
            schemas.iter().find(|s| s["name"] == "search").unwrap()["inputSchema"]["properties"]
                .as_object()
                .unwrap();
        assert!(search_props.contains_key("regex"));
        assert!(search_props.contains_key("context_lines"));
        assert!(search_props.contains_key("files_only"));

        let shell_schema = schemas.iter().find(|s| s["name"] == "shell").unwrap();
        let shell_desc = shell_schema["description"].as_str().unwrap();
        assert!(shell_desc.contains("--unshare-net"));
        assert!(shell_desc.contains(".git/hooks"));
        assert!(shell_desc.contains(".git/config"));
        let max_out_desc = shell_schema["inputSchema"]["properties"]["max_output"]["description"]
            .as_str()
            .unwrap();
        assert!(
            max_out_desc.contains("stdout and stderr each capped up to max_output; default 20480")
        );

        let sub_schema = schemas.iter().find(|s| s["name"] == "subagent").unwrap();
        let sub_desc = sub_schema["description"].as_str().unwrap();
        assert!(sub_desc.contains("account_policy=\"spread\""));
        let sub_props = sub_schema["inputSchema"]["properties"].as_object().unwrap();
        assert!(sub_props.contains_key("account"));
        assert!(sub_props.contains_key("account_policy"));
        assert_eq!(
            sub_props["account_policy"]["enum"],
            serde_json::json!(["auto", "parent", "spread"])
        );
        for (field, expected) in [
            (
                "model",
                "Optional model identifier for the subagent session. Use dry_run=true to inspect available models. Passing an explicit model avoids the backend default. Unknown model values fail with an error.",
            ),
            (
                "reasoning",
                "Optional reasoning or thinking effort supported by the selected backend and model.",
            ),
            (
                "advisor_backend",
                "Optional ACP backend override for the subagent's advisor.",
            ),
            (
                "advisor_model",
                "Optional model identifier for the advisor on its selected backend.",
            ),
        ] {
            assert_eq!(
                sub_props[field]["description"], expected,
                "description for {field}"
            );
        }
        let resume_desc = sub_props["resume_session"]["description"].as_str().unwrap();
        assert!(resume_desc.contains("unknown resume_session"));
        assert!(sub_props.contains_key("worker"));
        let role_desc = sub_props["role"]["description"].as_str().unwrap();
        for needle in [
            "'coder'",
            "'designer'",
            "'fast'",
            "'custom'",
            "role/backend",
            "overrides",
        ] {
            assert!(
                role_desc.contains(needle),
                "role description lacks {needle}"
            );
        }
        assert!(sub_props["timeout_ms"].get("maximum").is_none());
        assert_eq!(sub_props["timeout_ms"]["minimum"], 0);

        let fleet_props =
            schemas.iter().find(|s| s["name"] == "fleet").unwrap()["inputSchema"]["properties"]
                .as_object()
                .unwrap();
        assert_eq!(fleet_props["timeout_ms"]["minimum"], 0);
        for key in [
            "action",
            "selector",
            "command",
            "tool_name",
            "tool_args",
            "prompt",
            "backend",
            "model",
            "reasoning",
            "cwd",
            "timeout_ms",
            "parallel",
            "server",
        ] {
            assert!(fleet_props.contains_key(key), "missing fleet prop {key}");
        }
    }
}
