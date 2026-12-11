//! `container_run`: the MCP face of the rootless Podman executor. The project's
//! `podman_policy` decides whether it runs, and `Ask` always goes to a human decider,
//! whatever the permission mode.

use std::path::Path;

use anyhow::{Context, anyhow, bail};
use harness_core::error::escape_data_close;
use harness_core::fleet::redact::redact_secrets;
use harness_core::net_policy::{NetMode, PodmanLimits, PodmanPolicy};
use harness_core::tools::container::{
    ContainerRunRequest, run_container, validate_container_env, validate_image,
};
use serde_json::{Value, json};

use super::WorkspaceGuard;
use super::subagent_broker::{
    Broker, EscalationBinding, EscalationDecision, EscalationKind, EscalationRequest, sha256_hex,
};

pub const CONTAINER_RUN_TOOL: &str = "container_run";

/// Approval prompts truncate long text, so a request that would not be shown whole is refused.
const APPROVAL_MAX_LINES: usize = 12;
const APPROVAL_LINE_CHARS: usize = 200;
const APPROVAL_MAX_CHARS: usize = 1500;

pub fn container_run_tool_schema() -> Value {
    json!({
        "name": CONTAINER_RUN_TOOL,
        "description": "Run one command in a throwaway rootless Podman container with the workspace mounted at /workspace. The project policy may require human approval; keep argv short (put long scripts in a workspace file).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "image": { "type": "string", "description": "Fully qualified image from an allowed registry, e.g. docker.io/library/python:3.12-slim." },
                "argv": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 64, "description": "Command and arguments." },
                "workdir": { "type": "string", "description": "Directory relative to the workspace root." },
                "env": { "type": "object", "additionalProperties": { "type": "string" } },
                "timeout_secs": { "type": "integer", "minimum": 0, "description": "Timeout in seconds (0 = unlimited, subject to project max_timeout_secs)." },
                "want_net": { "type": "boolean", "description": "Attach network, only if network access is already allowed." }
            },
            "required": ["image", "argv"],
            "additionalProperties": false
        }
    })
}

/// Stable, label-safe identifier of the workspace.
pub(crate) fn workspace_project_id(root: &Path) -> String {
    let hash = sha256_hex(root.as_os_str().as_encoded_bytes());
    format!("ws-{}", hash.chars().take(16).collect::<String>())
}

/// Agent-written text as it appears in an approval prompt.
fn shown<T: serde::Serialize>(value: &T) -> anyhow::Result<String> {
    Ok(escape_data_close(&redact_secrets(&serde_json::to_string(
        value,
    )?)))
}

fn approval_summary(
    req: &ContainerRunRequest,
    net_mode: NetMode,
    limits: &PodmanLimits,
) -> anyhow::Result<String> {
    let net = match (req.want_net, net_mode) {
        (true, NetMode::UserNet) => "on",
        (true, NetMode::None) => "off (requested, not allowed)",
        (false, _) => "off",
    };
    let timeout = match harness_core::net_policy::resolve_podman_timeout_secs(
        req.timeout_secs,
        limits.max_timeout_secs,
    ) {
        Some(secs) => format!("{secs}s"),
        None => "unlimited".to_string(),
    };
    let fields = [
        format!("net: {net} | timeout: {timeout}"),
        "<data source=\"container-request\">".to_string(),
        format!("image: {}", shown(&req.image)?),
        format!("argv: {}", shown(&req.argv)?),
        format!("workdir: {}", shown(&req.workdir)?),
        format!("env: {}", shown(&req.env)?),
        "</data>".to_string(),
    ];
    let mut lines = Vec::new();
    for field in &fields {
        let chars: Vec<char> = field.chars().collect();
        lines.extend(
            chars
                .chunks(APPROVAL_LINE_CHARS)
                .map(|c| c.iter().collect::<String>()),
        );
    }
    let summary = lines.join("\n");
    if lines.len() > APPROVAL_MAX_LINES || summary.chars().count() > APPROVAL_MAX_CHARS {
        bail!(
            "request is too long to be shown whole for approval; put the script in a workspace file"
        );
    }
    Ok(summary)
}

/// Runs one `container_run` call. `approver` is only consulted under [`PodmanPolicy::Ask`].
pub async fn run_container_tool(
    guard: &WorkspaceGuard,
    raw_args: &Value,
    project_id: &str,
    approver: (&Broker, &EscalationBinding),
) -> anyhow::Result<String> {
    let req: ContainerRunRequest = serde_json::from_value(raw_args.clone())
        .map_err(|e| anyhow!("invalid arguments for {CONTAINER_RUN_TOOL}: {e}"))?;
    let policy = guard.scope().podman_policy();
    if policy == PodmanPolicy::Off {
        bail!("container_run disabled by project podman_policy");
    }
    let limits = guard.scope().podman_limits().clamped();
    let current_net = || {
        if req.want_net {
            guard.scope().current_net().0
        } else {
            NetMode::None
        }
    };
    let mut net_mode = current_net();
    if policy == PodmanPolicy::Ask {
        // Never put a request in front of a human that could not run anyway.
        validate_image(&req.image, &limits.allowed_registries)?;
        validate_container_env(&req.env).context("invalid env")?;
        let summary = approval_summary(&req, net_mode, &limits)?;
        let (broker, binding) = approver;
        let request = EscalationRequest::new(
            binding.task_id,
            binding.depth,
            EscalationKind::Tool {
                title: CONTAINER_RUN_TOOL.to_string(),
                summary,
                args_hash: sha256_hex(format!("{raw_args}|{net_mode:?}").as_bytes()),
            },
            "",
        );
        match broker.escalate(binding, request).await {
            EscalationDecision::Grant { .. } => {}
            EscalationDecision::Deny { reason } => bail!("container_run denied: {reason}"),
            EscalationDecision::ForwardUp => bail!("container_run was not decided"),
        }
        // A grant may expire while waiting, and one gained meanwhile was not approved here.
        if current_net() == NetMode::None {
            net_mode = NetMode::None;
        }
    }
    run_container(guard, req, net_mode, &limits, project_id).await
}

#[cfg(test)]
mod tests {
    use super::super::subagent_broker::broker;
    use super::*;

    const IMAGE: &str = "docker.io/library/alpine:3";

    async fn run(policy: PodmanPolicy, raw: Value) -> String {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        guard.scope().set_podman_policy(policy);
        let binding = EscalationBinding::top_level(guard.clone(), None);
        run_container_tool(&guard, &raw, "proj", (&broker(), &binding))
            .await
            .unwrap_err()
            .to_string()
    }

    #[tokio::test]
    async fn policy_off_denies_and_ask_needs_a_decider() {
        let raw = json!({ "image": IMAGE, "argv": ["true"] });
        let err = run(PodmanPolicy::Off, raw.clone()).await;
        assert!(err.contains("disabled by project podman_policy"), "{err}");
        let err = run(PodmanPolicy::Ask, raw).await;
        assert!(err.contains("container_run denied"), "{err}");
    }

    #[tokio::test]
    async fn unknown_fields_and_unshowable_requests_are_refused() {
        let raw = json!({ "image": IMAGE, "argv": ["true"], "privileged": true });
        let err = run(PodmanPolicy::On, raw).await;
        assert!(err.contains("unknown field"), "{err}");
        let raw = json!({ "image": IMAGE, "argv": ["x".repeat(4000)] });
        let err = run(PodmanPolicy::Ask, raw).await;
        assert!(err.contains("too long"), "{err}");
    }

    #[test]
    fn container_run_is_a_harness_mcp_tool() {
        let found = crate::acp::types::is_harness_mcp_tool(
            "mcp__mini-harness__container_run",
            &Value::Null,
            &Value::Null,
        );
        assert_eq!(found, Some(CONTAINER_RUN_TOOL));
        let schema = crate::tools::extra_tool_schema(CONTAINER_RUN_TOOL);
        assert_eq!(schema, Some(container_run_tool_schema()));
    }

    #[test]
    fn approval_summary_formats_unlimited_and_capped_timeouts() {
        let make_req = |timeout_secs: u32| ContainerRunRequest {
            image: IMAGE.to_string(),
            argv: vec!["true".to_string()],
            workdir: None,
            env: std::collections::BTreeMap::new(),
            timeout_secs,
            want_net: false,
        };
        let limits = |max_timeout_secs: u32| PodmanLimits {
            max_timeout_secs,
            ..PodmanLimits::default()
        };

        let s1 = approval_summary(&make_req(0), NetMode::None, &limits(0)).unwrap();
        assert!(s1.contains("timeout: unlimited"), "{s1}");

        let s2 = approval_summary(&make_req(0), NetMode::None, &limits(600)).unwrap();
        assert!(s2.contains("timeout: 600s"), "{s2}");

        let s3 = approval_summary(&make_req(120), NetMode::None, &limits(0)).unwrap();
        assert!(s3.contains("timeout: 120s"), "{s3}");
    }
}
