use anyhow::{Context, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::fleet::ctl::{
    FleetClientTarget, FleetListSnapshot, call_fleet_exec, call_fleet_prompt, call_fleet_tool,
    fetch_fleet_list, normalize_fleet_server_addr, tls_options_from_env,
};
use crate::tools::RemoteSubagentTarget;

#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct FleetToolArgs {
    #[serde(default)]
    #[schemars(
        description = "Fleet action: 'list' (default), 'exec' (shell fan-out), 'tool' (harness tool fan-out), or 'prompt' (run agent prompt on a single worker)."
    )]
    pub action: String,
    #[schemars(
        description = "Worker selector: 'all', 'tag:<name>', '<worker_id>', or comma-separated unions (required for 'exec', 'tool', and 'prompt'; optional filter for 'list')."
    )]
    pub selector: Option<String>,
    #[schemars(description = "Shell command to execute when action='exec'.")]
    pub command: Option<String>,
    #[schemars(
        description = "Harness tool name ('ls', 'read', 'edit', 'shell', 'search', etc.) when action='tool'."
    )]
    pub tool_name: Option<String>,
    #[schemars(
        description = "JSON arguments object for the target harness tool when action='tool'."
    )]
    #[schemars(default, schema_with = "tool_args_schema")]
    pub tool_args: Option<Value>,
    #[schemars(description = "Task prompt to send to the matched worker when action='prompt'.")]
    pub prompt: Option<String>,
    #[schemars(
        description = "Optional ACP backend preset for action='prompt' (e.g. 'agy', 'claude')."
    )]
    pub backend: Option<String>,
    /// Optional role (`coder`/`designer`/`fast`/`custom`, or `role/backend`) for action='prompt'.
    #[serde(default)]
    #[schemars(
        description = "Optional role for action='prompt': 'coder', 'designer', 'fast' or 'custom' (also 'role/backend', e.g. 'coder/claude'). Resolved locally to backend/model/reasoning from settings; explicit model/reasoning override the role defaults."
    )]
    pub role: Option<String>,
    #[schemars(description = "Optional model identifier for action='prompt'.")]
    pub model: Option<String>,
    #[schemars(description = "Optional reasoning / thinking effort level for action='prompt'.")]
    pub reasoning: Option<String>,
    #[schemars(
        description = "Optional working directory relative to each worker's workspace root for action='exec'."
    )]
    pub cwd: Option<String>,
    #[schemars(
        description = "Timeout in milliseconds (default 30000 for 'exec'/'tool'; for 'prompt', converted to seconds with 1800s default, or 0 for unlimited / no timeout)."
    )]
    pub timeout_ms: Option<u64>,
    #[schemars(description = "Maximum concurrent workers for 'exec'/'tool' fan-out (default 64).")]
    #[schemars(range(min = 1, max = 128))]
    pub parallel: Option<usize>,
    #[schemars(
        description = "Optional fleet server address override (host[:port], defaults to MINI_HARNESS_SERVER or 127.0.0.1:7878)."
    )]
    pub server: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Opt-in to enable a senior technical advisor for action='prompt' via subagent(action=\"advise\") (default false)."
    )]
    pub advisor: Option<bool>,
    #[serde(default)]
    #[schemars(description = "Optional backend override for the remote prompt's advisor.")]
    pub advisor_backend: Option<String>,
    #[serde(default)]
    #[schemars(description = "Optional model override for the remote prompt's advisor.")]
    pub advisor_model: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Optional role ('coder', 'designer', 'fast') selecting the remote prompt's advisor backend/model/reasoning."
    )]
    pub advisor_role: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Maximum advisor calls allowed for action='prompt' (1..=5, default 3)."
    )]
    #[schemars(range(min = 1, max = 5))]
    pub advisor_max_calls: Option<usize>,
}

// The target tool supplies the shape of this open argument object.
fn tool_args_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "object" })
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Resolves a [`FleetClientTarget`] using explicit server, env vars, and remote session hints.
pub fn resolve_fleet_target(
    explicit_server: Option<&str>,
    remote_hint: Option<&RemoteSubagentTarget>,
) -> FleetClientTarget {
    let raw_server = explicit_server
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| env_nonempty("MINI_HARNESS_SERVER"))
        .or_else(|| {
            remote_hint
                .map(|r| r.server_addr.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "127.0.0.1:7878".to_string());

    let token = env_nonempty("MINI_HARNESS_CTL_TOKEN")
        .or_else(|| {
            remote_hint
                .and_then(|r| r.token.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        })
        .or_else(|| env_nonempty("MINI_HARNESS_TOKEN"));

    let tls = tls_options_from_env().or_else(|| remote_hint.and_then(|r| r.tls.clone()));

    FleetClientTarget {
        server: normalize_fleet_server_addr(&raw_server),
        token,
        tls,
    }
}

fn require_nonempty<'a>(
    opt: Option<&'a str>,
    field: &str,
    action: &str,
) -> anyhow::Result<&'a str> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .with_context(|| format!("fleet action '{action}' requires non-empty '{field}'"))
}

fn format_fleet_list_snapshot(snap: &FleetListSnapshot, selector: Option<&str>) -> String {
    let mut lines = Vec::new();
    if snap.workers.is_empty() {
        if selector.is_some() {
            lines.push("No workers matched.".to_string());
        } else {
            lines.push("No workers connected.".to_string());
        }
    } else {
        let headers = [
            "ID", "OS/ARCH", "TAGS", "PERM", "CWD", "RTT", "STATUS", "TASKS",
        ];
        let rows: Vec<[String; 8]> = snap
            .workers
            .iter()
            .map(|w| {
                let tags = if w.tags.is_empty() {
                    "-".to_string()
                } else {
                    w.tags.join(",")
                };
                let rtt = w
                    .rtt_ms
                    .map(|ms| format!("{ms}ms"))
                    .unwrap_or_else(|| "-".to_string());
                [
                    w.id.clone(),
                    format!("{}/{}", w.os, w.arch),
                    tags,
                    w.permission.clone(),
                    w.cwd.clone(),
                    rtt,
                    w.status.clone(),
                    format!("{}/{}", w.active_tasks, w.inflight),
                ]
            })
            .collect();

        let mut widths = [0usize; 8];
        for (i, h) in headers.iter().enumerate() {
            widths[i] = h.len();
        }
        for row in &rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(cell.len());
            }
        }

        lines.push(format_table_row(&headers, &widths));
        for row in &rows {
            let refs: [&str; 8] = std::array::from_fn(|i| row[i].as_str());
            lines.push(format_table_row(&refs, &widths));
        }
    }

    lines.push(format!("ACP: {}/{}", snap.acp_active, snap.acp_max));
    lines.join("\n")
}

fn format_table_row(cols: &[&str; 8], widths: &[usize; 8]) -> String {
    let mut line = String::new();
    for (i, (col, width)) in cols.iter().zip(widths.iter()).enumerate() {
        if i > 0 {
            line.push_str("  ");
        }
        if i == cols.len() - 1 {
            line.push_str(col);
        } else {
            line.push_str(&format!("{col:<width$}"));
        }
    }
    line
}

/// Executes the `fleet` MCP tool (`list`, `exec`, `tool`, `prompt`) against a fleet server.
pub async fn run_fleet_tool_mcp(
    args: FleetToolArgs,
    remote_hint: Option<&RemoteSubagentTarget>,
) -> anyhow::Result<String> {
    let action = {
        let trimmed = args.action.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            "list".to_string()
        } else {
            trimmed
        }
    };

    let target = resolve_fleet_target(args.server.as_deref(), remote_hint);

    match action.as_str() {
        "list" => {
            let selector = args
                .selector
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let snap = fetch_fleet_list(&target, selector).await?;
            Ok(format_fleet_list_snapshot(&snap, selector))
        }
        "exec" => {
            let selector = require_nonempty(args.selector.as_deref(), "selector", "exec")?;
            let command = require_nonempty(args.command.as_deref(), "command", "exec")?;
            let timeout_ms = args.timeout_ms.unwrap_or(30_000).clamp(100, 300_000);
            let parallel = args.parallel.unwrap_or(64).clamp(1, 128);
            let cwd = args.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let (text, _any_failed) =
                call_fleet_exec(&target, selector, command, cwd, timeout_ms, parallel).await?;
            Ok(text)
        }
        "tool" => {
            let selector = require_nonempty(args.selector.as_deref(), "selector", "tool")?;
            let tool_name = require_nonempty(args.tool_name.as_deref(), "tool_name", "tool")?;
            let tool_args = args.tool_args.unwrap_or_else(|| json!({}));
            let timeout_ms = args.timeout_ms.unwrap_or(30_000).clamp(100, 300_000);
            let parallel = args.parallel.unwrap_or(64).clamp(1, 128);
            let (text, _any_failed) = call_fleet_tool(
                &target, selector, tool_name, tool_args, timeout_ms, parallel,
            )
            .await?;
            Ok(text)
        }
        "prompt" => {
            let selector = require_nonempty(args.selector.as_deref(), "selector", "prompt")?;
            let prompt = require_nonempty(args.prompt.as_deref(), "prompt", "prompt")?;
            let timeout_secs = match args.timeout_ms {
                Some(0) => 0,
                Some(ms) => ms.div_ceil(1000).max(1),
                None => 1800,
            };
            let (selection, advisor) = super::subagent::resolve_remote_prompt(
                args.role.as_deref(),
                args.backend.as_deref(),
                args.model.as_deref(),
                args.reasoning.as_deref(),
                args.advisor,
                args.advisor_role.as_deref(),
                args.advisor_backend.as_deref(),
                args.advisor_model.as_deref(),
                args.advisor_max_calls,
            )?;
            call_fleet_prompt(
                &target,
                selector,
                prompt,
                selection.backend.as_deref(),
                selection.model.as_deref(),
                selection.reasoning.as_deref(),
                timeout_secs,
                30,
                advisor,
            )
            .await
        }
        _ => bail!("unknown fleet action '{action}'; expected 'list', 'exec', 'tool', or 'prompt'"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::proto::WorkerView;

    #[test]
    fn format_fleet_list_snapshot_renders_workers_and_acp() {
        let snap = FleetListSnapshot {
            workers: vec![WorkerView {
                id: "w1".to_string(),
                hostname: "host1".to_string(),
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                version: "0.1.0".to_string(),
                cwd: "/repo".to_string(),
                tags: vec!["gpu".to_string()],
                permission: "auto-read".to_string(),
                allow_outside_workspace: false,
                prompt: true,
                peer: "127.0.0.1:4000".to_string(),
                connected_secs: 42,
                rtt_ms: Some(3),
                status: "online".to_string(),
                active_tasks: 0,
                inflight: 0,
                draining: false,
                token_id: None,
                token_name: None,
                health: None,
            }],
            acp_active: 1,
            acp_max: 8,
        };
        let text = format_fleet_list_snapshot(&snap, None);
        assert!(text.contains("ID"));
        assert!(text.contains("w1"));
        assert!(text.contains("linux/x86_64"));
        assert!(text.contains("gpu"));
        assert!(text.contains("3ms"));
        assert!(text.ends_with("ACP: 1/8"));
    }

    #[tokio::test]
    async fn validates_required_fields_and_unknown_action() {
        let err = run_fleet_tool_mcp(
            FleetToolArgs {
                action: "bogus".to_string(),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("unknown fleet action 'bogus'"));

        let err = run_fleet_tool_mcp(
            FleetToolArgs {
                action: "exec".to_string(),
                selector: Some("all".to_string()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("requires non-empty 'command'"));

        let err = run_fleet_tool_mcp(
            FleetToolArgs {
                action: "tool".to_string(),
                selector: Some("all".to_string()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("requires non-empty 'tool_name'"));

        let err = run_fleet_tool_mcp(
            FleetToolArgs {
                action: "prompt".to_string(),
                selector: Some("w1".to_string()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("requires non-empty 'prompt'"));
    }
}
