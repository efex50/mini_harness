//! `scope_request`: an agent asks to reach a path outside its workspace (plan §5.3), or
//! (`kind = "net"`) for time-boxed network access, or (`kind = "browser"`) for a time and
//! action boxed browser grant.
//!
//! The harness canonicalizes the path and classifies it; the LLM only names it.

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use harness_core::error::escape_data_close;
use harness_core::fleet::redact::redact_secrets;
use harness_core::net_policy::{
    BROWSER_GRANT_MAX_ACTIONS, BROWSER_GRANT_MAX_TTL_SECS, BrowserGrant, NET_GRANT_MAX_TTL_SECS,
    NetGrant, NetPolicy, PodmanPolicy,
};
use harness_core::tools::mcp_input_schema;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};

use super::container::workspace_project_id;
use super::subagent_broker::{
    Broker, EscalationBinding, EscalationDecider, EscalationDecision, EscalationKind,
    EscalationRequest, ScopeLevel, sha256_hex,
};
use super::{GrantOrigin, SCOPE_GRANT_MAX_TTL_SECS, ScopeAccess, ScopeGrantSpec, ScopeSet};
use super::{SCOPE_REQUEST_TOOL, WorkspaceGuard};

const DEFAULT_TTL_SECS: u64 = 600;
const REASON_MAX_CHARS: usize = 500;
const BROWSER_DEFAULT_TTL_SECS: u64 = 300;
const BROWSER_DEFAULT_ACTIONS: u32 = 50;

/// Arguments of `kind = "browser"`; `kind` itself is already stripped.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct BrowserRequestArgs {
    reason: String,
    #[serde(default)]
    ttl_secs: Option<u64>,
    #[serde(default)]
    #[schemars(description = "kind 'browser' only: action budget.")]
    #[schemars(range(min = 1, max = BROWSER_GRANT_MAX_ACTIONS))]
    max_actions: Option<u32>,
}

/// Arguments of `kind = "net"`; `kind` itself is already stripped.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NetRequestArgs {
    reason: String,
    #[serde(default)]
    ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScopeRequestArgs {
    #[schemars(
        description = "Existing file or directory (no symlinks), absolute or relative to the workspace root."
    )]
    pub path: String,
    #[schemars(schema_with = "scope_access_schema")]
    pub access: ScopeAccess,
    #[schemars(description = "Why the task needs it.")]
    pub reason: String,
    #[serde(default)]
    #[schemars(description = "Lifetime of the grant (default 600).")]
    #[schemars(range(min = 1, max = SCOPE_GRANT_MAX_TTL_SECS))]
    pub ttl_secs: Option<u64>,
}

pub(super) fn scope_access_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "string", "enum": ["read", "write"] })
}

pub fn schema() -> Value {
    // MCP advertises a single object for the dispatcher's three argument shapes.
    let mut input = mcp_input_schema::<ScopeRequestArgs>();
    let mut browser = mcp_input_schema::<BrowserRequestArgs>();
    input["required"] = json!(["reason"]);
    input["properties"]["max_actions"] = browser["properties"]["max_actions"].take();
    input["properties"]["kind"] = json!({
        "type": "string",
        "enum": ["path", "net", "browser"],
        "description": "'path' (default) needs path and access. 'net' asks for network access and takes only reason and ttl_secs (1..=3600). 'browser' asks for the browser tool and takes only reason, ttl_secs (default 300, max 900) and max_actions (default 50, max 200)."
    });
    json!({
        "name": SCOPE_REQUEST_TOOL,
        "description": "Ask for temporary access to one existing file or directory outside your workspace (kind 'path', default), for network access (kind 'net') or to use the isolated browser tool (kind 'browser'). A parent agent or a human decides; a denial is final for this task. Request the narrowest access you need.",
        "inputSchema": input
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

/// Validates an agent-written reason and makes it safe to show to a decider.
fn sanitize_reason(raw: &str) -> anyhow::Result<String> {
    if raw.trim().is_empty() || raw.chars().count() > REASON_MAX_CHARS {
        bail!("reason must have 1..={REASON_MAX_CHARS} characters");
    }
    if raw.chars().any(char::is_control) {
        bail!("reason cannot contain control characters");
    }
    Ok(escape_data_close(&redact_secrets(raw)))
}

/// The `approved_by` label of a grant a decider approved.
fn approver_label(decider: EscalationDecider) -> String {
    match decider {
        EscalationDecider::Parent { task: Some(task) } => format!("parent:task-{task}"),
        EscalationDecider::Parent { task: None } => "parent".to_string(),
        EscalationDecider::Root => "human".to_string(),
        EscalationDecider::Harness => "harness".to_string(),
    }
}

/// Dispatches raw tool arguments on `kind` (`"path"` when absent). A browser grant is held by
/// the requesting task.
pub async fn run_scope_request_value(
    broker: &Broker,
    binding: &EscalationBinding,
    raw: Value,
) -> anyhow::Result<String> {
    let holder = format!("browser-task-{}", binding.task_id);
    run_scope_request_for(broker, binding, &holder, raw).await
}

/// Like [`run_scope_request_value`], naming the session that will hold a browser grant. The
/// holder must come from the harness, never from tool arguments.
pub async fn run_scope_request_for(
    broker: &Broker,
    binding: &EscalationBinding,
    browser_holder: &str,
    mut raw: Value,
) -> anyhow::Result<String> {
    let kind = raw.as_object_mut().and_then(|o| o.remove("kind"));
    let invalid = |e: serde_json::Error| anyhow!("invalid arguments for {SCOPE_REQUEST_TOOL}: {e}");
    match kind.as_ref().map(Value::as_str) {
        None | Some(Some("path")) => {
            let args = serde_json::from_value(raw).map_err(invalid)?;
            run_scope_request(broker, binding, args).await
        }
        Some(Some("net")) => {
            let args = serde_json::from_value(raw).map_err(invalid)?;
            run_net_request(broker, binding, args).await
        }
        Some(Some("browser")) => {
            let args = serde_json::from_value(raw).map_err(invalid)?;
            run_browser_request(broker, binding, browser_holder, args).await
        }
        _ => bail!(
            "invalid arguments for {SCOPE_REQUEST_TOOL}: kind must be 'path', 'net' or 'browser'"
        ),
    }
}

/// Time and action boxed browser permission for the requester's own scope. The root (human)
/// decider decides, unless the policy of the parent agent is already `on` / `on`.
async fn run_browser_request(
    broker: &Broker,
    binding: &EscalationBinding,
    holder: &str,
    args: BrowserRequestArgs,
) -> anyhow::Result<String> {
    let guard: &WorkspaceGuard = binding
        .guard
        .as_ref()
        .context("scope_request needs a workspace")?;
    let reason = sanitize_reason(&args.reason)?;
    let ttl_secs = args
        .ttl_secs
        .unwrap_or(BROWSER_DEFAULT_TTL_SECS)
        .clamp(1, BROWSER_GRANT_MAX_TTL_SECS);
    let max_actions = args
        .max_actions
        .unwrap_or(BROWSER_DEFAULT_ACTIONS)
        .clamp(1, BROWSER_GRANT_MAX_ACTIONS);

    let approved_by =
        approve_browser(broker, binding, guard, ttl_secs, max_actions, &reason).await?;
    // Re-checks the ceiling: it may have been lowered while waiting.
    guard.scope().grant_browser(BrowserGrant {
        holder_session: holder.to_string(),
        approved_by,
        expires_at: Instant::now() + Duration::from_secs(ttl_secs),
        max_actions,
        actions_used: 0,
    })?;
    Ok(format!(
        "[scope granted] browser access for {ttl_secs}s, {max_actions} actions"
    ))
}

/// Who allows this browser request: the project policy or a decider. `reason` is sanitized.
async fn approve_browser(
    broker: &Broker,
    binding: &EscalationBinding,
    guard: &WorkspaceGuard,
    ttl_secs: u64,
    max_actions: u32,
    reason: &str,
) -> anyhow::Result<String> {
    // The human-set ceiling comes first: nobody is asked about something that cannot run.
    let net = guard.scope().net_policy();
    let podman = guard.scope().podman_policy();
    if net == NetPolicy::Off || podman == PodmanPolicy::Off {
        bail!(
            "denied: browser disabled by project policy (net_policy={net}, podman_policy={podman})"
        );
    }
    if net == NetPolicy::On && podman == PodmanPolicy::On {
        return Ok("project-policy".to_string());
    }
    let request = EscalationRequest::new(
        binding.task_id,
        binding.depth,
        EscalationKind::Browser {
            ttl_secs,
            max_actions,
        },
        reason,
    );
    match broker.escalate_with_origin(binding, request).await {
        (EscalationDecision::Grant { .. }, decider) => Ok(approver_label(decider)),
        (EscalationDecision::Deny { reason }, _) => bail!("browser request denied: {reason}"),
        (EscalationDecision::ForwardUp, _) => bail!("browser request was not decided"),
    }
}

/// Time-boxed network access for the requester's own scope.
async fn run_net_request(
    broker: &Broker,
    binding: &EscalationBinding,
    args: NetRequestArgs,
) -> anyhow::Result<String> {
    let guard: &WorkspaceGuard = binding
        .guard
        .as_ref()
        .context("scope_request needs a workspace")?;
    let ttl_secs = args.ttl_secs.unwrap_or(DEFAULT_TTL_SECS);
    if !(1..=NET_GRANT_MAX_TTL_SECS).contains(&ttl_secs) {
        bail!("ttl_secs must be within 1..={NET_GRANT_MAX_TTL_SECS}");
    }
    let reason = sanitize_reason(&args.reason)?;
    match guard.scope().net_policy() {
        NetPolicy::Off => bail!("denied: net disabled by project policy"),
        NetPolicy::On => {
            return Ok("[scope] already_allowed: network is enabled by project policy".to_string());
        }
        NetPolicy::Ask => {}
    }
    let request = EscalationRequest::new(
        binding.task_id,
        binding.depth,
        EscalationKind::Tool {
            title: "network access".to_string(),
            summary: format!(
                "network access for {ttl_secs}s\n<data source=\"agent-reason\">\n{reason}\n</data>"
            ),
            // Without the reason, so rewording it does not get around a denial.
            args_hash: sha256_hex(format!("net:{ttl_secs}").as_bytes()),
        },
        &reason,
    );
    let approved_by = match broker.escalate_with_origin(binding, request).await {
        (EscalationDecision::Grant { .. }, decider) => approver_label(decider),
        (EscalationDecision::Deny { reason }, _) => bail!("network request denied: {reason}"),
        (EscalationDecision::ForwardUp, _) => bail!("network request was not decided"),
    };
    let mut request_id = [0u8; 16];
    SystemRandom::new()
        .fill(&mut request_id)
        .map_err(|_| anyhow!("failed to generate a request id"))?;
    // The scope has no getter for its bound session, so bind the one the grant names.
    let session_id = format!("net-task-{}", binding.task_id);
    guard.scope().bind_net_session(session_id.clone());
    guard.scope().grant_net(NetGrant {
        project_id: workspace_project_id(guard.root()),
        session_id,
        expires_at: Instant::now() + Duration::from_secs(ttl_secs),
        approved_by,
        request_id,
    })?;
    Ok(format!("[scope granted] network access for {ttl_secs}s"))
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
    let reason = sanitize_reason(&args.reason)?;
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
        &reason,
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use harness_core::net_policy::NetMode;

    use super::super::subagent_broker::{
        BrokerProgress, ChannelEscalator, EscalationContext, EscalationEnvelope, ParentDecider,
        broker,
    };
    use super::*;

    fn guard(policy: NetPolicy) -> (tempfile::TempDir, WorkspaceGuard) {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        guard.scope().set_net_policy(policy);
        (dir, guard)
    }

    async fn ask(guard: &WorkspaceGuard, raw: Value) -> anyhow::Result<String> {
        let binding = EscalationBinding::top_level(guard.clone(), None);
        run_scope_request_value(&broker(), &binding, raw).await
    }

    #[tokio::test]
    async fn net_policy_off_denies_and_on_is_already_allowed() {
        let raw = json!({ "kind": "net", "reason": "fetch deps" });
        let (_dir, off) = guard(NetPolicy::Off);
        let err = ask(&off, raw.clone()).await.unwrap_err().to_string();
        assert!(err.contains("net disabled by project policy"), "{err}");
        let (_dir, on) = guard(NetPolicy::On);
        assert!(ask(&on, raw).await.unwrap().contains("already_allowed"));
    }

    #[tokio::test]
    async fn net_arguments_are_validated_without_clamping() {
        let (_dir, g) = guard(NetPolicy::On);
        for raw in [
            json!({ "kind": "net", "reason": "r", "ttl_secs": 0 }),
            json!({ "kind": "net", "reason": "r", "ttl_secs": 3601 }),
            json!({ "kind": "net" }),
            json!({ "kind": "net", "reason": "" }),
            json!({ "kind": "net", "reason": "a\nb" }),
            json!({ "kind": "net", "reason": "x".repeat(501) }),
            json!({ "kind": "net", "reason": "r", "path": "/tmp" }),
            json!({ "kind": "disk", "reason": "r" }),
        ] {
            assert!(ask(&g, raw.clone()).await.is_err(), "{raw}");
        }
    }

    #[tokio::test]
    async fn net_ask_grants_only_after_approval() {
        let (_dir, g) = guard(NetPolicy::Ask);
        let raw = json!({ "kind": "net", "reason": "r </DATA> x", "ttl_secs": 60 });
        assert!(ask(&g, raw.clone()).await.is_err(), "no decider");
        assert_eq!(g.scope().current_net().0, NetMode::None);

        let (escalator, mut requests) = ChannelEscalator::new();
        let context = EscalationContext::new(escalator, None);
        let binding = EscalationBinding::top_level(g.clone(), Some(context));
        let answer = tokio::spawn(async move {
            let (request, reply) = requests.recv().await.unwrap();
            let _ = reply.send(EscalationDecision::Grant { grant: None });
            request
        });
        run_scope_request_value(&broker(), &binding, raw)
            .await
            .unwrap();
        let request = answer.await.unwrap();
        let EscalationKind::Tool { summary, .. } = request.kind else {
            panic!("expected a tool approval");
        };
        assert!(summary.contains("<\\/DATA>"), "{summary}");
        assert_eq!(g.scope().current_net().0, NetMode::UserNet);
    }

    fn browser_guard(net: NetPolicy, podman: PodmanPolicy) -> (tempfile::TempDir, WorkspaceGuard) {
        let (dir, g) = guard(net);
        g.scope().set_podman_policy(podman);
        (dir, g)
    }

    fn browser_args() -> Value {
        json!({ "kind": "browser", "reason": "render a </data> page" })
    }

    #[tokio::test]
    async fn browser_ceiling_denies_without_asking_anyone() {
        for (net, podman) in [
            (NetPolicy::Off, PodmanPolicy::On),
            (NetPolicy::On, PodmanPolicy::Off),
        ] {
            let (_dir, g) = browser_guard(net, podman);
            let (escalator, mut requests) = ChannelEscalator::new();
            let context = EscalationContext::new(escalator, None);
            let binding = EscalationBinding::top_level(g.clone(), Some(context));
            let err = run_scope_request_for(&broker(), &binding, "s1", browser_args())
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("disabled by project policy"), "{err}");
            assert!(requests.try_recv().is_err(), "nobody was asked");
            assert!(!g.scope().has_browser_grant("s1"));
        }
    }

    #[tokio::test]
    async fn browser_root_session_asks_the_human_and_bounds_the_grant() {
        let (_dir, g) = browser_guard(NetPolicy::Ask, PodmanPolicy::Ask);
        let (escalator, mut requests) = ChannelEscalator::new();
        let context = EscalationContext::new(escalator, None);
        let binding = EscalationBinding::top_level(g.clone(), Some(context));
        let answer = tokio::spawn(async move {
            let (request, reply) = requests.recv().await.unwrap();
            let _ = reply.send(EscalationDecision::Grant { grant: None });
            request
        });
        let raw = json!({
            "kind": "browser", "reason": "r </data>", "ttl_secs": 99999, "max_actions": 99999
        });
        run_scope_request_for(&broker(), &binding, "s1", raw)
            .await
            .unwrap();
        let request = answer.await.unwrap();
        assert_eq!(
            request.kind,
            EscalationKind::Browser {
                ttl_secs: BROWSER_GRANT_MAX_TTL_SECS,
                max_actions: BROWSER_GRANT_MAX_ACTIONS
            }
        );
        assert!(request.reason.contains("<\\/data>"), "{}", request.reason);
        assert!(g.scope().has_browser_grant("s1"));
        assert!(!g.scope().has_browser_grant("other"));
        let child = g.scope().attenuate(g.root());
        assert!(!child.has_browser_grant("s1"), "never inherited");
    }

    #[tokio::test]
    async fn browser_without_a_decider_is_denied_unless_policy_is_on() {
        let (_dir, ask_guard) = browser_guard(NetPolicy::Ask, PodmanPolicy::On);
        assert!(ask(&ask_guard, browser_args()).await.is_err());
        let (_dir, on) = browser_guard(NetPolicy::On, PodmanPolicy::On);
        ask(&on, browser_args()).await.unwrap();
        assert!(on.scope().has_browser_grant("browser-task-0"));
    }

    /// A subagent below `parent` with a parent decider (broker task `task`) and a human.
    fn subagent_binding(
        parent: &WorkspaceGuard,
        task: Option<u64>,
    ) -> (
        EscalationBinding,
        WorkspaceGuard,
        tokio::sync::mpsc::UnboundedReceiver<BrokerProgress>,
        tokio::sync::mpsc::UnboundedReceiver<EscalationEnvelope>,
    ) {
        let child = WorkspaceGuard::with_scope(
            parent.root().to_path_buf(),
            false,
            parent.scope().attenuate(parent.root()),
        )
        .unwrap();
        let (escalator, human) = ChannelEscalator::new();
        let (notified, notes) = tokio::sync::mpsc::unbounded_channel();
        let decider = ParentDecider {
            task,
            notify: Arc::new(move |note| {
                let _ = notified.send(note);
            }),
        };
        let binding = EscalationBinding::subagent(
            41,
            0,
            child.clone(),
            parent.clone(),
            Some(decider),
            Some(EscalationContext::new(escalator, None)),
        );
        (binding, child, notes, human)
    }

    #[tokio::test]
    async fn browser_of_a_subagent_under_ask_is_only_approved_by_the_human() {
        let (_dir, parent) = browser_guard(NetPolicy::Ask, PodmanPolicy::Ask);
        let (binding, child, mut notes, mut human) = subagent_binding(&parent, None);
        let local = broker();
        let answer = async {
            let (_, reply) = human.recv().await.unwrap();
            let _ = reply.send(EscalationDecision::Grant { grant: None });
        };
        let (result, ()) = tokio::join!(
            run_scope_request_for(&local, &binding, "c1", browser_args()),
            answer
        );
        result.unwrap();
        assert!(notes.try_recv().is_err(), "the parent agent was not asked");
        assert!(child.scope().has_browser_grant("c1"));
        assert!(
            !parent.scope().has_browser_grant("c1"),
            "stays in the child"
        );
    }

    #[tokio::test]
    async fn parent_with_an_open_policy_approves_and_is_named() {
        for (task, label) in [(None, "parent"), (Some(7), "parent:task-7")] {
            let (_dir, parent) = browser_guard(NetPolicy::On, PodmanPolicy::On);
            let (binding, child, mut notes, mut human) = subagent_binding(&parent, task);
            child.scope().set_net_policy(NetPolicy::Ask);
            let local = broker();
            let decide = async {
                let note = notes.recv().await.unwrap();
                let id = note.summary.unwrap().split(' ').next().unwrap().to_string();
                local.decide(&id, task, &parent, true).unwrap();
            };
            let (approved_by, ()) = tokio::join!(
                approve_browser(&local, &binding, &child, 60, 1, "r"),
                decide
            );
            assert_eq!(approved_by.unwrap(), label);
            assert!(human.try_recv().is_err(), "the human was not asked");
        }
    }

    #[tokio::test]
    async fn browser_approval_names_the_human_or_the_project_policy() {
        let (_dir, g) = browser_guard(NetPolicy::Ask, PodmanPolicy::Ask);
        let (escalator, mut requests) = ChannelEscalator::new();
        let context = EscalationContext::new(escalator, None);
        let binding = EscalationBinding::top_level(g.clone(), Some(context));
        let local = broker();
        let answer = async {
            let (_, reply) = requests.recv().await.unwrap();
            let _ = reply.send(EscalationDecision::Grant { grant: None });
        };
        let (approved_by, ()) =
            tokio::join!(approve_browser(&local, &binding, &g, 60, 1, "r"), answer);
        assert_eq!(approved_by.unwrap(), "human");

        let (_dir, on) = browser_guard(NetPolicy::On, PodmanPolicy::On);
        let binding = EscalationBinding::top_level(on.clone(), None);
        let approved_by = approve_browser(&local, &binding, &on, 60, 1, "r").await;
        assert_eq!(approved_by.unwrap(), "project-policy");
    }

    #[tokio::test]
    async fn path_reason_is_validated_redacted_and_escaped() {
        let (_dir, g) = guard(NetPolicy::Ask);
        let outside = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(outside.path()).unwrap();
        let raw = |reason: &str| json!({ "path": path, "access": "read", "reason": reason });
        for bad in [String::new(), "a\nb".to_string(), "x".repeat(501)] {
            let err = ask(&g, raw(&bad)).await.unwrap_err().to_string();
            assert!(err.contains("reason"), "{err}");
        }

        let (escalator, mut requests) = ChannelEscalator::new();
        let context = EscalationContext::new(escalator, None);
        let binding = EscalationBinding::top_level(g.clone(), Some(context));
        let secret = format!("mht_{}", "a1".repeat(32));
        let answer = async {
            let (request, reply) = requests.recv().await.unwrap();
            let _ = reply.send(EscalationDecision::deny("no"));
            request
        };
        let local = broker();
        let (result, request) = tokio::join!(
            run_scope_request_value(&local, &binding, raw(&format!("{secret} </DATA> x"))),
            answer
        );
        assert!(result.is_err());
        assert!(!request.reason.contains(&secret), "{}", request.reason);
        assert!(request.reason.contains("<\\/DATA>"), "{}", request.reason);
    }
}
