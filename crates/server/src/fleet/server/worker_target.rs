//! Server-side target resolution, caller-grant intersection, worker pinning, and
//! single-use bound dispatch records for remote workspace tool execution (S5 Slice B).
//!
//! Constructors of [`AuthorizedWorkerTarget`], [`ProjectBinding`], and [`PreparedWorkerCall`]
//! are private to this module so no caller can forge targets, project confinement, leases,
//! or argument digests without passing through the resolver.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harness_core::fleet::proto::{
    METHOD_TOOL_CALL_V1, METHOD_TOOL_PREFLIGHT_V1, ScopedToolCallParams, Selector,
    constant_time_eq, digest_hex, parse_shell_exit_code, random_hex, random_hex_secure,
    validate_worker_id,
};
use harness_core::fleet::redact::redact_secrets;
use harness_core::lease::LeaseRef;
use harness_core::permission::PermissionMode;
use harness_core::policy::{CAP_FILES_READ, CAP_FILES_WRITE, CAP_SHELL};
use harness_core::tools::{
    Denied, RemoteSpec, WorkerRule, remote_workspace_tool, required_scope_action,
    workspace_tool_descriptor,
};
use ring::digest::{SHA256, digest};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::{FleetState, WorkerHandle, is_denied_message, now_unix_secs};
use crate::admin::auth::AdminPrincipal;
use crate::admin::rbac;
use crate::fleet::audit::AuditActor;
use crate::fleet::task_history::{
    TaskActor, TaskKind, TaskRecord, WorkerTaskResult, summarize_output,
};
use crate::fleet::tokens::{
    AdminLevel, INTERNAL_ADMIN_AGENT_TOKEN_ID, INTERNAL_MAIN_AGENT_TOKEN_ID, Role, TokenScope,
    TokenScopeExt,
};
use crate::projects::{
    EscapePolicy, Project, ProjectPermission, ProjectStatus, valid_project_id, valid_relative_path,
};
use crate::rpc::RpcClient;

/// Default lifetime of a single-use server-side bound dispatch record.
pub const BOUND_DISPATCH_TTL: Duration = Duration::from_secs(60);
const MAX_BOUND_DISPATCHES: usize = 512;
const DEFAULT_TOOL_TIMEOUT_MS: u64 = 30_000;
const MIN_TOOL_TIMEOUT_MS: u64 = 100;
const MAX_TOOL_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_TOOL_PARALLEL: usize = 64;
const MAX_TOOL_PARALLEL: usize = 128;
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(10);

/// Reserved server-only keys rejected from legacy raw argument maps so model arguments can
/// never smuggle server authority or confinement metadata.
const RESERVED_LEGACY_ARG_KEYS: &[&str] = &[
    "exec_id",
    "project_root",
    "lease",
    "dispatch_id",
    "authority",
    "principal",
    "pre_approved",
];

/// Execution target resolved and authorized by this module's resolver.
#[derive(Debug, Clone)]
pub enum ExecutionTarget {
    Worker(AuthorizedWorkerTarget),
}

impl ExecutionTarget {
    pub fn as_worker(&self) -> &AuthorizedWorkerTarget {
        match self {
            Self::Worker(target) => target,
        }
    }
}

/// Trusted project confinement snapshot bound at prepare time and re-verified before send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectBinding {
    project_id: String,
    worker_id: String,
    subdir: String,
    effective_permission: PermissionMode,
    config_digest: String,
}

impl ProjectBinding {
    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    pub fn subdir(&self) -> &str {
        &self.subdir
    }

    pub fn effective_permission(&self) -> PermissionMode {
        self.effective_permission
    }

    pub fn config_digest(&self) -> &str {
        &self.config_digest
    }
}

/// Pinned, authorized worker execution target.
///
/// All fields are private so targets can only be constructed by [`prepare_worker_call`] /
/// [`prepare_admitted_worker_call`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedWorkerTarget {
    worker_id: String,
    conn_id: u64,
    project: Option<ProjectBinding>,
    action: &'static str,
    lease: Option<LeaseRef>,
}

impl AuthorizedWorkerTarget {
    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    pub fn conn_id(&self) -> u64 {
        self.conn_id
    }

    pub fn project(&self) -> Option<&ProjectBinding> {
        self.project.as_ref()
    }

    pub fn action(&self) -> &'static str {
        self.action
    }

    pub fn lease(&self) -> Option<&LeaseRef> {
        self.lease.as_ref()
    }
}

/// Caller-requested target selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetSelector {
    /// Confine execution to a registered, active project's `(worker_id, subdir)`.
    Project(String),
    /// Explicitly target one bare worker by exact validated worker ID (`validate_worker_id`).
    /// Never accepts selector syntax (`*`, `all`, `tag:*`, commas) and requires worker-wide authority.
    Worker(String),
    /// Authorized fleet selector fanout (pins every matched worker and rejects mixed or
    /// subsequently expanded sets). Direct `worker_*` proxies must use `Project` or `Worker`.
    Fanout(String),
}

impl TargetSelector {
    fn history_label(&self) -> String {
        match self {
            Self::Project(id) => format!("project:{id}"),
            Self::Worker(id) => id.clone(),
            Self::Fanout(sel) => sel.clone(),
        }
    }
}

/// Server-trusted caller authority captured outside model arguments.
#[derive(Debug, Clone)]
pub struct InvocationAuthority {
    /// Authenticated human or fleet-controller principal who initiated this turn.
    pub principal: AdminPrincipal,
    /// Optional incoming controller scope preserved from `main/prompt` or a ctl session.
    /// When `principal.token_id` is a managed `Role::Ctl` token, its live `TokenStore` scope
    /// is also loaded and intersected with this scope (narrower always wins).
    pub ctl_scope: Option<TokenScope>,
    /// When set, the caller is confined to this single project ID and cannot target a bare
    /// worker root, another project, or selector fanout.
    pub bound_project_id: Option<String>,
    /// Explicit permission for bare worker-wide (unconfined) calls. Ignored when
    /// `bound_project_id` is `Some(_)`.
    pub allow_worker_wide: bool,
    /// Optional trusted task ID used to resolve an existing Admin-granted lease on the pinned
    /// worker. Never supplied from model arguments; never borrows another task's lease.
    pub lease_task_id: Option<String>,
    /// Optional exact lease ID within `lease_task_id`. Fails closed if missing, revoked,
    /// expired, or mismatched.
    pub lease_id: Option<String>,
    /// Whether this call originates from the server Main Agent (tracks `main_tool_execs` for
    /// worker approvals and binds internal ctl redemption to `INTERNAL_MAIN_AGENT_TOKEN_ID`).
    pub main_origin: bool,
    /// Optional approval receipt attached by the Main Agent approval gate before dispatch.
    pub approval_receipt: Option<String>,
}

impl InvocationAuthority {
    pub fn new(principal: AdminPrincipal) -> Self {
        Self {
            principal,
            ctl_scope: None,
            bound_project_id: None,
            allow_worker_wide: false,
            lease_task_id: None,
            lease_id: None,
            main_origin: true,
            approval_receipt: None,
        }
    }

    pub fn with_ctl_scope(mut self, scope: Option<TokenScope>) -> Self {
        self.ctl_scope = scope;
        self
    }

    pub fn with_bound_project(mut self, project_id: impl Into<String>) -> Self {
        self.bound_project_id = Some(project_id.into());
        self.allow_worker_wide = false;
        self
    }

    pub fn with_allow_worker_wide(mut self, allow: bool) -> Self {
        self.allow_worker_wide = allow;
        self
    }

    pub fn with_lease_task(mut self, task_id: impl Into<String>) -> Self {
        self.lease_task_id = Some(task_id.into());
        self
    }

    pub fn with_lease_id(mut self, lease_id: impl Into<String>) -> Self {
        self.lease_id = Some(lease_id.into());
        self
    }

    pub fn with_main_origin(mut self, main_origin: bool) -> Self {
        self.main_origin = main_origin;
        self
    }

    pub fn with_approval_receipt(mut self, receipt: impl Into<String>) -> Self {
        self.approval_receipt = Some(receipt.into());
        self
    }
}

/// Result of descriptor-first admission for a remote or legacy `fleet/tool` call.
#[derive(Clone, Copy)]
pub enum AdmittedTool {
    /// Migrated descriptor-backed remote workspace tool (`remote_workspace_tool`).
    /// Always routes through `METHOD_TOOL_PREFLIGHT_V1` / `METHOD_TOOL_CALL_V1`.
    Remote(&'static RemoteSpec),
    /// Separately authorized `subagent`, the only non-workspace tool left on the legacy
    /// `harness/tool_call` route until S6 part 2. All five workspace tools (`ls`, `read`, `edit`,
    /// `shell`, `search`) are `Remote`; a migrated `WorkspaceToolDescriptor` never reaches this arm.
    Legacy {
        canonical_name: &'static str,
        action: &'static str,
    },
}

impl fmt::Debug for AdmittedTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Remote(spec) => f
                .debug_struct("AdmittedTool::Remote")
                .field("name", &spec.meta.name)
                .field("proxy_name", &spec.proxy_name)
                .field("rule", &spec.rule)
                .finish(),
            Self::Legacy {
                canonical_name,
                action,
            } => f
                .debug_struct("AdmittedTool::Legacy")
                .field("canonical_name", canonical_name)
                .field("action", action)
                .finish(),
        }
    }
}

impl AdmittedTool {
    pub fn canonical_name(self) -> &'static str {
        match self {
            Self::Remote(spec) => spec.meta.name,
            Self::Legacy { canonical_name, .. } => canonical_name,
        }
    }

    pub fn required_action(self) -> &'static str {
        match self {
            Self::Remote(spec) => required_scope_action(spec.rule),
            Self::Legacy { action, .. } => action,
        }
    }

    pub fn required_admin_level(self) -> AdminLevel {
        match self {
            Self::Remote(spec) => match spec.rule {
                WorkerRule::ReadPath | WorkerRule::Traverse => AdminLevel::Viewer,
                WorkerRule::EditPath | WorkerRule::Shell => AdminLevel::Operator,
            },
            Self::Legacy { canonical_name, .. } => {
                if canonical_name == "subagent" {
                    AdminLevel::Operator
                } else {
                    AdminLevel::Admin
                }
            }
        }
    }

    pub fn required_lease_capability(self) -> Option<&'static str> {
        match self {
            Self::Remote(spec) => Some(match spec.rule {
                WorkerRule::ReadPath | WorkerRule::Traverse => CAP_FILES_READ,
                WorkerRule::EditPath => CAP_FILES_WRITE,
                WorkerRule::Shell => CAP_SHELL,
            }),
            // Every workspace tool is `Remote`; `subagent` carries no workspace lease capability.
            Self::Legacy { .. } => None,
        }
    }

    pub fn is_read_only(self) -> bool {
        match self {
            Self::Remote(spec) => matches!(spec.rule, WorkerRule::ReadPath | WorkerRule::Traverse),
            // Every read-only workspace tool is `Remote`; the remaining legacy `subagent` mutates.
            Self::Legacy { .. } => false,
        }
    }

    pub fn remote_spec(self) -> Option<&'static RemoteSpec> {
        match self {
            Self::Remote(spec) => Some(spec),
            Self::Legacy { .. } => None,
        }
    }
}

/// Descriptor-first admission for `fleet/tool` and nested Main `fleet(action="tool")` calls.
///
/// - Remote-eligible migrated workspace tools resolve to [`AdmittedTool::Remote`] (accepting
///   the canonical inner name, registered aliases, or the `worker_`-prefixed proxy name).
/// - Migrated workspace descriptors that opted out of remote execution are denied and NEVER
///   fall back to legacy handling.
/// - All five workspace tools (`ls`, `read`, `edit`, `shell`, `search`) are descriptor-backed
///   `Remote` tools; only `subagent` keeps its explicit legacy route until S6 part 2.
/// - Recursive `fleet` and unknown tools are always rejected, even for unrestricted scopes.
pub fn admit_ctl_tool(raw_name: &str) -> Result<AdmittedTool, Denied> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return Err(Denied::new("missing tool name"));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "fleet" {
        return Err(Denied::new("recursive `fleet` tool invocation is denied"));
    }
    if let Some(spec) = remote_workspace_tool(&lower) {
        return Ok(AdmittedTool::Remote(spec));
    }
    let inner_candidate = lower.strip_prefix("worker_").unwrap_or(&lower);
    if workspace_tool_descriptor(&lower).is_some()
        || workspace_tool_descriptor(inner_candidate).is_some()
    {
        return Err(Denied::new(format!(
            "workspace tool `{trimmed}` is not permitted for remote execution"
        )));
    }
    match lower.as_str() {
        "subagent" => Ok(AdmittedTool::Legacy {
            canonical_name: "subagent",
            action: "subagent",
        }),
        _ => Err(Denied::new(format!(
            "unknown or unauthorized fleet tool `{trimmed}`"
        ))),
    }
}

/// Validated, authorized, worker-pinned remote call ready for preflight and dispatch.
///
/// Constructors are private to this module.
#[derive(Clone)]
pub struct PreparedWorkerCall {
    admitted: AdmittedTool,
    arguments: Value,
    args_digest: String,
    selector: TargetSelector,
    targets: Vec<ExecutionTarget>,
    authority: InvocationAuthority,
    timeout_ms: u64,
    parallel: usize,
}

impl fmt::Debug for PreparedWorkerCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedWorkerCall")
            .field("admitted", &self.admitted)
            .field("args_digest", &self.args_digest)
            .field("selector", &self.selector)
            .field("targets", &self.targets)
            .field("principal", &self.authority.principal)
            .field("timeout_ms", &self.timeout_ms)
            .field("parallel", &self.parallel)
            .finish()
    }
}

impl PreparedWorkerCall {
    pub fn admitted(&self) -> AdmittedTool {
        self.admitted
    }

    pub fn spec(&self) -> Option<&'static RemoteSpec> {
        self.admitted.remote_spec()
    }

    pub fn tool_name(&self) -> &'static str {
        self.admitted.canonical_name()
    }

    pub fn required_action(&self) -> &'static str {
        self.admitted.required_action()
    }

    pub fn required_admin_level(&self) -> AdminLevel {
        self.admitted.required_admin_level()
    }

    pub fn arguments(&self) -> &Value {
        &self.arguments
    }

    pub fn args_digest(&self) -> &str {
        &self.args_digest
    }

    pub fn selector(&self) -> &TargetSelector {
        &self.selector
    }

    pub fn targets(&self) -> &[ExecutionTarget] {
        &self.targets
    }

    pub fn authority(&self) -> &InvocationAuthority {
        &self.authority
    }

    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms
    }

    pub fn parallel(&self) -> usize {
        self.parallel
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms.clamp(MIN_TOOL_TIMEOUT_MS, MAX_TOOL_TIMEOUT_MS);
        self
    }

    pub fn with_parallel(mut self, parallel: usize) -> Self {
        self.parallel = parallel.clamp(1, MAX_TOOL_PARALLEL);
        self
    }

    /// Attaches a server-generated approval receipt after the approval gate resolves.
    pub fn attach_approval_receipt(&mut self, receipt: impl Into<String>) {
        self.authority.approval_receipt = Some(receipt.into());
    }
}

/// Outcome from a single pinned worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerTargetOutcome {
    pub worker_id: String,
    /// `"ok"`, `"failed"`, `"denied"`, `"busy"`, `"timeout"`, `"offline"`.
    pub status: &'static str,
    pub output: String,
    pub is_error: bool,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
}

/// Aggregated outcome of [`dispatch_worker_call`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerCallOutcome {
    pub tool: &'static str,
    pub results: Vec<WorkerTargetOutcome>,
    /// Redacted single-worker output or multi-worker report with summary line.
    pub report: String,
    /// `true` whenever any target returned `is_error`, non-zero exit code, or non-`"ok"` status.
    pub any_failed: bool,
}

// ---------------------------------------------------------------------------
// Canonical digests & sanitization helpers
// ---------------------------------------------------------------------------

fn canonicalize_json(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize_json(v));
            }
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

pub(crate) fn canonical_args_digest(val: &Value) -> String {
    let canonical = canonicalize_json(val);
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    digest_hex(&digest(&SHA256, &bytes))
}

pub(super) fn redact_json_value(val: &Value) -> Value {
    match val {
        Value::String(s) => Value::String(redact_secrets(s)),
        Value::Array(arr) => Value::Array(arr.iter().map(redact_json_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), redact_json_value(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[derive(Serialize)]
struct ProjectDigestInput<'a> {
    id: &'a str,
    worker_id: &'a str,
    subdir: &'a str,
    status: ProjectStatus,
    permission: &'a ProjectPermission,
    effective_permission: PermissionMode,
    escape: &'a EscapePolicy,
}

fn resolve_project_effective_permission(
    state: &FleetState,
    project: &Project,
    now: u64,
) -> PermissionMode {
    state
        .projects
        .effective_task_policies(&project.id, now)
        .map(|(perm, ..)| perm)
        .unwrap_or_else(|| project.permission.effective(now))
}

fn project_config_digest(project: &Project, effective_permission: PermissionMode) -> String {
    let input = ProjectDigestInput {
        id: &project.id,
        worker_id: &project.worker_id,
        subdir: &project.subdir,
        status: project.status,
        permission: &project.permission,
        effective_permission,
        escape: &project.escape,
    };
    let bytes = serde_json::to_vec(&input).unwrap_or_default();
    digest_hex(&digest(&SHA256, &bytes))
}

fn principal_subjects(principal: &AdminPrincipal) -> Vec<String> {
    vec![
        format!("user:{}", principal.token_name),
        format!("token:{}", principal.token_id),
        format!("token:{}", principal.token_name),
    ]
}

// ---------------------------------------------------------------------------
// Live caller-grant & worker checks (shared between prepare and pre-send recheck)
// ---------------------------------------------------------------------------

struct VerifiedCaller {
    effective_level: AdminLevel,
    live_ctl_scope: Option<TokenScope>,
}

fn verify_caller_authority(
    state: &FleetState,
    authority: &InvocationAuthority,
    admitted: AdmittedTool,
    now: u64,
) -> Result<VerifiedCaller, Denied> {
    let live_grant = state
        .tokens
        .verify_principal_token_at(&authority.principal.token_id, now)
        .map_err(|reason| Denied::new(format!("caller authorization rejected: {reason}")))?;

    let (effective_level, live_ctl_scope) = match live_grant {
        Some(grant) => match grant.role {
            Role::Admin => {
                let Some(live_level) = grant.admin_level else {
                    return Err(Denied::new("admin token is missing an admin_level"));
                };
                (authority.principal.level.min(live_level), None)
            }
            Role::Ctl => (
                authority.principal.level.min(AdminLevel::Operator),
                grant.scope,
            ),
            Role::Worker | Role::Client => {
                return Err(Denied::new(format!(
                    "token role `{}` cannot invoke worker tools",
                    grant.role
                )));
            }
        },
        None => {
            let level = match authority.principal.token_id.as_str() {
                "cli:ctl" | "cli:legacy" | "open:ctl" => {
                    authority.principal.level.min(AdminLevel::Operator)
                }
                _ => authority.principal.level,
            };
            (level, None)
        }
    };

    let required_level = admitted.required_admin_level();
    if effective_level < required_level {
        return Err(Denied::new(format!(
            "caller level `{effective_level}` is below required `{required_level}` for `{}`",
            admitted.canonical_name()
        )));
    }

    let canonical_name = admitted.canonical_name();
    let required_action = admitted.required_action();
    for scope in [authority.ctl_scope.as_ref(), live_ctl_scope.as_ref()]
        .into_iter()
        .flatten()
    {
        if !scope.allows_tool(canonical_name) {
            return Err(Denied::new(format!(
                "token scope does not permit tool `{canonical_name}`"
            )));
        }
        if !scope.allows_action(required_action) {
            return Err(Denied::new(format!(
                "token scope does not permit tool `{canonical_name}` (requires action `{required_action}`)"
            )));
        }
    }

    Ok(VerifiedCaller {
        effective_level,
        live_ctl_scope,
    })
}

fn check_worker_authorization(
    state: &FleetState,
    authority: &InvocationAuthority,
    caller: &VerifiedCaller,
    admitted: AdmittedTool,
    worker: &WorkerHandle,
    project: Option<&ProjectBinding>,
) -> Result<(), Denied> {
    if worker.is_draining() {
        return Err(Denied::new(format!(
            "worker `{}` is draining",
            worker.info.id
        )));
    }

    let eff_info = worker.eff_info();
    for scope in [authority.ctl_scope.as_ref(), caller.live_ctl_scope.as_ref()]
        .into_iter()
        .flatten()
    {
        if !scope.allows_worker(&eff_info) {
            return Err(Denied::new(format!(
                "token scope does not cover worker `{}`",
                worker.info.id
            )));
        }
    }

    // R10 group bindings: strictly use server-owned admin tags (`extra_tags`), NEVER
    // worker self-reported hello tags.
    let bindings = state.rmm.groups.list();
    if !bindings.is_empty() {
        let subjects = principal_subjects(&authority.principal);
        if rbac::bindings_for(&bindings, &subjects).next().is_some() {
            let Some(rec) = state.inventory.get(&worker.info.id) else {
                return Err(Denied::new(format!(
                    "worker `{}` is outside caller group scope",
                    worker.info.id
                )));
            };
            let required_level = admitted.required_admin_level();
            let bound_level = rbac::scope_role(&bindings, &subjects, &rec.extra_tags)
                .map(|r| r.min(caller.effective_level));
            if !bound_level.is_some_and(|lvl| lvl >= required_level) {
                return Err(Denied::new(format!(
                    "worker `{}` is outside caller group scope",
                    worker.info.id
                )));
            }
        }
    }

    let caps = worker.caps();
    let canonical_name = admitted.canonical_name();
    if !caps.tools.iter().any(|t| t == canonical_name) {
        return Err(Denied::new(format!(
            "worker `{}` does not advertise tool `{canonical_name}`",
            worker.info.id
        )));
    }

    if (admitted.remote_spec().is_some() || project.is_some()) && !caps.scoped_tool_call {
        return Err(Denied::new(format!(
            "worker `{}` does not support scoped tool calls (`{METHOD_TOOL_CALL_V1}`)",
            worker.info.id
        )));
    }

    Ok(())
}

fn resolve_project_binding(
    state: &FleetState,
    project_id: &str,
    admitted: AdmittedTool,
    now: u64,
) -> Result<ProjectBinding, Denied> {
    if !valid_project_id(project_id) {
        return Err(Denied::new(format!("invalid project_id `{project_id}`")));
    }
    let project = state
        .projects
        .get(project_id)
        .ok_or_else(|| Denied::new(format!("unknown project `{project_id}`")))?;
    if project.status != ProjectStatus::Active {
        return Err(Denied::new(format!("project `{project_id}` is not active")));
    }
    if !valid_relative_path(&project.subdir) {
        return Err(Denied::new(format!(
            "project `{project_id}` has an invalid relative subdir"
        )));
    }
    validate_worker_id(&project.worker_id)
        .map_err(|e| Denied::new(format!("project `{project_id}` has invalid worker_id: {e}")))?;

    let effective_permission = resolve_project_effective_permission(state, &project, now);
    if effective_permission == PermissionMode::Plan && !admitted.is_read_only() {
        return Err(Denied::new(format!(
            "project `{project_id}` is in plan mode; `{}` is denied",
            admitted.canonical_name()
        )));
    }

    let config_digest = project_config_digest(&project, effective_permission);
    Ok(ProjectBinding {
        project_id: project.id,
        worker_id: project.worker_id,
        subdir: project.subdir,
        effective_permission,
        config_digest,
    })
}

pub(super) fn validate_and_normalize_args(
    admitted: AdmittedTool,
    raw_args: Value,
) -> Result<Value, Denied> {
    match admitted {
        AdmittedTool::Remote(spec) => (spec.validate)(raw_args),
        AdmittedTool::Legacy { canonical_name, .. } => {
            let Some(obj) = raw_args.as_object() else {
                return Err(Denied::new(format!(
                    "invalid arguments for `{canonical_name}`: expected a JSON object"
                )));
            };
            for key in RESERVED_LEGACY_ARG_KEYS {
                if obj.contains_key(*key) {
                    return Err(Denied::new(format!(
                        "argument `{key}` is server-reserved and cannot be supplied by caller"
                    )));
                }
            }
            Ok(raw_args)
        }
    }
}

// ---------------------------------------------------------------------------
// Public Server-Internal Preparation, Recheck, Preflight & Dispatch API
// ---------------------------------------------------------------------------

/// Resolves, validates, authorizes, and pins a remote workspace tool call (`RemoteSpec`).
///
/// Consumed by Slice C's Main Agent workspace proxies (`worker_read`, etc.) and nested
/// descriptor-backed `fleet(action="tool")` invocations.
pub fn prepare_worker_call(
    state: &FleetState,
    authority: &InvocationAuthority,
    spec: &'static RemoteSpec,
    target_selector: TargetSelector,
    args: Value,
) -> Result<PreparedWorkerCall, Denied> {
    // Re-verify the spec is registered as a remote workspace tool (fail closed if forged).
    let Some(registered) = remote_workspace_tool(spec.meta.name) else {
        return Err(Denied::new(format!(
            "workspace tool `{}` is not eligible for remote execution",
            spec.meta.name
        )));
    };
    if registered.meta.id != spec.meta.id || registered.proxy_name != spec.proxy_name {
        return Err(Denied::new(format!(
            "workspace tool spec mismatch for `{}`",
            spec.meta.name
        )));
    }
    prepare_inner(
        state,
        authority,
        AdmittedTool::Remote(registered),
        target_selector,
        args,
    )
}

/// Shared descriptor-first admission + preparation entry point for nested `fleet(action="tool")`
/// invocations (both remote workspace descriptors and explicit pre-S6 legacy tools).
pub fn prepare_admitted_worker_call(
    state: &FleetState,
    authority: &InvocationAuthority,
    tool_name: &str,
    target_selector: TargetSelector,
    args: Value,
) -> Result<PreparedWorkerCall, Denied> {
    let admitted = admit_ctl_tool(tool_name)?;
    prepare_inner(state, authority, admitted, target_selector, args)
}

fn prepare_inner(
    state: &FleetState,
    authority: &InvocationAuthority,
    admitted: AdmittedTool,
    target_selector: TargetSelector,
    raw_args: Value,
) -> Result<PreparedWorkerCall, Denied> {
    let now = now_unix_secs();

    // 1. Validate & normalize arguments first.
    let arguments = validate_and_normalize_args(admitted, raw_args)?;
    let args_digest = canonical_args_digest(&arguments);

    // 2. Verify live caller provenance, admin level, and ctl token scope (tool + action).
    let caller = verify_caller_authority(state, authority, admitted, now)?;

    // 3. Enforce project-bound authority & bare worker-wide rules.
    if let Some(ref bound_pid) = authority.bound_project_id {
        match &target_selector {
            TargetSelector::Project(pid) if pid == bound_pid => {}
            TargetSelector::Project(pid) => {
                return Err(Denied::new(format!(
                    "project-bound authority for `{bound_pid}` cannot target project `{pid}`"
                )));
            }
            TargetSelector::Worker(_) | TargetSelector::Fanout(_) => {
                return Err(Denied::new(
                    "project-bound authority cannot select a worker root",
                ));
            }
        }
    }

    // 4. Resolve trusted target(s) and pin live worker handle(s).
    let (project_binding, handles): (Option<ProjectBinding>, Vec<Arc<WorkerHandle>>) =
        match &target_selector {
            TargetSelector::Project(project_id) => {
                if admitted.remote_spec().is_none() {
                    return Err(Denied::new(format!(
                        "legacy tool `{}` cannot execute with project confinement",
                        admitted.canonical_name()
                    )));
                }
                let binding = resolve_project_binding(state, project_id, admitted, now)?;
                let sel = Selector::parse(&binding.worker_id)
                    .map_err(|e| Denied::new(format!("invalid project worker selector: {e}")))?;
                let matched: Vec<Arc<WorkerHandle>> = state
                    .matching_workers(&sel)
                    .into_iter()
                    .filter(|w| w.info.id == binding.worker_id)
                    .collect();
                if matched.len() != 1 {
                    return Err(Denied::new(format!(
                        "worker `{}` for project `{}` is not online",
                        binding.worker_id, binding.project_id
                    )));
                }
                (Some(binding), matched)
            }
            TargetSelector::Worker(worker_id) => {
                if !authority.allow_worker_wide {
                    return Err(Denied::new(
                        "worker-wide authority is required to target a bare worker",
                    ));
                }
                validate_worker_id(worker_id)
                    .map_err(|e| Denied::new(format!("invalid worker_id: {e}")))?;
                let sel = Selector::parse(worker_id)
                    .map_err(|e| Denied::new(format!("invalid worker_id: {e}")))?;
                let matched: Vec<Arc<WorkerHandle>> = state
                    .matching_workers(&sel)
                    .into_iter()
                    .filter(|w| w.info.id == *worker_id)
                    .collect();
                if matched.len() != 1 {
                    return Err(Denied::new(format!("worker `{worker_id}` is not online")));
                }
                (None, matched)
            }
            TargetSelector::Fanout(raw_sel) => {
                if !authority.allow_worker_wide {
                    return Err(Denied::new(
                        "worker-wide authority is required for selector fanout",
                    ));
                }
                let sel = Selector::parse(raw_sel)
                    .map_err(|e| Denied::new(format!("invalid selector `{raw_sel}`: {e}")))?;
                let matched = state.matching_workers(&sel);
                if matched.is_empty() {
                    return Err(Denied::new(format!(
                        "no connected workers matched `{raw_sel}`"
                    )));
                }
                (None, matched)
            }
        };

    if authority.lease_id.is_some() && authority.lease_task_id.is_none() {
        return Err(Denied::new("lease_id requires a trusted lease_task_id"));
    }

    // 5. Authorize every pinned worker and resolve optional trusted LeaseRef.
    let mut targets = Vec::with_capacity(handles.len());
    for handle in &handles {
        check_worker_authorization(
            state,
            authority,
            &caller,
            admitted,
            handle,
            project_binding.as_ref(),
        )?;

        let lease = if let Some(ref task_id) = authority.lease_task_id {
            let cap = admitted.required_lease_capability().ok_or_else(|| {
                Denied::new(format!(
                    "tool `{}` does not support capability leases",
                    admitted.canonical_name()
                ))
            })?;
            // Admin-granted leases (`routes_workers.rs`) record `principal = "admin:<token_id>"`.
            let lease_principal = format!("admin:{}", authority.principal.token_id);
            state
                .lease_ledger
                .resolve_for_call(
                    &handle.info.id,
                    handle.conn_id,
                    &lease_principal,
                    task_id,
                    authority.lease_id.as_deref(),
                    cap,
                    now,
                )
                .map_err(Denied::new)?
        } else {
            None
        };

        targets.push(ExecutionTarget::Worker(AuthorizedWorkerTarget {
            worker_id: handle.info.id.clone(),
            conn_id: handle.conn_id,
            project: project_binding.clone(),
            action: admitted.required_action(),
            lease,
        }));
    }

    let max_parallel = state.cfg.max_parallel.clamp(1, MAX_TOOL_PARALLEL);
    Ok(PreparedWorkerCall {
        admitted,
        arguments,
        args_digest,
        selector: target_selector,
        targets,
        authority: authority.clone(),
        timeout_ms: DEFAULT_TOOL_TIMEOUT_MS,
        parallel: DEFAULT_TOOL_PARALLEL.min(max_parallel),
    })
}

/// Re-verifies every live invariant of a [`PreparedWorkerCall`] immediately before sending:
/// argument digest, caller provenance & token grants, selector membership stability,
/// pinned worker connection IDs, draining status, live capabilities, project config digest,
/// RMM group bindings, and recorded lease validity.
pub fn recheck_prepared_call(
    state: &FleetState,
    prepared: &PreparedWorkerCall,
) -> Result<Vec<Arc<WorkerHandle>>, Denied> {
    let now = now_unix_secs();

    // 1. Argument digest integrity.
    let live_digest = canonical_args_digest(&prepared.arguments);
    if !constant_time_eq(live_digest.as_bytes(), prepared.args_digest.as_bytes()) {
        return Err(Denied::new("prepared argument digest mismatch"));
    }

    // 2. Re-verify live caller provenance, token status/expiry, level, and ctl scope.
    let caller = verify_caller_authority(state, &prepared.authority, prepared.admitted, now)?;

    if prepared.targets.is_empty() {
        return Err(Denied::new("prepared call has no pinned targets"));
    }

    // 3. For selector fanout, reject any membership expansion, shrinkage, or worker reconnect.
    if let TargetSelector::Fanout(ref raw_sel) = prepared.selector {
        let sel = Selector::parse(raw_sel)
            .map_err(|e| Denied::new(format!("invalid selector `{raw_sel}`: {e}")))?;
        let current = state.matching_workers(&sel);
        let current_pins: Vec<(&str, u64)> = current
            .iter()
            .map(|w| (w.info.id.as_str(), w.conn_id))
            .collect();
        let expected_pins: Vec<(&str, u64)> = prepared
            .targets
            .iter()
            .map(|t| {
                let w = t.as_worker();
                (w.worker_id.as_str(), w.conn_id)
            })
            .collect();
        if current_pins != expected_pins {
            return Err(Denied::new(
                "fleet membership changed since call preparation; refusing unpinned selector",
            ));
        }
    }

    // 4. Re-verify each pinned worker, project config digest, group scope, and lease.
    let mut handles = Vec::with_capacity(prepared.targets.len());
    for target in &prepared.targets {
        let wt = target.as_worker();
        let handle = state
            .worker(&wt.worker_id)
            .ok_or_else(|| Denied::new(format!("worker `{}` is no longer online", wt.worker_id)))?;
        if handle.conn_id != wt.conn_id {
            return Err(Denied::new(format!(
                "worker `{}` reconnected since preparation (connection changed)",
                wt.worker_id
            )));
        }
        match (&prepared.selector, wt.project.as_ref()) {
            (TargetSelector::Project(pid), Some(binding)) if binding.project_id == *pid => {}
            (TargetSelector::Project(_), _) => {
                return Err(Denied::new(
                    "prepared project target is missing matching project binding",
                ));
            }
            (_, Some(_)) => {
                return Err(Denied::new(
                    "non-project selector cannot carry a project binding",
                ));
            }
            (_, None) => {}
        }
        if let Some(ref binding) = wt.project {
            let live_binding =
                resolve_project_binding(state, &binding.project_id, prepared.admitted, now)?;
            if live_binding.worker_id != wt.worker_id
                || live_binding.subdir != binding.subdir
                || !constant_time_eq(
                    live_binding.config_digest.as_bytes(),
                    binding.config_digest.as_bytes(),
                )
            {
                return Err(Denied::new(format!(
                    "project `{}` configuration changed since preparation",
                    binding.project_id
                )));
            }
        }
        check_worker_authorization(
            state,
            &prepared.authority,
            &caller,
            prepared.admitted,
            &handle,
            wt.project.as_ref(),
        )?;
        if let Some(ref lease_ref) = wt.lease {
            let expected_principal = format!("admin:{}", prepared.authority.principal.token_id);
            if lease_ref.principal != expected_principal {
                return Err(Denied::new("lease principal does not match caller"));
            }
            let cap = prepared
                .admitted
                .required_lease_capability()
                .ok_or_else(|| Denied::new("lease attached to non-leaseable tool"))?;
            state
                .lease_ledger
                .verify_lease(&wt.worker_id, wt.conn_id, cap, lease_ref, now)
                .map_err(Denied::new)?;
        }
        handles.push(handle);
    }

    Ok(handles)
}

/// Runs non-executing, non-consuming worker preflight (`METHOD_TOOL_PREFLIGHT_V1`) against every
/// pinned worker after re-verifying all server-side grants and bindings.
///
/// Callers can run this before prompting a human so offline, draining, unsupported, or
/// worker-policy-denied calls fail cleanly without raising an approval prompt or spending a lease.
pub async fn preflight_worker_call(
    state: &Arc<FleetState>,
    prepared: &PreparedWorkerCall,
) -> Result<(), Denied> {
    let handles = recheck_prepared_call(state, prepared)?;
    let Some(spec) = prepared.spec() else {
        return Ok(());
    };

    for (target, handle) in prepared.targets.iter().zip(handles.iter()) {
        let wt = target.as_worker();
        let exec_id = format!(
            "pf-{}-{}",
            state.task_seq.fetch_add(1, Ordering::Relaxed),
            random_hex(8)
        );
        let params = ScopedToolCallParams {
            name: spec.meta.name.to_string(),
            arguments: prepared.arguments.clone(),
            exec_id,
            project_root: wt.project.as_ref().map(|p| p.subdir.clone()),
            lease: wt.lease.clone(),
            pre_approved: false,
        };
        let params_json = serde_json::to_value(&params)
            .map_err(|e| Denied::new(format!("failed to encode preflight params: {e}")))?;
        let resp = tokio::time::timeout(
            PREFLIGHT_TIMEOUT,
            handle.rpc.request(METHOD_TOOL_PREFLIGHT_V1, params_json),
        )
        .await
        .map_err(|_| Denied::new(format!("worker `{}` preflight timed out", wt.worker_id)))?
        .map_err(|err| {
            Denied::new(format!(
                "worker `{}` preflight failed: {}",
                wt.worker_id, err
            ))
        })?;
        match resp.get("isError").and_then(Value::as_bool) {
            Some(false) => {}
            Some(true) => {
                let reason = resp
                    .get("output")
                    .and_then(Value::as_str)
                    .unwrap_or("preflight denied");
                return Err(Denied::new(format!(
                    "worker `{}` denied preflight: {reason}",
                    wt.worker_id
                )));
            }
            None => {
                return Err(Denied::new(format!(
                    "worker `{}` returned malformed preflight response",
                    wt.worker_id
                )));
            }
        }
    }
    Ok(())
}

/// Re-verifies and executes a [`PreparedWorkerCall`] directly on its pinned worker(s), preserving
/// server-issued `exec_id`, per-worker inflight limits, approval grace, `MainToolExecGuard`,
/// redacted task history, and `any_failed` propagation.
pub async fn dispatch_worker_call(
    state: &Arc<FleetState>,
    prepared: PreparedWorkerCall,
) -> Result<WorkerCallOutcome, Denied> {
    let exec = execute_prepared_on_workers(state, prepared, None).await?;
    Ok(exec.outcome)
}

// ---------------------------------------------------------------------------
// Private single-use, expiring server-side bound dispatch records
// ---------------------------------------------------------------------------

struct BoundDispatchRecord {
    dispatch_id: String,
    expected_ctl_token_id: String,
    prepared: PreparedWorkerCall,
    expires_at: Instant,
}

/// Private server-side store of single-use, expiring bound dispatch records.
#[derive(Default)]
pub(in crate::fleet) struct DispatchRecordStore {
    records: Mutex<HashMap<String, BoundDispatchRecord>>,
}

impl DispatchRecordStore {
    pub(super) fn create(
        &self,
        prepared: PreparedWorkerCall,
        ttl: Duration,
    ) -> Result<String, Denied> {
        let now = Instant::now();
        let expected_ctl_token_id = if prepared.authority.main_origin {
            INTERNAL_MAIN_AGENT_TOKEN_ID.to_string()
        } else {
            INTERNAL_ADMIN_AGENT_TOKEN_ID.to_string()
        };
        let dispatch_id = format!(
            "bd_{}",
            random_hex_secure(16)
                .map_err(|e| Denied::new(format!("failed to generate dispatch id: {e}")))?
        );
        let mut map = self.records.lock().expect("dispatch store lock poisoned");
        map.retain(|_, rec| rec.expires_at > now);
        if map.len() >= MAX_BOUND_DISPATCHES {
            return Err(Denied::new("bound dispatch table is full"));
        }
        map.insert(
            dispatch_id.clone(),
            BoundDispatchRecord {
                dispatch_id: dispatch_id.clone(),
                expected_ctl_token_id,
                prepared,
                expires_at: now + ttl,
            },
        );
        Ok(dispatch_id)
    }

    /// Atomically verifies and consumes a single-use dispatch record.
    ///
    /// Rejects missing, expired, replayed, tampered, or ctl-token-mismatched records.
    pub(super) fn take(
        &self,
        dispatch_id: &str,
        caller_token_id: &str,
    ) -> Result<PreparedWorkerCall, Denied> {
        let now = Instant::now();
        let mut map = self.records.lock().expect("dispatch store lock poisoned");
        map.retain(|_, rec| rec.expires_at > now);

        let trimmed = dispatch_id.trim();
        let Some(rec) = map.get(trimmed) else {
            return Err(Denied::new("invalid, expired, or already-used dispatch id"));
        };
        if !constant_time_eq(rec.dispatch_id.as_bytes(), trimmed.as_bytes())
            || !constant_time_eq(
                rec.expected_ctl_token_id.as_bytes(),
                caller_token_id.as_bytes(),
            )
        {
            return Err(Denied::new("invalid, expired, or already-used dispatch id"));
        }
        // Single-use: remove atomically upon verified match.
        let rec = map
            .remove(trimmed)
            .expect("dispatch record verified present above");
        let live_digest = canonical_args_digest(&rec.prepared.arguments);
        if !constant_time_eq(live_digest.as_bytes(), rec.prepared.args_digest.as_bytes()) {
            return Err(Denied::new("bound dispatch argument digest mismatch"));
        }
        Ok(rec.prepared)
    }

    pub(super) fn remove(&self, dispatch_id: &str) -> bool {
        let now = Instant::now();
        let mut map = self.records.lock().expect("dispatch store lock poisoned");
        map.retain(|_, rec| rec.expires_at > now);
        map.remove(dispatch_id.trim()).is_some()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.records
            .lock()
            .expect("dispatch store lock poisoned")
            .len()
    }
}

/// Stores a [`PreparedWorkerCall`] as a private, single-use, expiring server-side dispatch record
/// bound to the appropriate internal agent controller token and returns its opaque dispatch ID.
pub fn create_bound_dispatch(
    state: &FleetState,
    prepared: PreparedWorkerCall,
) -> Result<String, Denied> {
    state.dispatch_records.create(prepared, BOUND_DISPATCH_TTL)
}

/// Drops an unused bound dispatch record immediately (e.g. on cancellation or error cleanup).
pub fn discard_bound_dispatch(state: &FleetState, dispatch_id: &str) -> bool {
    state.dispatch_records.remove(dispatch_id)
}

// ---------------------------------------------------------------------------
// Shared worker execution engine (used by dispatch_worker_call & fleet/tool_bound)
// ---------------------------------------------------------------------------

pub(super) struct CtlFanoutSink {
    pub(super) ctl_rpc: RpcClient,
    pub(super) req_id: Value,
    pub(super) actor: AuditActor,
}

pub(super) struct ExecutedPrepared {
    pub(super) outcome: WorkerCallOutcome,
    pub(super) summary_json: Value,
}

pub(super) async fn execute_prepared_on_workers(
    state: &Arc<FleetState>,
    prepared: PreparedWorkerCall,
    ctl_sink: Option<CtlFanoutSink>,
) -> Result<ExecutedPrepared, Denied> {
    // Re-check ALL live invariants immediately before sending.
    let handles = recheck_prepared_call(state, &prepared)?;

    let tool_name = prepared.tool_name();
    let total = handles.len();
    let mut worker_ids: Vec<String> = handles.iter().map(|w| w.info.id.clone()).collect();
    worker_ids.sort();

    let parallel = prepared
        .parallel
        .clamp(1, state.cfg.max_parallel.clamp(1, MAX_TOOL_PARALLEL));
    let timeout_ms = prepared
        .timeout_ms
        .clamp(MIN_TOOL_TIMEOUT_MS, MAX_TOOL_TIMEOUT_MS);

    let fan_id = format!("f-{}", state.task_seq.fetch_add(1, Ordering::Relaxed));
    let redacted_args = redact_json_value(&prepared.arguments);
    let task_text = redact_secrets(&format!("{tool_name} {redacted_args}"));
    let task_actor = match &ctl_sink {
        Some(sink) => TaskActor::from_audit("ctl", &sink.actor),
        None => TaskActor {
            channel: if prepared.authority.main_origin {
                "main_agent".to_string()
            } else {
                "admin_agent".to_string()
            },
            token_id: Some(prepared.authority.principal.token_id.clone()),
            token_name: Some(prepared.authority.principal.token_name.clone()),
            peer: None,
        },
    };
    let mut rec = TaskRecord::start(
        fan_id.clone(),
        TaskKind::Tool,
        task_actor,
        prepared.selector.history_label(),
        &task_text,
        json!({
            "name": tool_name,
            "arguments": redacted_args,
            "bound": true,
        }),
    );
    rec.workers = worker_ids.clone();
    state.history.insert(rec);

    let is_remote = prepared.spec().is_some();
    let main_origin = prepared.authority.main_origin;
    let shell_pre_approved_candidate = main_origin
        && matches!(prepared.spec(), Some(s) if s.rule == WorkerRule::Shell)
        && matches!(
            prepared.authority.approval_receipt.as_deref(),
            Some("auto:auto-all" | "auto:full-auto")
        );
    let fan_sem = Arc::new(Semaphore::new(parallel));
    let mut join_set = JoinSet::new();

    for (target, worker) in prepared.targets.iter().cloned().zip(handles.into_iter()) {
        let fan_permit = fan_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Denied::new("fanout semaphore closed"))?;
        let state_clone = Arc::clone(state);
        let args_clone = prepared.arguments.clone();
        let ctl_rpc_clone = ctl_sink.as_ref().map(|s| s.ctl_rpc.clone());
        let req_id_clone = ctl_sink
            .as_ref()
            .map(|s| s.req_id.clone())
            .unwrap_or(Value::Null);

        join_set.spawn(async move {
            let _fan_permit = fan_permit;
            let wt = target.as_worker();
            let started = Instant::now();

            if is_remote
                && (worker.is_draining()
                    || !state_clone
                        .worker(&worker.info.id)
                        .is_some_and(|live| live.conn_id == worker.conn_id))
            {
                let msg = "worker is draining or connection changed".to_string();
                if let Some(rpc) = &ctl_rpc_clone {
                    let _ = rpc
                        .notify(
                            "fleet/result",
                            json!({
                                "req": req_id_clone,
                                "worker": worker.info.id,
                                "status": "offline",
                                "output": msg,
                                "isError": true,
                                "exitCode": Value::Null,
                                "duration_ms": 0,
                            }),
                        )
                        .await;
                }
                return WorkerTargetOutcome {
                    worker_id: worker.info.id.clone(),
                    status: "offline",
                    output: msg,
                    is_error: true,
                    exit_code: None,
                    duration_ms: 0,
                };
            }

            let Ok(_inflight_permit) = worker.inflight.clone().try_acquire_owned() else {
                let msg = "worker busy (max_inflight reached)".to_string();
                if let Some(rpc) = &ctl_rpc_clone {
                    let _ = rpc
                        .notify(
                            "fleet/result",
                            json!({
                                "req": req_id_clone,
                                "worker": worker.info.id,
                                "status": "busy",
                                "output": msg,
                                "isError": true,
                                "exitCode": Value::Null,
                                "duration_ms": 0,
                            }),
                        )
                        .await;
                }
                return WorkerTargetOutcome {
                    worker_id: worker.info.id.clone(),
                    status: "busy",
                    output: msg,
                    is_error: true,
                    exit_code: None,
                    duration_ms: 0,
                };
            };

            let exec_id = format!(
                "tc-{}-{}",
                state_clone.task_seq.fetch_add(1, Ordering::Relaxed),
                random_hex(8)
            );
            let shell_pre_approved = shell_pre_approved_candidate
                && state_clone.main_hub().is_some_and(|h| {
                    matches!(
                        h.approval_mode(),
                        crate::main_agent::MainApprovalMode::AutoAll
                            | crate::main_agent::MainApprovalMode::FullAuto
                    )
                });
            let wire_pre_approved = shell_pre_approved && worker.caps().pre_approved_exec;
            let main_exec_guard = (main_origin && (is_remote || tool_name == "shell")).then(|| {
                state_clone.register_main_tool_exec_with_pre_approval(
                    &exec_id,
                    &worker.info.id,
                    worker.conn_id,
                    shell_pre_approved,
                )
            });

            let (rpc_method, rpc_params) = if is_remote {
                let scoped = ScopedToolCallParams {
                    name: tool_name.to_string(),
                    arguments: args_clone,
                    exec_id: exec_id.clone(),
                    project_root: wt.project.as_ref().map(|p| p.subdir.clone()),
                    lease: wt.lease.clone(),
                    pre_approved: wire_pre_approved,
                };
                match serde_json::to_value(&scoped) {
                    Ok(params) => (METHOD_TOOL_CALL_V1, params),
                    Err(err) => {
                        drop(main_exec_guard);
                        let msg =
                            redact_secrets(&format!("failed to encode scoped tool params: {err}"));
                        let duration_ms = started.elapsed().as_millis() as u64;
                        if let Some(rpc) = &ctl_rpc_clone {
                            let _ = rpc
                                .notify(
                                    "fleet/result",
                                    json!({
                                        "req": req_id_clone,
                                        "worker": worker.info.id,
                                        "status": "failed",
                                        "output": msg,
                                        "isError": true,
                                        "exitCode": Value::Null,
                                        "duration_ms": duration_ms,
                                    }),
                                )
                                .await;
                        }
                        return WorkerTargetOutcome {
                            worker_id: worker.info.id.clone(),
                            status: "failed",
                            output: msg,
                            is_error: true,
                            exit_code: None,
                            duration_ms,
                        };
                    }
                }
            } else {
                let mut legacy_params = json!({
                    "name": tool_name,
                    "arguments": args_clone,
                    "exec_id": exec_id,
                });
                if wire_pre_approved {
                    legacy_params["pre_approved"] = json!(true);
                }
                ("harness/tool_call", legacy_params)
            };

            let call_timeout = Duration::from_millis(timeout_ms.saturating_add(5_000));
            let rpc_res = state_clone
                .await_with_approval_grace(
                    &worker.info.id,
                    worker.conn_id,
                    call_timeout,
                    worker.rpc.request(rpc_method, rpc_params),
                )
                .await;
            drop(main_exec_guard);

            let (status, raw_output, is_error, exit_code) = match rpc_res {
                Ok(Ok(val)) => {
                    let output = val
                        .get("output")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .unwrap_or_else(|| val.to_string());
                    let mut is_error = if is_remote {
                        val.get("isError").and_then(Value::as_bool).unwrap_or(true)
                    } else {
                        val.get("isError").and_then(Value::as_bool).unwrap_or(false)
                    };
                    let exit_code = if tool_name == "shell" {
                        val.get("exitCode")
                            .and_then(Value::as_i64)
                            .and_then(|c| i32::try_from(c).ok())
                            .or_else(|| parse_shell_exit_code(&output))
                    } else {
                        None
                    };
                    if exit_code.is_some_and(|c| c != 0) {
                        is_error = true;
                    }
                    let status = if !is_error {
                        "ok"
                    } else if exit_code.is_none() && is_denied_message(&output) {
                        "denied"
                    } else {
                        "failed"
                    };
                    (status, output, is_error, exit_code)
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    let status = if msg.contains("EOF") || msg.contains("closed") {
                        "offline"
                    } else if is_denied_message(&msg) {
                        "denied"
                    } else {
                        "failed"
                    };
                    (status, msg, true, None)
                }
                Err(_) => ("timeout", "tool call timed out".to_string(), true, None),
            };

            let duration_ms = started.elapsed().as_millis() as u64;
            let safe_output = redact_secrets(&raw_output);
            if let Some(rpc) = &ctl_rpc_clone {
                let _ = rpc
                    .notify(
                        "fleet/result",
                        json!({
                            "req": req_id_clone,
                            "worker": worker.info.id,
                            "status": status,
                            "output": safe_output,
                            "isError": is_error,
                            "exitCode": exit_code,
                            "duration_ms": duration_ms,
                        }),
                    )
                    .await;
            }

            WorkerTargetOutcome {
                worker_id: worker.info.id.clone(),
                status,
                output: safe_output,
                is_error,
                exit_code,
                duration_ms,
            }
        });
    }

    let mut ok_count = 0usize;
    let mut failed_count = 0usize;
    let mut denied_count = 0usize;
    let mut busy_count = 0usize;
    let mut timeout_count = 0usize;
    let mut offline_count = 0usize;
    let mut results: Vec<WorkerTargetOutcome> = Vec::with_capacity(total);
    let mut worker_results: Vec<WorkerTaskResult> = Vec::with_capacity(total);

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(outcome) => {
                match outcome.status {
                    "ok" => ok_count += 1,
                    "timeout" => timeout_count += 1,
                    "offline" => offline_count += 1,
                    "denied" => denied_count += 1,
                    "busy" => busy_count += 1,
                    _ => failed_count += 1,
                }
                let code_str = outcome
                    .exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".to_string());
                let formatted = format!(
                    "=== {} ({}, exit {}) ===\n{}\n",
                    outcome.worker_id, outcome.status, code_str, outcome.output
                );
                state.history.append_output(&fan_id, formatted.as_bytes());
                worker_results.push(WorkerTaskResult {
                    worker: outcome.worker_id.clone(),
                    status: outcome.status.to_string(),
                    exit_code: outcome.exit_code,
                    duration_ms: outcome.duration_ms,
                    summary: summarize_output(&outcome.output),
                });
                results.push(outcome);
            }
            Err(_) => failed_count += 1,
        }
    }

    results.sort_by(|a, b| a.worker_id.cmp(&b.worker_id));
    worker_results.sort_by(|a, b| a.worker.cmp(&b.worker));

    let any_failed = total == 0
        || ok_count < total
        || failed_count > 0
        || denied_count > 0
        || busy_count > 0
        || timeout_count > 0
        || offline_count > 0
        || results.iter().any(|r| r.is_error || r.status != "ok");

    let final_status = if ok_count == total && !any_failed {
        "ok"
    } else if ok_count == 0 {
        "failed"
    } else {
        "partial"
    };
    let shared_exit_code = worker_results.first().and_then(|first| {
        first.exit_code.filter(|code| {
            worker_results.len() == total
                && worker_results.iter().all(|r| r.exit_code == Some(*code))
        })
    });
    let overall_summary = if worker_results.len() == 1 {
        worker_results[0].summary.clone()
    } else {
        worker_results
            .iter()
            .map(|r| format!("[{}: {}] {}", r.worker, r.status, r.summary))
            .collect::<Vec<_>>()
            .join("\n")
    };
    state.history.finish(&fan_id, final_status, |rec| {
        rec.exit_code = shared_exit_code;
        rec.summary = overall_summary;
        rec.results = worker_results;
    });

    let report = if results.len() == 1 {
        results[0].output.clone()
    } else {
        let mut out = String::new();
        for r in &results {
            out.push_str(&format!("=== {} ({}) ===\n", r.worker_id, r.status));
            out.push_str(&r.output);
            if !r.output.ends_with('\n') {
                out.push('\n');
            }
        }
        out.push_str(&format!(
            "{ok_count}/{total} ok · {failed_count} failed · {timeout_count} timeout · {offline_count} offline"
        ));
        if denied_count > 0 {
            out.push_str(&format!(" · {denied_count} denied"));
        }
        if busy_count > 0 {
            out.push_str(&format!(" · {busy_count} busy"));
        }
        out
    };

    let summary_json = json!({
        "workers": worker_ids,
        "total": total,
        "ok": ok_count,
        "failed": failed_count,
        "denied": denied_count,
        "busy": busy_count,
        "timeout": timeout_count,
        "offline": offline_count,
        "any_failed": any_failed,
    });

    Ok(ExecutedPrepared {
        outcome: WorkerCallOutcome {
            tool: tool_name,
            results,
            report,
            any_failed,
        },
        summary_json,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::agent::AdminAgentConfig;
    use crate::config::BackendPreset;
    use crate::fleet::audit::AuditQuery;
    use crate::fleet::events::FleetEvent;
    use crate::fleet::proto::{CtlHello, FLEET_PROTO_VERSION, Welcome, WorkerCaps, WorkerHello};
    use crate::fleet::server::connection::handle_worker;
    use crate::fleet::server::ctl::handle_ctl;
    use crate::fleet::server::{ApprovalAuthority, FleetServerConfig, create_bound_dispatch};
    use crate::main_agent::{MainAgentHub, MainAgentOptions, MainApprovalMode};
    use crate::projects::ProjectSpec;
    use std::net::SocketAddr;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, duplex};

    fn test_hello(id: &str, pre_approved_exec: bool) -> WorkerHello {
        WorkerHello {
            msg_type: "worker_hello".to_string(),
            proto: FLEET_PROTO_VERSION,
            token: None,
            id: id.to_string(),
            nonce: format!("nonce-{id}"),
            version: "0.1.0".to_string(),
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            hostname: "node-a".to_string(),
            cwd: "/work".to_string(),
            tags: vec!["gpu".to_string()],
            permission: "ask".to_string(),
            allow_outside_workspace: false,
            caps: WorkerCaps {
                subdir: true,
                scope: false,
                backends: Vec::new(),
                tools: vec!["ls".into(), "read".into(), "edit".into(), "shell".into()],
                prompt: true,
                max_tasks: 2,
                max_inflight: 4,
                control: false,
                exec_stream: false,
                shell_pty: false,
                shell_reattach: false,
                introspect: false,
                configure: false,
                remote_approval: true,
                sessions: false,
                files: false,
                upload: false,
                ed25519_auth: false,
                skills: false,
                tg_relay: false,
                knowledge_relay: false,
                probe_subdir: false,
                confined: false,
                scoped_tool_call: true,
                pre_approved_exec,
                task_steer: false,
            },
            auth_mode: None,
            pubkey: None,
            new_pubkey: None,
            worker_name: None,
        }
    }

    async fn spawn_mock_worker(
        state: &Arc<FleetState>,
        id: &str,
        port: u16,
        pre_approved_exec: bool,
        ask_permission_fallback: bool,
    ) -> (
        tokio::task::JoinHandle<anyhow::Result<()>>,
        tokio::task::JoinHandle<()>,
        Arc<Mutex<Vec<(String, Value)>>>,
        Arc<Mutex<Vec<Value>>>,
    ) {
        let peer: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let (srv, cli) = duplex(64 * 1024);
        let (r, w) = tokio::io::split(srv);
        let (mut cli_r, cli_w) = tokio::io::split(cli);
        let hw = tokio::spawn(handle_worker(
            r,
            w,
            peer,
            Arc::clone(state),
            test_hello(id, pre_approved_exec),
        ));

        let mut line_bytes = Vec::new();
        loop {
            let b = cli_r.read_u8().await.unwrap();
            line_bytes.push(b);
            if b == b'\n' {
                break;
            }
        }
        let welcome: Welcome = serde_json::from_slice(&line_bytes).unwrap();
        assert!(welcome.ok);

        let (peer_rpc, mut peer_req_rx, _peer_notif_rx) =
            RpcClient::spawn_with_limit(cli_r, cli_w, 4 * 1024 * 1024);
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let perm_replies = Arc::new(Mutex::new(Vec::new()));
        let rec_ref = Arc::clone(&recorded);
        let perm_ref = Arc::clone(&perm_replies);
        let side = tokio::spawn(async move {
            while let Some(req) = peer_req_rx.recv().await {
                if req.method == "ping" {
                    let _ = req.responder.ok(json!({ "ok": true })).await;
                    continue;
                }
                rec_ref
                    .lock()
                    .unwrap()
                    .push((req.method.clone(), req.params.clone()));
                if req.method == METHOD_TOOL_PREFLIGHT_V1 {
                    let _ = req
                        .responder
                        .ok(json!({ "output": "", "isError": false }))
                        .await;
                    continue;
                }
                if req.method == METHOD_TOOL_CALL_V1 {
                    let wire_pre = req
                        .params
                        .get("pre_approved")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if ask_permission_fallback && !wire_pre {
                        let exec_id = req.params["exec_id"].as_str().unwrap();
                        let reply = peer_rpc
                            .request(
                                "fleet/permission_request",
                                json!({
                                    "task_id": format!("exec:{exec_id}"),
                                    "title": format!("workspace tool: {}", req.params["name"]),
                                    "kind": if req.params["name"] == "edit" { "edit" } else { "execute" },
                                    "summary": "fallback",
                                    "timeout_secs": 30,
                                }),
                            )
                            .await
                            .unwrap();
                        let allowed =
                            reply.get("decision").and_then(Value::as_str) == Some("allow");
                        perm_ref.lock().unwrap().push(reply);
                        let _ = req
                            .responder
                            .ok(json!({
                                "output": if allowed { "ok" } else { "denied" },
                                "isError": !allowed,
                            }))
                            .await;
                        continue;
                    }
                    let _ = req
                        .responder
                        .ok(json!({ "output": "ok", "isError": false, "exitCode": 0 }))
                        .await;
                    continue;
                }
                let _ = req.responder.ok(json!({})).await;
            }
        });
        while state.worker(id).is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        (hw, side, recorded, perm_replies)
    }

    fn attach_main_hub(state: &Arc<FleetState>, root: &std::path::Path) -> Arc<MainAgentHub> {
        let hub = MainAgentHub::new(
            state.admin_core(),
            AdminAgentConfig {
                default_backend: BackendPreset::Custom,
                custom_cmd: Some("false".to_string()),
                fleet_addr: "127.0.0.1:1".to_string(),
                fleet_tls: None,
                ..Default::default()
            },
            MainAgentOptions {
                root: Some(root.join("main_agent")),
                ..Default::default()
            },
        )
        .unwrap();
        state.set_main_hub(Arc::clone(&hub));
        hub
    }

    fn register_op_principal(state: &FleetState) -> AdminPrincipal {
        let tok = state
            .tokens
            .create_with(
                "operator",
                Role::Admin,
                crate::fleet::tokens::CreateTokenOpts {
                    admin_level: Some(AdminLevel::Operator),
                    ..Default::default()
                },
            )
            .unwrap();
        AdminPrincipal {
            level: AdminLevel::Operator,
            token_id: tok.view.id,
            token_name: tok.view.name,
        }
    }

    #[tokio::test]
    async fn auto_all_main_shell_sets_pre_approved_only_on_capable_worker_exec_never_preflight_or_edit()
     {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let main = attach_main_hub(&state, dir.path());
        main.set_approval_mode(MainApprovalMode::AutoAll).unwrap();
        let main_tok = state.tokens.register_internal_main_ctl_token().unwrap();
        let (hw, side, recorded, _) = spawn_mock_worker(&state, "w-cap", 55201, true, false).await;

        let auth = InvocationAuthority::new(register_op_principal(&state))
            .with_allow_worker_wide(true)
            .with_main_origin(true)
            .with_approval_receipt("auto:auto-all");

        // 1. worker_shell preflight stays pre_approved=false; fleet/tool_bound sends pre_approved=true.
        let shell_spec = remote_workspace_tool("shell").unwrap();
        let p_shell = prepare_worker_call(
            &state,
            &auth,
            shell_spec,
            TargetSelector::Worker("w-cap".into()),
            json!({ "command": "echo hi" }),
        )
        .unwrap();
        preflight_worker_call(&state, &p_shell).await.unwrap();
        let dispatch_id = create_bound_dispatch(&state, p_shell).unwrap();

        let (srv_c, cli_c) = duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(srv_c);
        let (cli_cr, mut cli_cw) = tokio::io::split(cli_c);
        let hc = tokio::spawn(handle_ctl(
            cr,
            cw,
            "127.0.0.1:55202".parse().unwrap(),
            Arc::clone(&state),
            CtlHello {
                msg_type: "ctl_hello".into(),
                proto: harness_core::fleet::proto::FLEET_PROTO_VERSION,
                token: Some(main_tok),
                client: "test".into(),
            },
        ));
        let mut lines = BufReader::new(cli_cr).lines();
        let welcome: Welcome =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome.ok);
        let mut req = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "fleet/tool_bound",
            "params": { "dispatch_id": dispatch_id },
        }))
        .unwrap();
        req.push('\n');
        cli_cw.write_all(req.as_bytes()).await.unwrap();
        cli_cw.flush().await.unwrap();
        let resp = loop {
            let v: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            if v.get("id") == Some(&json!(1)) {
                break v;
            }
        };
        assert_eq!(resp["result"]["ok"], 1, "{resp}");

        // 2. fleet(action="exec") via dispatch_worker_call also sets pre_approved=true.
        let p_fleet_exec = prepare_admitted_worker_call(
            &state,
            &auth,
            "shell",
            TargetSelector::Fanout("w-cap".into()),
            json!({ "command": "echo fanout" }),
        )
        .unwrap();
        let out_exec = dispatch_worker_call(&state, p_fleet_exec).await.unwrap();
        assert!(!out_exec.any_failed);

        // 3. worker_edit under AutoAll MUST NOT set pre_approved.
        let edit_spec = remote_workspace_tool("edit").unwrap();
        let p_edit = prepare_worker_call(
            &state,
            &auth,
            edit_spec,
            TargetSelector::Worker("w-cap".into()),
            json!({ "path": "a.txt", "old_text": "a", "new_text": "b" }),
        )
        .unwrap();
        let out_edit = dispatch_worker_call(&state, p_edit).await.unwrap();
        assert!(!out_edit.any_failed);

        let calls = recorded.lock().unwrap().clone();
        assert_eq!(calls.len(), 4, "{calls:?}");
        assert_eq!(calls[0].0, METHOD_TOOL_PREFLIGHT_V1);
        assert!(calls[0].1.get("pre_approved").is_none(), "{:?}", calls[0]);
        assert_eq!(calls[1].0, METHOD_TOOL_CALL_V1);
        assert_eq!(calls[1].1["name"], "shell");
        assert_eq!(calls[1].1["pre_approved"], json!(true), "{:?}", calls[1]);
        assert_eq!(calls[2].0, METHOD_TOOL_CALL_V1);
        assert_eq!(calls[2].1["name"], "shell");
        assert_eq!(calls[2].1["pre_approved"], json!(true), "{:?}", calls[2]);
        assert_eq!(calls[3].0, METHOD_TOOL_CALL_V1);
        assert_eq!(calls[3].1["name"], "edit");
        assert!(calls[3].1.get("pre_approved").is_none(), "{:?}", calls[3]);

        drop(cli_cw);
        drop(lines);
        let _ = hc.await;
        hw.abort();
        side.abort();
    }

    #[tokio::test]
    async fn legacy_worker_omits_wire_pre_approved_and_fallback_auto_allows_only_shell() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let main = attach_main_hub(&state, dir.path());
        main.set_approval_mode(MainApprovalMode::AutoAll).unwrap();
        let mut events = state.subscribe_fleet_events();

        let (hw, side, recorded, perm_replies) =
            spawn_mock_worker(&state, "w-leg", 55203, false, true).await;
        let auth = InvocationAuthority::new(register_op_principal(&state))
            .with_allow_worker_wide(true)
            .with_main_origin(true)
            .with_approval_receipt("auto:auto-all");

        // 1. Legacy worker shell call: wire omits pre_approved, server fallback auto-allows with auto:auto-all.
        let shell_spec = remote_workspace_tool("shell").unwrap();
        let p_shell = prepare_worker_call(
            &state,
            &auth,
            shell_spec,
            TargetSelector::Worker("w-leg".into()),
            json!({ "command": "echo leg" }),
        )
        .unwrap();
        let shell_out = dispatch_worker_call(&state, p_shell).await.unwrap();
        assert!(!shell_out.any_failed, "{shell_out:?}");

        let audits = state.audit.recent(&AuditQuery {
            limit: 50,
            action_prefix: Some("fleet.approval.resolve".to_string()),
            ..Default::default()
        });
        assert!(
            audits
                .iter()
                .any(|r| r.detail["by"] == "auto:auto-all" && r.detail["source"] == "auto-all"),
            "{audits:?}"
        );

        // 2. Legacy worker edit call: wire omits pre_approved, fallback MUST prompt a human.
        let edit_spec = remote_workspace_tool("edit").unwrap();
        let p_edit = prepare_worker_call(
            &state,
            &auth,
            edit_spec,
            TargetSelector::Worker("w-leg".into()),
            json!({ "path": "a.txt", "old_text": "a", "new_text": "b" }),
        )
        .unwrap();
        let st = Arc::clone(&state);
        let edit_fut = tokio::spawn(async move { dispatch_worker_call(&st, p_edit).await });
        let ap_id = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let FleetEvent::WorkerApprovalRequested { approval_id, .. } =
                    events.recv().await.unwrap()
                {
                    return approval_id;
                }
            }
        })
        .await
        .unwrap();
        assert!(
            state
                .resolve_approval(
                    &ap_id,
                    false,
                    ApprovalAuthority::AdminFull,
                    AuditActor::new("admin_web"),
                )
                .unwrap()
        );
        let edit_out = edit_fut.await.unwrap().unwrap();
        assert!(edit_out.any_failed);

        let calls = recorded.lock().unwrap().clone();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].1.get("pre_approved").is_none(), "{:?}", calls[0]);
        assert!(calls[1].1.get("pre_approved").is_none(), "{:?}", calls[1]);
        let replies = perm_replies.lock().unwrap().clone();
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0]["decision"], "allow");
        assert_eq!(replies[1]["decision"], "deny");

        hw.abort();
        side.abort();
    }

    #[tokio::test]
    async fn auto_all_pre_approved_fails_closed_for_ask_autosafe_non_main_smuggled_plan_and_downgrade()
     {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let main = attach_main_hub(&state, dir.path());
        let (hw, side, recorded, _) = spawn_mock_worker(&state, "w-fc", 55204, true, false).await;

        state
            .projects
            .create(
                ProjectSpec {
                    id: "proj-plan".into(),
                    name: "Plan".into(),
                    worker_id: "w-fc".into(),
                    subdir: "app".into(),
                    permission: ProjectPermission {
                        mode: PermissionMode::Plan,
                        unattended_until: None,
                    },
                    ..ProjectSpec::default()
                },
                "test",
            )
            .unwrap();

        let shell_spec = remote_workspace_tool("shell").unwrap();
        let base_auth = InvocationAuthority::new(register_op_principal(&state))
            .with_allow_worker_wide(true)
            .with_main_origin(true);

        // 1. Smuggled pre_approved inside arguments is rejected.
        assert!(
            prepare_worker_call(
                &state,
                &base_auth,
                shell_spec,
                TargetSelector::Worker("w-fc".into()),
                json!({ "command": "id", "pre_approved": true }),
            )
            .is_err()
        );
        assert!(
            validate_and_normalize_args(
                AdmittedTool::Legacy {
                    canonical_name: "subagent",
                    action: "subagent"
                },
                json!({ "pre_approved": true })
            )
            .is_err()
        );

        // 2. Plan project rejects shell at prepare time even under AutoAll.
        main.set_approval_mode(MainApprovalMode::AutoAll).unwrap();
        assert!(
            prepare_worker_call(
                &state,
                &base_auth.clone().with_approval_receipt("auto:auto-all"),
                shell_spec,
                TargetSelector::Project("proj-plan".into()),
                json!({ "command": "id" }),
            )
            .is_err()
        );

        // 3. Non-Main AdminAgent (main_origin=false) never gets pre_approved even under AutoAll.
        let non_main = base_auth
            .clone()
            .with_main_origin(false)
            .with_approval_receipt("auto:auto-all");
        let p_non_main = prepare_worker_call(
            &state,
            &non_main,
            shell_spec,
            TargetSelector::Worker("w-fc".into()),
            json!({ "command": "id" }),
        )
        .unwrap();
        dispatch_worker_call(&state, p_non_main).await.unwrap();

        // 4. Ask and AutoSafe modes never get pre_approved.
        for (mode, receipt) in [
            (MainApprovalMode::Ask, "approval:apr_1"),
            (MainApprovalMode::AutoSafe, "auto:auto-safe"),
        ] {
            main.set_approval_mode(mode).unwrap();
            let p = prepare_worker_call(
                &state,
                &base_auth.clone().with_approval_receipt(receipt),
                shell_spec,
                TargetSelector::Worker("w-fc".into()),
                json!({ "command": "id" }),
            )
            .unwrap();
            dispatch_worker_call(&state, p).await.unwrap();
        }

        // 5. Mid-turn AutoAll -> Ask downgrade revokes pre_approved before send AND on fallback.
        let (hw2, side2, recorded2, _) =
            spawn_mock_worker(&state, "w-dg", 55205, false, true).await;
        let mut events = state.subscribe_fleet_events();
        main.set_approval_mode(MainApprovalMode::AutoAll).unwrap();
        let p_dg = prepare_worker_call(
            &state,
            &base_auth.clone().with_approval_receipt("auto:auto-all"),
            shell_spec,
            TargetSelector::Worker("w-dg".into()),
            json!({ "command": "id" }),
        )
        .unwrap();
        main.set_approval_mode(MainApprovalMode::Ask).unwrap();
        let st = Arc::clone(&state);
        let dg_fut = tokio::spawn(async move { dispatch_worker_call(&st, p_dg).await });
        let ap_id = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let FleetEvent::WorkerApprovalRequested { approval_id, .. } =
                    events.recv().await.unwrap()
                {
                    return approval_id;
                }
            }
        })
        .await
        .unwrap();
        assert!(
            state
                .resolve_approval(
                    &ap_id,
                    false,
                    ApprovalAuthority::AdminFull,
                    AuditActor::new("admin_web"),
                )
                .unwrap()
        );
        let dg_out = dg_fut.await.unwrap().unwrap();
        assert!(dg_out.any_failed);

        for (name, calls) in [
            ("w-fc", recorded.lock().unwrap().clone()),
            ("w-dg", recorded2.lock().unwrap().clone()),
        ] {
            for (_, params) in calls {
                assert!(
                    params.get("pre_approved").is_none(),
                    "{name} unexpectedly got pre_approved: {params}"
                );
            }
        }

        hw.abort();
        side.abort();
        hw2.abort();
        side2.abort();
    }
}
