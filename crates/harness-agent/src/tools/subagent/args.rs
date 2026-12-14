use super::*;

pub const DEPTH_ENV: &str = "MINI_HARNESS_SUBAGENT_DEPTH";
pub const MAX_DEPTH_ENV: &str = "MINI_HARNESS_MAX_SUBAGENT_DEPTH";
pub const DEFAULT_MAX_DEPTH: usize = 2;
/// Env override for the upper bound of `timeout_ms` (takes precedence over settings).
pub const MAX_TIMEOUT_ENV: &str = "MINI_HARNESS_SUBAGENT_MAX_TIMEOUT_MS";

/// Constant leading text of the advisor-enabled prompt (TODO C10); dynamic details trail the prompt.
pub(super) const ADVISOR_PROMPT_PREFIX: &str = "[Advisor enabled] You may call `subagent(action=\"advise\", prompt=\"...\")` to consult a senior technical advisor if you get stuck (limits and advisor model are listed in the trailing [Advisor limits] line).";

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

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SubagentArgs {
    pub action: Option<String>,
    pub backend: Option<String>,
    /// Subagent role: `coder`, `designer`, `fast`, `advisor`, `research`, `custom` (also
    /// `role/backend`, e.g. `coder/claude`). Absent means `custom` (free backend/model/reasoning).
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub prompt: String,
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
    pub cwd: Option<String>,
    pub permission: Option<String>,
    pub timeout_ms: Option<u64>,
    pub allow_agent_tools: Option<bool>,
    pub cmd: Option<String>,
    pub resume_session: Option<String>,
    pub background: Option<bool>,
    pub job_id: Option<String>,
    /// Delivery mode for `action="message"`: `"queue"` (default), `"steer"` (next tool result),
    /// or `"interrupt"` (cancel the current turn and continue in the same session, or queue if idle).
    #[serde(default)]
    pub mode: Option<String>,
    pub dry_run: Option<bool>,
    #[serde(default)]
    pub worker: Option<String>,
    #[serde(default)]
    pub advisor: Option<bool>,
    #[serde(default)]
    pub advisor_backend: Option<String>,
    #[serde(default)]
    pub advisor_model: Option<String>,
    /// Optional role (`advisor`/`coder`/`designer`/`fast`) used to pick the advisor's backend/model.
    #[serde(default)]
    pub advisor_role: Option<String>,
    #[serde(default)]
    pub advisor_max_calls: Option<usize>,
    /// Pending escalation answered by `action: "grant" | "deny"`.
    #[serde(default)]
    pub request_id: Option<String>,
    /// Paths delegated to the child at spawn; each must be within the caller's own scope.
    #[serde(default, deserialize_with = "deserialize_scope_grants")]
    pub scope_grants: Option<Vec<ScopeGrantSpec>>,
    /// Optional existing account name to pin this subagent to (select-only).
    #[serde(default)]
    pub account: Option<String>,
    /// Parent-account routing policy: `auto` (default), `parent`, or `spread`.
    #[serde(default)]
    pub account_policy: Option<String>,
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
