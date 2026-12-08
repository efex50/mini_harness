//! `scope_request`: an agent asks to reach a path outside its workspace (plan §5.3).
//!
//! The harness canonicalizes the path and classifies it; the LLM only names it.

use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, bail};
use serde_json::{Value, json};

use super::subagent_broker::{
    Broker, EscalationBinding, EscalationDecision, EscalationKind, EscalationRequest, ScopeLevel,
};
use super::{GrantOrigin, SCOPE_GRANT_MAX_TTL_SECS, ScopeAccess, ScopeGrantSpec, ScopeSet};
use super::{SCOPE_REQUEST_TOOL, WorkspaceGuard};

const DEFAULT_TTL_SECS: u64 = 600;

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeRequestArgs {
    pub path: String,
    pub access: ScopeAccess,
    pub reason: String,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

pub fn schema() -> Value {
    json!({
        "name": SCOPE_REQUEST_TOOL,
        "description": "Ask for temporary access to one existing file or directory outside your workspace. A parent agent or a human decides; a denial is final for this task. Request the narrowest path and access you need.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Existing file or directory (no symlinks), absolute or relative to the workspace root." },
                "access": { "type": "string", "enum": ["read", "write"] },
                "reason": { "type": "string", "description": "Why the task needs it." },
                "ttl_secs": { "type": "integer", "minimum": 1, "maximum": SCOPE_GRANT_MAX_TTL_SECS, "description": "Lifetime of the grant (default 600)." }
            },
            "required": ["path", "access", "reason"],
            "additionalProperties": false
        }
    })
}

/// Resolves `raw` against `root` to an existing path that involves no symlink.
pub(crate) fn canonical_target(root: &Path, raw: &str) -> anyhow::Result<PathBuf> {
    if raw.trim().is_empty() {
        bail!("path cannot be empty");
    }
    let mut lexical = PathBuf::new();
    for part in root.join(raw).components() {
        match part {
            Component::CurDir => {}
            // Resolving `..` lexically could hide a symlink in front of it.
            Component::ParentDir if lexical.is_symlink() => {
                bail!("path goes through a symlink: {raw}")
            }
            Component::ParentDir => {
                lexical.pop();
            }
            other => lexical.push(other),
        }
    }
    let canonical = std::fs::canonicalize(&lexical).with_context(|| format!("not found: {raw}"))?;
    if canonical != lexical {
        bail!(
            "path is or goes through a symlink; request the real path instead of {}",
            lexical.display()
        );
    }
    Ok(canonical)
}

/// Rejects paths no grant may ever cover (filesystem root, `$HOME`, credentials, git hooks).
pub(crate) fn check_grantable(path: &Path, access: ScopeAccess) -> anyhow::Result<()> {
    let probe = ScopeGrantSpec {
        grant_id: "probe".into(),
        path: path.to_string_lossy().into_owned(),
        access,
        origin: GrantOrigin::Human,
        task_id: "probe".into(),
        ttl_secs: 1,
        max_uses: None,
    };
    ScopeSet::new().insert(probe.to_grant(Instant::now())?)
}

/// Asks the binding's deciders and, on approval, adds the grant to the requester's scope.
pub async fn run_scope_request(
    broker: &Broker,
    binding: &EscalationBinding,
    args: ScopeRequestArgs,
) -> anyhow::Result<String> {
    let guard: &WorkspaceGuard = binding
        .guard
        .as_ref()
        .context("scope_request needs a workspace")?;
    let path = canonical_target(guard.root(), &args.path)?;
    let shown = path.display().to_string();
    let access = args.access;
    if path.starts_with(guard.root())
        || guard.allow_outside()
        || guard.scope().is_subset(&path, access)
    {
        return Ok(format!(
            "[scope] {shown} is already accessible; no grant needed"
        ));
    }
    check_grantable(&path, access)?;
    // Only a parent grant may widen over the requester's own root; fail before asking anyone.
    if guard.root().starts_with(&path)
        && !binding
            .parent_guard
            .as_ref()
            .is_some_and(|p| p.can_delegate(&path, access))
    {
        bail!("{shown} contains your workspace root and is beyond your parent's scope");
    }
    let request = EscalationRequest::new(
        binding.task_id,
        binding.depth,
        EscalationKind::Scope {
            path_canon: shown.clone(),
            access,
            level: ScopeLevel::L3,
            ttl_secs: args
                .ttl_secs
                .unwrap_or(DEFAULT_TTL_SECS)
                .clamp(1, SCOPE_GRANT_MAX_TTL_SECS),
        },
        &args.reason,
    );
    match broker.escalate(binding, request).await {
        EscalationDecision::Grant { grant: Some(spec) } => {
            guard.scope().insert(spec.to_grant(Instant::now())?)?;
            let mode = match spec.access {
                ScopeAccess::Read => "read",
                ScopeAccess::Write => "write",
            };
            Ok(format!(
                "[scope granted] {mode} access to {shown} for {}s",
                spec.ttl_secs
            ))
        }
        EscalationDecision::Grant { grant: None } => {
            Ok(format!("[scope] no grant is needed for {shown}"))
        }
        EscalationDecision::Deny { reason } => bail!("scope request for {shown} denied: {reason}"),
        EscalationDecision::ForwardUp => bail!("scope request for {shown} was not decided"),
    }
}
