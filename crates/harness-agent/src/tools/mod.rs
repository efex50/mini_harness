pub mod browser;
pub mod container;
pub mod design;
pub mod fleet;
pub mod inbox;
pub mod knowledge;
pub mod role_catalog;
pub mod roles;
pub mod scope;
pub mod subagent;
pub mod subagent_broker;
pub mod subagent_pool;
pub mod tg_reply;
pub mod web;

// The local `browser` and `web` modules deliberately shadow the core ones they wrap.
pub use harness_core::tools::*;
pub use inbox::{INBOX_TOOL, current_inbox, with_inbox};
pub use knowledge::{KNOWLEDGE_TOOL, KnowledgeFuture, KnowledgeSink};
pub use tg_reply::{TELEGRAM_REPLY_TOOL, TgReplyFuture, TgReplySink};

/// Env var on an MCP server entry naming the opt-in tools of that session. The `--tools` flag
/// selects only the default catalog from [`tool_schemas`].
pub const MCP_EXTRA_TOOLS_ENV: &str = "MINI_HARNESS_MCP_EXTRA_TOOLS";

/// Tools served only to sessions that ask for them; never part of [`tool_schemas`].
pub const EXTRA_TOOL_NAMES: &[&str] = &[
    SCOPE_REQUEST_TOOL,
    DESIGN_REVIEW_TOOL,
    DESIGN_EDIT_TOOL,
    SKILL_READ_TOOL,
    container::CONTAINER_RUN_TOOL,
    web::WEB_SEARCH_TOOL,
    web::WEB_FETCH_TOOL,
    browser::BROWSER_TOOL,
    tg_reply::TELEGRAM_REPLY_TOOL,
    knowledge::KNOWLEDGE_TOOL,
    inbox::INBOX_TOOL,
];

/// Known names of a comma-separated [`MCP_EXTRA_TOOLS_ENV`] value, in [`EXTRA_TOOL_NAMES`] order.
pub fn parse_extra_tools(raw: &str) -> Vec<&'static str> {
    EXTRA_TOOL_NAMES
        .iter()
        .copied()
        .filter(|name| raw.split(',').any(|r| r.trim() == *name))
        .collect()
}

pub fn extra_tool_schema(name: &str) -> Option<serde_json::Value> {
    match name {
        SCOPE_REQUEST_TOOL => Some(scope::schema()),
        DESIGN_REVIEW_TOOL => Some(design::review_schema()),
        DESIGN_EDIT_TOOL => Some(design::edit_schema()),
        SKILL_READ_TOOL => Some(crate::skills::schema()),
        container::CONTAINER_RUN_TOOL => Some(container::container_run_tool_schema()),
        web::WEB_SEARCH_TOOL => Some(web::web_search_schema()),
        web::WEB_FETCH_TOOL => Some(web::web_fetch_schema()),
        browser::BROWSER_TOOL => Some(browser::schema()),
        tg_reply::TELEGRAM_REPLY_TOOL => Some(tg_reply::schema()),
        knowledge::KNOWLEDGE_TOOL => Some(knowledge::schema()),
        inbox::INBOX_TOOL => Some(inbox::schema()),
        _ => None,
    }
}
pub use crate::skills::SKILL_READ_TOOL;
pub use subagent::{AdvisorRuntime, RemoteSubagentTarget};

#[path = "subagent/action.rs"]
mod subagent_action;
pub use subagent_action::SubagentAction;

/// Resolves a normalized name from the default ACP catalog.
pub(crate) fn canonical_acp_tool_name(name: &str) -> Option<&'static str> {
    if EXTRA_TOOL_NAMES.contains(&name) {
        return None;
    }
    if let Some(descriptor) = workspace_tool_descriptor(name) {
        return descriptor
            .supports(WorkspaceSurface::Acp)
            .then_some(descriptor.meta.name);
    }
    HARNESS_TOOL_NAMES
        .iter()
        .copied()
        .find(|tool| *tool == name)
}

/// Lists the core LocalMcp schemas and the default agent tool schemas.
pub fn tool_schemas() -> Vec<serde_json::Value> {
    let actions: Vec<_> = SubagentAction::ALL
        .iter()
        .map(|action| action.as_str())
        .collect();
    let action_description = SubagentAction::ALL
        .iter()
        .map(|action| format!("{} — {}", action.as_str(), action.description()))
        .collect::<Vec<_>>()
        .join("\n");
    let mut schemas = core_tool_schemas();
    schemas.extend(vec![
        serde_json::json!({
            "name": "subagent",
            "description": "Delegate a task to a subagent running on an ACP backend inside the workspace with harness tools. Primary backends: 'agy' (default), 'claude', 'opencode' and 'codex' (alias 'codex-acp') (with aliases 'gemini'/'gemini-acp' -> 'agy' and 'claude-adapter'/'claude-agent-acp' -> 'claude'), or 'custom' (with cmd). Always prefer role-based delegation ('coder', 'designer', 'fast', 'advisor', 'research', 'custom') over monolithic single-session work or raw backend/model so work routes through role_candidates.json and spreads quota across accounts; never run external CLI agents via shell `-p` unless explicitly requested in the prompt. Use dry_run=true to inspect installed backends and available models, background=true to run asynchronously, or resume_session to continue a prior session. Reuse a worker with resume_session for sequential tasks; spawn new workers only for parallel work. By default (`account_policy=\"auto\"`), a child inherits the parent account while its 5h and 7d quota remain >= 25% and spills to other accounts otherwise; pass `account_policy=\"spread\"` to always use other accounts' quota via cache_robin, `account_policy=\"parent\"` to stick to the parent account while healthy, or `account` to select a specific existing account.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": actions,
                        "description": action_description
                    },
                    "job_id": {
                        "type": "string",
                        "description": "Background subagent job ID for 'status', 'wait', 'cancel', or 'message' actions."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["queue", "steer", "interrupt"],
                        "description": "Delivery mode for action='message': 'queue' (default; delivered when the current turn ends or when the subagent calls inbox), 'steer' (injected into the subagent's next tool result as <queued_messages>), or 'interrupt' (cancel the current turn and start a follow-up in the same session, or queue if idle)."
                    },
                    "request_id": {
                        "type": "string",
                        "description": "Pending escalation ID for 'grant' or 'deny' actions (shown by 'status' and 'wait')."
                    },
                    "scope_grants": {
                        "type": "array",
                        "description": "Paths outside the subagent's cwd to delegate at spawn. Each must be within your own scope.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string" },
                                "access": { "type": "string", "enum": ["read", "write"] },
                                "ttl_secs": { "type": "integer", "minimum": 1, "maximum": 3600 }
                            },
                            "required": ["path", "access"],
                            "additionalProperties": false
                        }
                    },
                    "role": {
                        "type": "string",
                        "description": "Subagent role, resolved to a backend-specific model and reasoning level from role_candidates.json / settings. 'coder': write or fix code and tests. 'designer': architecture, specs, UI/UX and design decisions. 'fast': quick searches, summaries, mechanical edits. 'advisor': senior technical review, second opinion and hard trade-offs. 'research': read-only web research (web_search, web_fetch, grant-gated browser; local only). 'custom' (default when role is omitted): special needs, you choose backend/model/reasoning freely. Short form 'role/backend' (e.g. 'coder/claude', 'fast/agy', 'advisor/claude') is accepted. With a role, 'backend' is optional (role_candidates.json / settings default with quota-aware failover; the result states the role, backend, model and reasoning actually used), and an explicit 'model' or 'reasoning' overrides that role's default. Unknown roles fail with an error."
                    },
                    "backend": {
                        "type": "string",
                        "description": "ACP backend preset: primary backends 'agy' (default), 'claude', 'opencode' and 'codex' (alias 'codex-acp'), with aliases 'gemini'/'gemini-acp' (-> 'agy') and 'claude-adapter'/'claude-agent-acp' (-> 'claude'), or 'custom' (with cmd)."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Task prompt to send to the subagent (required for 'run' unless dry_run=true, and for 'advise')."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional model identifier to select on the subagent session (use dry_run=true to inspect available models). Passing an explicit model is recommended (e.g. 'haiku' or 'sonnet' on 'claude', 'gemini-4-hydrogen' on 'agy') to avoid running on a backend's default model; unknown model values fail with an error."
                    },
                    "reasoning": {
                        "type": "string",
                        "description": "Optional reasoning / thinking effort level (e.g. 'low', 'medium', 'high', 'xhigh', 'max', 'default')."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Working directory relative to the workspace root (default '.')."
                    },
                    "permission": {
                        "type": "string",
                        "description": "Permission mode for the subagent: 'auto-read' (default), 'plan' (read-only, no edits or commands) or 'auto-all'."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Timeout in milliseconds (0 = unlimited / no timeout; positive values minimum 1000). Default 120000 for foreground runs; background runs have no timeout unless this is set. The upper bound is configurable (settings subagent_max_timeout_ms, default 3600000; 0 disables upper bound)."
                    },
                    "allow_agent_tools": {
                        "type": "boolean",
                        "description": "Allow the subagent's built-in tools instead of strictly enforcing mini-harness MCP tools (default false)."
                    },
                    "cmd": {
                        "type": "string",
                        "description": "Optional custom ACP command override."
                    },
                    "background": {
                        "type": "boolean",
                        "description": "Launch the subagent asynchronously and return a job_id immediately (default false)."
                    },
                    "resume_session": {
                        "type": "string",
                        "description": "Optional prior ACP session ID to resume for follow-up turns; unknown resume_session values fail with an error."
                    },
                    "dry_run": {
                        "type": "boolean",
                        "description": "Inspect installed backends, resolution details, and models without executing a prompt (default false)."
                    },
                    "worker": {
                        "type": "string",
                        "description": "Optional connected fleet worker ID to execute this subagent on remotely via the fleet server."
                    },
                    "advisor": {
                        "type": "boolean",
                        "description": "Opt-in to enable a senior technical advisor for this subagent via subagent(action=\"advise\") (default false)."
                    },
                    "advisor_backend": {
                        "type": "string",
                        "description": "Optional backend override for the subagent's advisor (e.g. 'claude', 'agy')."
                    },
                    "advisor_model": {
                        "type": "string",
                        "description": "Optional model override for the subagent's advisor (e.g. 'opus', 'gemini-4-neon')."
                    },
                    "advisor_role": {
                        "type": "string",
                        "description": "Optional role ('advisor', 'coder', 'designer', 'fast') to pick the advisor's backend, model and reasoning from role_candidates.json / the role table."
                    },
                    "advisor_max_calls": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 5,
                        "description": "Maximum advisor calls allowed for this subagent (1..=5, default 3)."
                    },
                    "account": {
                        "type": "string",
                        "description": "Optional existing account name to pin this subagent to (select-only; never mutates accounts)."
                    },
                    "account_policy": {
                        "type": "string",
                        "enum": ["auto", "parent", "spread"],
                        "description": "Parent-account routing policy when `account` is not set: 'auto' (default: inherit parent account while both 5h and 7d remaining quota >= 25%, else spread across eligible accounts), 'parent' (stick to parent account while healthy), or 'spread' (ignore parent account and use other accounts' quota via cache_robin)."
                    }
                },
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "fleet",
            "description": "Inspect connected fleet workers or run commands, harness tools, or agent prompts across remote fleet workers via the fleet server.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "description": "Fleet action: 'list' (default), 'exec' (shell fan-out), 'tool' (harness tool fan-out), or 'prompt' (run agent prompt on a single worker)."
                    },
                    "selector": {
                        "type": "string",
                        "description": "Worker selector: 'all', 'tag:<name>', '<worker_id>', or comma-separated unions (required for 'exec', 'tool', and 'prompt'; optional filter for 'list')."
                    },
                    "command": {
                        "type": "string",
                        "description": "Shell command to execute when action='exec'."
                    },
                    "tool_name": {
                        "type": "string",
                        "description": "Harness tool name ('ls', 'read', 'edit', 'shell', 'search', etc.) when action='tool'."
                    },
                    "tool_args": {
                        "type": "object",
                        "description": "JSON arguments object for the target harness tool when action='tool'."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Task prompt to send to the matched worker when action='prompt'."
                    },
                    "backend": {
                        "type": "string",
                        "description": "Optional ACP backend preset for action='prompt' (e.g. 'agy', 'claude')."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional model identifier for action='prompt'."
                    },
                    "reasoning": {
                        "type": "string",
                        "description": "Optional reasoning / thinking effort level for action='prompt'."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Optional working directory relative to each worker's workspace root for action='exec'."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Timeout in milliseconds (default 30000 for 'exec'/'tool'; for 'prompt', converted to seconds with 1800s default, or 0 for unlimited / no timeout)."
                    },
                    "parallel": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 128,
                        "description": "Maximum concurrent workers for 'exec'/'tool' fan-out (default 64)."
                    },
                    "server": {
                        "type": "string",
                        "description": "Optional fleet server address override (host[:port], defaults to MINI_HARNESS_SERVER or 127.0.0.1:7878)."
                    },
                    "advisor": {
                        "type": "boolean",
                        "description": "Opt-in to enable a senior technical advisor for action='prompt' via subagent(action=\"advise\") (default false)."
                    },
                    "advisor_backend": {
                        "type": "string",
                        "description": "Optional backend override for the remote prompt's advisor."
                    },
                    "advisor_model": {
                        "type": "string",
                        "description": "Optional model override for the remote prompt's advisor."
                    },
                    "role": {
                        "type": "string",
                        "description": "Optional role for action='prompt': 'coder', 'designer', 'fast' or 'custom' (also 'role/backend', e.g. 'coder/claude'). Resolved locally to backend/model/reasoning from settings; explicit model/reasoning override the role defaults."
                    },
                    "advisor_role": {
                        "type": "string",
                        "description": "Optional role ('coder', 'designer', 'fast') selecting the remote prompt's advisor backend/model/reasoning."
                    },
                    "advisor_max_calls": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 5,
                        "description": "Maximum advisor calls allowed for action='prompt' (1..=5, default 3)."
                    }
                },
                "additionalProperties": false
            }
        }),
    ]);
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
        let backend_desc = sub_props["backend"]["description"].as_str().unwrap();
        assert!(backend_desc.contains("'agy' (default)"));
        assert!(backend_desc.contains("'claude'"));
        assert!(backend_desc.contains("'codex'"));
        assert!(backend_desc.contains("'gemini-acp'"));
        assert!(backend_desc.contains("'claude-agent-acp'"));
        let model_desc = sub_props["model"]["description"].as_str().unwrap();
        assert!(model_desc.contains("unknown model"));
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
