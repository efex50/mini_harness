use super::*;
use crate::backends::{all_backends, preset_id, primary_backends, role_id};
use crate::tools::SubagentAction;

pub const DEPTH_ENV: &str = "MINI_HARNESS_SUBAGENT_DEPTH";
pub const MAX_DEPTH_ENV: &str = "MINI_HARNESS_MAX_SUBAGENT_DEPTH";
pub const DEFAULT_MAX_DEPTH: usize = 2;
/// Env override for the upper bound of `timeout_ms` (takes precedence over settings).
pub const MAX_TIMEOUT_ENV: &str = "MINI_HARNESS_SUBAGENT_MAX_TIMEOUT_MS";

const ADVISOR_SUBAGENT_TOOL: &str = roles::required_harness_tool("subagent");
const ADVISOR_ADVISE_ACTION: &str = SubagentAction::Advise.as_str();
const ADVISOR_PREFIX_PARTS: &[&str] = &[
    "[Advisor enabled] You may call `",
    ADVISOR_SUBAGENT_TOOL,
    "(action=\"",
    ADVISOR_ADVISE_ACTION,
    "\", prompt=\"...\")` to consult a senior technical advisor if you get stuck (limits and advisor model are listed in the trailing [Advisor limits] line).",
];
const ADVISOR_PREFIX_LEN: usize = roles::const_parts_len(ADVISOR_PREFIX_PARTS);
const ADVISOR_PREFIX_BYTES: [u8; ADVISOR_PREFIX_LEN] =
    roles::const_join_parts::<ADVISOR_PREFIX_LEN>(ADVISOR_PREFIX_PARTS);

/// Constant leading text of the advisor-enabled prompt (TODO C10); dynamic details trail the prompt.
pub(super) const ADVISOR_PROMPT_PREFIX: &str = match std::str::from_utf8(&ADVISOR_PREFIX_BYTES) {
    Ok(s) => s,
    Err(_) => panic!("ADVISOR_PROMPT_PREFIX produced invalid UTF-8"),
};

/// Formats an advisor-enabled prompt with a cache-stable leading prefix and trailing limits (C10).
pub(super) fn format_advisor_prompt(
    task: &str,
    max_calls: usize,
    adv_backend: Option<&str>,
    adv_model: Option<&str>,
) -> String {
    let task = task.replace("\r\n", "\n");
    let adv_backend = adv_backend.unwrap_or("default");
    let adv_model = adv_model.unwrap_or("default");
    format!(
        "{ADVISOR_PROMPT_PREFIX}\n\n{task}\n\n[Advisor limits] up to {max_calls} {ADVISOR_ADVISE_ACTION} call(s); advisor: {adv_backend}/{adv_model}."
    )
}

pub(super) const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub(super) const MIN_TIMEOUT_MS: u64 = 1_000;

#[derive(Debug, Clone, Default)]
pub struct RemoteSubagentTarget {
    pub server_addr: String,
    pub token: Option<String>,
    pub fleet: Option<crate::fleet::proto::FleetTicket>,
    pub tls: Option<crate::tls::TlsClientOptions>,
    pub advisor: Option<crate::fleet::proto::AdvisorPolicy>,
    /// Raw role spec (`coder`, `fast`, `designer`, `advisor`, `role/backend`) sent in `hello` so the server
    /// resolves it against its own settings; never resolved locally for remote sessions.
    pub role: Option<String>,
    /// Account of the parent session, a non-binding `cache_robin` affinity hint for the server.
    pub parent_account: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct SubagentArgs {
    pub action: Option<String>,
    #[schemars(transform = describe_backend)]
    pub backend: Option<String>,
    /// Subagent role: `coder`, `designer`, `fast`, `advisor`, `research`, `custom` (also
    /// `role/backend`, e.g. `coder/claude`). Absent means `custom` (free backend/model/reasoning).
    #[serde(default)]
    #[schemars(
        description = "Subagent role, resolved to a backend-specific model and reasoning level from role_candidates.json / settings. 'coder': write or fix code and tests. 'designer': architecture, specs, UI/UX and design decisions. 'fast': quick searches, summaries, mechanical edits. 'advisor': senior technical review, second opinion and hard trade-offs. 'research': read-only web research (web_search and web_fetch on local and remote ACP sessions, plus grant-gated browser locally). 'custom' (default when role is omitted): special needs, you choose backend/model/reasoning freely. Short form 'role/backend' (e.g. 'coder/claude', 'fast/agy', 'advisor/claude') is accepted. With a role, 'backend' is optional (role_candidates.json / settings default with quota-aware failover; the result states the role, backend, model and reasoning actually used), and an explicit 'model' or 'reasoning' overrides that role's default. Unknown roles fail with an error."
    )]
    pub role: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Task prompt to send to the subagent (required for 'run' unless dry_run=true, and for 'advise')."
    )]
    pub prompt: String,
    #[schemars(
        description = "Optional model identifier for the subagent session. Use dry_run=true to inspect available models. Passing an explicit model avoids the backend default. Unknown model values fail with an error."
    )]
    pub model: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Optional reasoning or thinking effort supported by the selected backend and model."
    )]
    pub reasoning: Option<String>,
    #[schemars(description = "Working directory relative to the workspace root (default '.').")]
    pub cwd: Option<String>,
    #[schemars(
        description = "Permission mode for the subagent: 'auto-read' (default), 'plan' (read-only, no edits or commands) or 'auto-all'."
    )]
    pub permission: Option<String>,
    #[schemars(
        description = "Timeout in milliseconds (0 = unlimited / no timeout; positive values minimum 1000). Default 120000 for foreground runs; background runs have no timeout unless this is set. The upper bound is configurable (settings subagent_max_timeout_ms, default 3600000; 0 disables upper bound)."
    )]
    pub timeout_ms: Option<u64>,
    #[schemars(
        description = "Allow the subagent's built-in tools instead of strictly enforcing mini-harness MCP tools (default false)."
    )]
    pub allow_agent_tools: Option<bool>,
    #[schemars(description = "Optional custom ACP command override.")]
    pub cmd: Option<String>,
    #[schemars(
        description = "Optional prior ACP session ID to resume for follow-up turns; unknown resume_session values fail with an error."
    )]
    pub resume_session: Option<String>,
    #[schemars(
        description = "Launch the subagent asynchronously and return a job_id immediately (default false)."
    )]
    pub background: Option<bool>,
    #[schemars(
        description = "Background subagent job ID for 'status', 'wait', 'cancel', or 'message' actions."
    )]
    pub job_id: Option<String>,
    /// Delivery mode for `action="message"`: `"queue"` (default), `"steer"` (next tool result),
    /// or `"interrupt"` (cancel the current turn and continue in the same session, or queue if idle).
    #[serde(default)]
    #[schemars(
        description = "Delivery mode for action='message': 'queue' (default; delivered when the current turn ends or when the subagent calls inbox), 'steer' (injected into the subagent's next tool result as <queued_messages>), or 'interrupt' (cancel the current turn and start a follow-up in the same session, or queue if idle)."
    )]
    pub mode: Option<String>,
    #[schemars(
        description = "Inspect installed backends, resolution details, and models without executing a prompt (default false)."
    )]
    pub dry_run: Option<bool>,
    #[serde(default)]
    #[schemars(
        description = "Optional connected fleet worker ID to execute this subagent on remotely via the fleet server."
    )]
    pub worker: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Opt-in to enable a senior technical advisor for this subagent via subagent(action=\"advise\") (default false)."
    )]
    pub advisor: Option<bool>,
    #[serde(default)]
    #[schemars(description = "Optional ACP backend override for the subagent's advisor.")]
    pub advisor_backend: Option<String>,
    #[serde(default)]
    #[schemars(description = "Optional model identifier for the advisor on its selected backend.")]
    pub advisor_model: Option<String>,
    /// Optional role (`advisor`/`coder`/`designer`/`fast`) used to pick the advisor's backend/model.
    #[serde(default)]
    #[schemars(
        description = "Optional role ('advisor', 'coder', 'designer', 'fast') to pick the advisor's backend, model and reasoning from role_candidates.json / the role table."
    )]
    pub advisor_role: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Maximum advisor calls allowed for this subagent (1..=5, default 3)."
    )]
    #[schemars(range(min = 1, max = 5))]
    pub advisor_max_calls: Option<usize>,
    /// Pending escalation answered by `action: "grant" | "deny"`.
    #[serde(default)]
    #[schemars(
        description = "Pending escalation ID for 'grant' or 'deny' actions (shown by 'status' and 'wait')."
    )]
    pub request_id: Option<String>,
    /// Paths delegated to the child at spawn; each must be within the caller's own scope.
    #[serde(default, deserialize_with = "deserialize_scope_grants")]
    #[schemars(
        description = "Paths outside the subagent's cwd to delegate at spawn. Each must be within your own scope."
    )]
    #[schemars(schema_with = "scope_grants_schema")]
    pub scope_grants: Option<Vec<ScopeGrantSpec>>,
    /// Optional existing account name to pin this subagent to (select-only).
    #[serde(default)]
    #[schemars(
        description = "Optional existing account name to pin this subagent to (select-only; never mutates accounts)."
    )]
    pub account: Option<String>,
    /// Parent-account routing policy: `auto` (default), `parent`, or `spread`.
    #[serde(default)]
    #[schemars(
        description = "Parent-account routing policy when `account` is not set: 'auto' (default: inherit parent account while both 5h and 7d remaining quota >= 25%, else spread across eligible accounts), 'parent' (stick to parent account while healthy), or 'spread' (ignore parent account and use other accounts' quota via cache_robin)."
    )]
    pub account_policy: Option<String>,
}

fn describe_backend(schema: &mut schemars::Schema) {
    let primary = primary_backends()
        .into_iter()
        .map(|provider| match provider.preset() {
            BackendPreset::Agy => format!("'{}' (default)", provider.id()),
            _ => format!("'{}'", provider.id()),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut aliases = Vec::new();
    let mut role_mappings = Vec::new();
    for provider in all_backends() {
        let id = provider.id();
        aliases.extend(
            provider
                .aliases()
                .iter()
                .copied()
                .filter(|alias| *alias != id)
                .map(|alias| format!("'{alias}' -> '{id}'")),
        );
        if let Some(primary) = role_id(provider.preset())
            && primary != id
        {
            role_mappings.push(format!("'{id}' -> '{primary}'"));
        }
    }
    let custom = preset_id(BackendPreset::Custom);
    schema.insert(
        "description".into(),
        format!(
            "Primary ACP backends: {primary}. Preset aliases: {}. Role backend normalization: {}. Use '{custom}' with cmd.",
            aliases.join(", "),
            role_mappings.join(", ")
        ).into(),
    );
}

// The MCP contract exposes the caller-facing grant fields, while ScopeGrantSpec
// also contains harness-assigned fields.
fn scope_grants_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "array",
        "items": {
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "access": super::super::scope::scope_access_schema(generator),
                "ttl_secs": { "type": "integer", "minimum": 1, "maximum": 3600 }
            },
            "required": ["path", "access"],
            "additionalProperties": false
        }
    })
}

pub(super) const MAX_SPAWN_GRANTS: usize = 16;

/// An LLM only names path, access and lifetime; ids and origin are assigned by the harness.
pub(super) fn deserialize_scope_grants<'de, D>(
    de: D,
) -> Result<Option<Vec<ScopeGrantSpec>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    struct Wire {
        path: String,
        access: ScopeAccess,
        #[serde(default)]
        ttl_secs: Option<u64>,
        #[serde(default)]
        max_uses: Option<u32>,
    }
    let wire: Option<Vec<Wire>> = serde::Deserialize::deserialize(de)?;
    Ok(wire.map(|list| {
        list.into_iter()
            .map(|w| ScopeGrantSpec {
                grant_id: String::new(),
                path: w.path,
                access: w.access,
                origin: GrantOrigin::Parent,
                task_id: String::new(),
                ttl_secs: w.ttl_secs.unwrap_or(SCOPE_GRANT_MAX_TTL_SECS),
                max_uses: w.max_uses,
            })
            .collect()
    }))
}

/// Canonicalizes spawn-time grants and checks that the caller may delegate each one.
pub(super) fn attenuated_grants(
    guard: &WorkspaceGuard,
    child_cwd: &Path,
    requested: &[ScopeGrantSpec],
) -> anyhow::Result<Vec<ScopeGrantSpec>> {
    if requested.len() > MAX_SPAWN_GRANTS {
        bail!("at most {MAX_SPAWN_GRANTS} scope_grants per subagent");
    }
    let probe = guard.scope().attenuate(child_cwd);
    requested
        .iter()
        .map(|spec| {
            let path = super::super::scope::canonical_target(guard.root(), &spec.path)?;
            if !guard.allow_outside() && !guard.can_delegate(&path, spec.access) {
                bail!(
                    "scope_grants: {} is outside your own scope; you cannot delegate it",
                    path.display()
                );
            }
            let spec = ScopeGrantSpec {
                grant_id: subagent_broker::new_id("grant"),
                path: path.to_string_lossy().into_owned(),
                origin: GrantOrigin::Parent,
                task_id: "spawn".to_string(),
                ttl_secs: spec.ttl_secs.min(SCOPE_GRANT_MAX_TTL_SECS),
                ..spec.clone()
            };
            probe.insert(spec.to_grant(Instant::now())?)?;
            Ok(spec)
        })
        .collect()
}

pub(super) fn parse_env_usize(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
}

pub(super) fn parse_permission_mode(raw: Option<&str>) -> anyhow::Result<PermissionMode> {
    match raw.map(str::trim) {
        None | Some("") => Ok(PermissionMode::AutoRead),
        Some(other) => PermissionMode::parse(other).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown permission mode `{other}` (expected 'auto-read', 'plan', 'ask', or 'auto-all')"
            )
        }),
    }
}

pub(super) fn parse_account_policy(
    raw: Option<&str>,
) -> anyhow::Result<crate::accounts::ParentAccountPolicy> {
    match raw.map(str::trim) {
        None | Some("") => Ok(crate::accounts::ParentAccountPolicy::Auto),
        Some(other) => crate::accounts::ParentAccountPolicy::parse(other),
    }
}
