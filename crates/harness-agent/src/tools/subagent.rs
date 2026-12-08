use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use tokio::sync::{Mutex, Notify, RwLock, mpsc};

use crate::acp::AcpSession;
use crate::acp::callbacks::HarnessEvent;
use crate::config::{
    BackendPreset, HarnessConfig, PermissionMode, parse_backend_name, resolve_backend_command,
};
use crate::primer::{self, Primer};
use crate::skills::SkillIndex;
use crate::usage;

use super::roles::{self, RoleSelection};
use super::subagent_broker::{
    self, BrokerClient, BrokerProgress, EscalationBinding, EscalationContext, EscalationDecision,
    EscalationKind, EscalationRequest, ForwardError, ForwardedRun, ParentDecider,
};
use super::subagent_pool::{self, GateGuard, PooledSession, StaggerGate, StaggerRole};
use super::{
    GrantOrigin, MCP_EXTRA_TOOLS_ENV, SCOPE_GRANT_MAX_TTL_SECS, SCOPE_REQUEST_TOOL, ScopeAccess,
    ScopeGrantSpec, WorkspaceGuard,
};
use crate::acp::callbacks::{PendingPermission, PermissionDecision};

pub const DEPTH_ENV: &str = "MINI_HARNESS_SUBAGENT_DEPTH";
pub const MAX_DEPTH_ENV: &str = "MINI_HARNESS_MAX_SUBAGENT_DEPTH";
pub const DEFAULT_MAX_DEPTH: usize = 2;
/// Env override for the upper bound of `timeout_ms` (takes precedence over settings).
pub const MAX_TIMEOUT_ENV: &str = "MINI_HARNESS_SUBAGENT_MAX_TIMEOUT_MS";

/// Constant leading text of the advisor-enabled prompt (TODO C10); dynamic details trail the prompt.
const ADVISOR_PROMPT_PREFIX: &str = "[Advisor enabled] You may call `subagent(action=\"advise\", prompt=\"...\")` to consult a senior technical advisor if you get stuck (limits and advisor model are listed in the trailing [Advisor limits] line).";

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MIN_TIMEOUT_MS: u64 = 1_000;

#[derive(Debug, Clone, Default)]
pub struct RemoteSubagentTarget {
    pub server_addr: String,
    pub token: Option<String>,
    pub fleet: Option<crate::fleet::proto::FleetTicket>,
    pub tls: Option<crate::tls::TlsClientOptions>,
    pub advisor: Option<crate::fleet::proto::AdvisorPolicy>,
}

pub struct AdvisorRuntime {
    pub policy: crate::fleet::proto::AdvisorPolicy,
    pub used_calls: AtomicUsize,
    /// Lazily opened advisor session shared by all advise calls of one subagent run (C5).
    session: Mutex<Option<AdvisorSession>>,
}

impl std::fmt::Debug for AdvisorRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdvisorRuntime")
            .field("policy", &self.policy)
            .field("used_calls", &self.used_calls)
            .finish_non_exhaustive()
    }
}

impl AdvisorRuntime {
    pub fn new(policy: crate::fleet::proto::AdvisorPolicy) -> Self {
        Self {
            policy,
            used_calls: AtomicUsize::new(0),
            session: Mutex::new(None),
        }
    }

    /// Closes the shared advisor session, if one was opened. Dropping the runtime also kills
    /// the advisor process (`kill_on_drop`), this is the explicit, awaited variant.
    pub fn shutdown(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        // Boxed: AcpSession::shutdown -> AdvisorRuntime::shutdown -> AcpSession::shutdown.
        Box::pin(async move {
            if let Some(adv) = self.session.lock().await.take() {
                adv.close().await;
            }
        })
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SubagentArgs {
    pub action: Option<String>,
    pub backend: Option<String>,
    /// Subagent role: `coder`, `designer`, `fast`, `custom` (also `role/backend`, e.g.
    /// `coder/claude`). Absent means `custom` (free backend/model/reasoning).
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
    pub dry_run: Option<bool>,
    #[serde(default)]
    pub worker: Option<String>,
    #[serde(default)]
    pub advisor: Option<bool>,
    #[serde(default)]
    pub advisor_backend: Option<String>,
    #[serde(default)]
    pub advisor_model: Option<String>,
    /// Optional role (`coder`/`designer`/`fast`) used to pick the advisor's backend/model.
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
}

const MAX_SPAWN_GRANTS: usize = 16;

/// An LLM only names path, access and lifetime; ids and origin are assigned by the harness.
fn deserialize_scope_grants<'de, D>(de: D) -> Result<Option<Vec<ScopeGrantSpec>>, D::Error>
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
fn attenuated_grants(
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
            let path = super::scope::canonical_target(guard.root(), &spec.path)?;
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

type SessionTurns = Vec<(String, String)>;

static SUBAGENT_SESSIONS: OnceLock<std::sync::Mutex<HashMap<String, SessionTurns>>> =
    OnceLock::new();
static SUBAGENT_JOBS: OnceLock<Mutex<HashMap<String, Arc<BackgroundSubagentJob>>>> =
    OnceLock::new();
static NEXT_JOB_ID: AtomicU64 = AtomicU64::new(1);

fn subagent_sessions() -> &'static std::sync::Mutex<HashMap<String, SessionTurns>> {
    SUBAGENT_SESSIONS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn subagent_jobs() -> &'static Mutex<HashMap<String, Arc<BackgroundSubagentJob>>> {
    SUBAGENT_JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Clone)]
enum JobStatus {
    Running,
    Completed(String),
    Failed(String),
    Cancelled,
}

impl JobStatus {
    fn label(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed(_) => "completed",
            Self::Failed(_) => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

struct BackgroundSubagentJob {
    id: String,
    backend: String,
    role: String,
    reasoning: Option<String>,
    model: std::sync::Mutex<String>,
    session_id: std::sync::Mutex<Option<String>>,
    started: Instant,
    finished: std::sync::Mutex<Option<Instant>>,
    status: RwLock<JobStatus>,
    notify: Arc<Notify>,
    abort_handle: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    live_tools: Mutex<Vec<String>>,
    live_output: Mutex<String>,
    /// Completed turns of the worker session (0 until the first one finishes).
    turns: AtomicUsize,
    /// Broker task of the run (0 until admitted).
    task_id: AtomicU64,
}

impl BackgroundSubagentJob {
    /// e.g. `coder/claude:sonnet-high`.
    fn label(&self) -> String {
        let model = self.model.lock().unwrap().clone();
        roles::role_label(
            &self.role,
            &self.backend,
            Some(&model),
            self.reasoning.as_deref(),
        )
    }

    fn elapsed_ms(&self) -> u128 {
        let end = self.finished.lock().unwrap().unwrap_or_else(Instant::now);
        end.saturating_duration_since(self.started).as_millis()
    }
}

#[derive(Default)]
struct CollectedSubagentEvents {
    agent_output: String,
    blocked_tools: Vec<String>,
    executed_tools: Vec<String>,
    errors: Vec<String>,
}

struct PreparedRun {
    config: HarnessConfig,
    sub_guard: WorkspaceGuard,
    backend_label: String,
    prompt: String,
    prior_turns: Option<SessionTurns>,
    has_resume: bool,
    /// `None` = no timeout (background job without explicit `timeout_ms`).
    timeout_ms: Option<u64>,
    next_depth: usize,
    requested_model: Option<String>,
    remote: Option<RemoteSubagentTarget>,
    advisor: Option<crate::fleet::proto::AdvisorPolicy>,
    selection: RoleSelection,
    pool_ttl: Duration,
    stagger_enabled: bool,
    stagger_leader: Option<Arc<StaggerGate>>,
    primer: Option<Primer>,
    /// Role-filtered skills; `None` when there are none.
    skills: Option<Arc<SkillIndex>>,
    /// Broker task that asked for this run (C13).
    parent_task: Option<u64>,
    /// Set in a nested harness: run on the root broker instead of locally.
    forward: Option<Forward>,
    /// Guard of the caller, the child's possible L1 decider.
    parent_guard: WorkspaceGuard,
    scope_grants: Vec<ScopeGrantSpec>,
    /// Root decider inherited from the caller.
    context: Option<EscalationContext>,
}

struct Forward {
    client: BrokerClient,
    spec: SubagentArgs,
    workspace_root: std::path::PathBuf,
    allow_outside: bool,
    allowed_tools: Option<Vec<String>>,
}

/// Role/reasoning facts reported in result headers.
struct RunMeta {
    role: String,
    reasoning: Option<String>,
    note: Option<String>,
}

fn non_empty_opt(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn default_advisor_model_for(backend: Option<&str>) -> Option<String> {
    let raw = backend?;
    match parse_backend_name(raw).ok()? {
        BackendPreset::Claude | BackendPreset::ClaudeAdapter => Some("opus".to_string()),
        BackendPreset::Agy | BackendPreset::Gemini => Some("gemini-4-neon".to_string()),
        BackendPreset::OpenCode => None,
        BackendPreset::Custom => None,
    }
}

pub fn build_advisor_policy_from_opts(
    advisor: Option<bool>,
    advisor_backend: Option<&str>,
    advisor_model: Option<&str>,
    advisor_max_calls: Option<usize>,
    fallback_backend: Option<&str>,
) -> Option<crate::fleet::proto::AdvisorPolicy> {
    if advisor != Some(true) {
        return None;
    }
    let settings = crate::settings::load_settings();
    let backend = non_empty_opt(advisor_backend)
        .or_else(|| non_empty_opt(settings.advisor_backend.as_deref()))
        .or_else(|| non_empty_opt(fallback_backend));
    let model = non_empty_opt(advisor_model)
        .or_else(|| non_empty_opt(settings.advisor_model.as_deref()))
        .or_else(|| default_advisor_model_for(backend.as_deref()));
    let reasoning = non_empty_opt(settings.advisor_reasoning.as_deref());
    let max_calls = advisor_max_calls.unwrap_or(3).clamp(1, 5);
    Some(crate::fleet::proto::AdvisorPolicy {
        enabled: true,
        backend,
        model,
        reasoning,
        max_calls,
    })
}

pub fn build_advisor_policy(
    args: &SubagentArgs,
    parent_backend: BackendPreset,
) -> Option<crate::fleet::proto::AdvisorPolicy> {
    let sel = resolve_advisor_role(args).ok().flatten();
    build_advisor_policy_with(args, parent_backend, sel.as_ref())
}

/// Like [`build_advisor_policy`] with an already-resolved `advisor_role` selection, whose
/// backend/model/reasoning take the place of the unset explicit advisor options.
fn build_advisor_policy_with(
    args: &SubagentArgs,
    parent_backend: BackendPreset,
    role_sel: Option<&RoleSelection>,
) -> Option<crate::fleet::proto::AdvisorPolicy> {
    let fallback = parent_backend.to_string();
    let backend = non_empty_opt(args.advisor_backend.as_deref())
        .or_else(|| role_sel.and_then(|s| s.backend.clone()));
    let model = non_empty_opt(args.advisor_model.as_deref())
        .or_else(|| role_sel.and_then(|s| s.model.clone()));
    let mut policy = build_advisor_policy_from_opts(
        args.advisor,
        backend.as_deref(),
        model.as_deref(),
        args.advisor_max_calls,
        Some(&fallback),
    )?;
    if let Some(r) = role_sel.and_then(|s| s.reasoning.clone()) {
        policy.reasoning = Some(r);
    }
    Some(policy)
}

pub fn current_depth_from_env() -> usize {
    parse_env_usize(DEPTH_ENV)
        .unwrap_or(0)
        .max(parse_env_usize(subagent_broker::BROKER_DEPTH_ENV).unwrap_or(0))
}

pub async fn run_subagent(guard: &WorkspaceGuard, args: SubagentArgs) -> anyhow::Result<String> {
    run_subagent_with_depth(guard, args, current_depth_from_env()).await
}

pub async fn run_subagent_with_depth(
    guard: &WorkspaceGuard,
    args: SubagentArgs,
    current_depth: usize,
) -> anyhow::Result<String> {
    run_subagent_with_context(guard, args, current_depth, None).await
}

pub async fn run_subagent_with_context(
    guard: &WorkspaceGuard,
    args: SubagentArgs,
    current_depth: usize,
    remote: Option<RemoteSubagentTarget>,
) -> anyhow::Result<String> {
    run_subagent_with_full_context(guard, args, current_depth, remote, None).await
}

pub async fn run_subagent_with_full_context(
    guard: &WorkspaceGuard,
    args: SubagentArgs,
    current_depth: usize,
    remote: Option<RemoteSubagentTarget>,
    advisor_runtime: Option<Arc<AdvisorRuntime>>,
) -> anyhow::Result<String> {
    run_subagent_with_allowed(guard, args, current_depth, remote, advisor_runtime, None).await
}

pub async fn run_subagent_with_allowed(
    guard: &WorkspaceGuard,
    args: SubagentArgs,
    current_depth: usize,
    remote: Option<RemoteSubagentTarget>,
    advisor_runtime: Option<Arc<AdvisorRuntime>>,
    parent_allowed_tools: Option<Vec<String>>,
) -> anyhow::Result<String> {
    let action = args
        .action
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("run")
        .to_ascii_lowercase();

    match action.as_str() {
        "list" => handle_background_list_jobs().await,
        "primer" => match args.prompt.trim() {
            arg @ ("" | "status" | "show" | "refresh") => primer::command(guard.root(), arg),
            _ => bail!("action \"primer\" accepts prompt 'status', 'show' or 'refresh'"),
        },
        "list_backends" => format_backend_catalog(guard, &args, remote.as_ref()),
        "status" => subagent_status(args.job_id.as_deref()).await,
        "wait" => subagent_wait(args.job_id.as_deref(), args.timeout_ms).await,
        "cancel" => subagent_cancel(args.job_id.as_deref()).await,
        "grant" | "deny" => {
            let request_id = non_empty_opt(args.request_id.as_deref())
                .with_context(|| format!("action \"{action}\" requires request_id"))?;
            subagent_broker::broker().decide(
                &request_id,
                subagent_broker::current_task(),
                guard,
                action == "grant",
            )
        }
        "advise" => handle_advise(guard, &args, current_depth, remote, advisor_runtime).await,
        "run" => {
            if args.dry_run == Some(true) {
                return format_backend_catalog(guard, &args, remote.as_ref());
            }
            if let Some(worker_id) = args
                .worker
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if args.prompt.trim().is_empty() {
                    bail!("subagent prompt cannot be empty");
                }
                if args.scope_grants.as_ref().is_some_and(|g| !g.is_empty()) {
                    bail!("scope_grants cannot be delegated to a remote worker");
                }
                // Roles resolve locally; availability of backends on the worker is unknown, so
                // none is assumed missing (no fallback).
                let (selection, child_advisor) = resolve_remote_prompt(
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
                let target = super::fleet::resolve_fleet_target(None, remote.as_ref());
                let timeout_secs = args
                    .timeout_ms
                    .map(|ms| ms.div_ceil(1000).max(1))
                    .unwrap_or(1800);
                return crate::fleet::ctl::call_fleet_prompt(
                    &target,
                    worker_id,
                    &args.prompt,
                    selection.backend.as_deref(),
                    selection.model.as_deref(),
                    selection.reasoning.as_deref(),
                    timeout_secs,
                    30,
                    child_advisor,
                )
                .await;
            }
            let mut prepared = prepare_run_with_allowed(
                guard,
                &args,
                current_depth,
                remote,
                parent_allowed_tools,
            )?;
            if prepared.remote.is_none()
                && let Some(client) = BrokerClient::from_env()
            {
                // The root staggers and pools; this process only relays.
                prepared.stagger_enabled = false;
                let forwarded_allowed = prepared.config.allowed_tools.clone();
                prepared.forward = Some(Forward {
                    client,
                    spec: args.clone(),
                    workspace_root: guard.root().to_path_buf(),
                    allow_outside: guard.allow_outside(),
                    allowed_tools: forwarded_allowed,
                });
            }
            if args.background == Some(true) {
                return spawn_background_run(prepared).await;
            }
            execute_prepared_run(prepared, None).await
        }
        other => bail!(
            "unknown subagent action `{other}` (expected 'run', 'advise', 'list', 'list_backends', 'status', 'wait', 'cancel', 'grant', 'deny', or 'primer')"
        ),
    }
}

/// A live advisor ACP session kept for the duration of one subagent run (TODO C5).
struct AdvisorSession {
    session: AcpSession,
    buf: Arc<Mutex<String>>,
    collector: tokio::task::JoinHandle<()>,
    label: String,
    calls: usize,
}

impl AdvisorSession {
    async fn close(mut self) {
        self.collector.abort();
        self.session.shutdown().await;
    }
}

impl Drop for AdvisorSession {
    fn drop(&mut self) {
        self.collector.abort();
    }
}

/// Opens the slot's value on first use and returns it afterwards (lazy, single open).
async fn ensure_slot<T, F, Fut>(slot: &mut Option<T>, open: F) -> anyhow::Result<&mut T>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    if slot.is_none() {
        *slot = Some(open().await?);
    }
    Ok(slot.as_mut().expect("slot just filled"))
}

async fn open_advisor_session(
    guard: &WorkspaceGuard,
    policy: &crate::fleet::proto::AdvisorPolicy,
    remote: Option<&RemoteSubagentTarget>,
    current_depth: usize,
) -> anyhow::Result<AdvisorSession> {
    let adv_backend = if let Some(b) = non_empty_opt(policy.backend.as_deref()) {
        parse_backend_name(&b)?
    } else {
        BackendPreset::Agy
    };

    let adv_cfg = HarnessConfig {
        backend: adv_backend,
        custom_cmd: None,
        cwd: guard.root().to_path_buf(),
        permission: PermissionMode::AutoRead,
        allow_agent_tools: false,
        allow_outside_workspace: guard.allow_outside(),
        show_thoughts: false,
        disable_mcp: true,
        model: policy.model.clone(),
        reasoning: policy.reasoning.clone(),
        resume_session: None,
        persist_history: false,
        allowed_tools: None,
    };

    let sub_guard = guard.clone();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let session = if let Some(target) = remote {
        let mut advisor_target = target.clone();
        advisor_target.advisor = None;
        Box::pin(AcpSession::connect_remote_target(
            &advisor_target,
            Some(adv_backend),
            &adv_cfg,
            sub_guard,
            ev_tx,
            false,
            current_depth + 1,
        ))
        .await
        .with_context(|| {
            format!(
                "failed to launch `{adv_backend}` advisor on remote server `{}`",
                target.server_addr
            )
        })?
    } else {
        let extra_env = [(DEPTH_ENV.to_string(), (current_depth + 1).to_string())];
        AcpSession::connect_local_with_env(&adv_cfg, sub_guard, ev_tx, false, &extra_env)
            .await
            .with_context(|| format!("failed to launch `{adv_backend}` advisor"))?
    };

    let active_model = session
        .models()
        .read()
        .await
        .current_model
        .clone()
        .or_else(|| policy.model.clone())
        .unwrap_or_else(|| "default".to_string());

    let buf = Arc::new(Mutex::new(String::new()));
    let buf_clone = Arc::clone(&buf);
    let collector = tokio::spawn(async move {
        while let Some(event) = ev_rx.recv().await {
            if let HarnessEvent::AgentChunk(text) = event {
                buf_clone.lock().await.push_str(&text);
            }
        }
    });

    Ok(AdvisorSession {
        session,
        buf,
        collector,
        label: format!("{adv_backend}/{active_model}"),
        calls: 0,
    })
}

async fn handle_advise(
    guard: &WorkspaceGuard,
    args: &SubagentArgs,
    current_depth: usize,
    remote: Option<RemoteSubagentTarget>,
    advisor_runtime: Option<Arc<AdvisorRuntime>>,
) -> anyhow::Result<String> {
    let Some(ref rt) = advisor_runtime else {
        bail!(
            "Advisor capability is disabled for this subagent (parent did not set advisor=true). Return your findings or blockers directly in your output to the parent agent."
        );
    };
    if !rt.policy.enabled {
        bail!(
            "Advisor capability is disabled for this subagent (parent did not set advisor=true). Return your findings or blockers directly in your output to the parent agent."
        );
    }
    if args.prompt.trim().is_empty() {
        bail!("advisor prompt cannot be empty");
    }

    let max = rt.policy.effective_max_calls();
    let prev = rt
        .used_calls
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
            if cur < max { Some(cur + 1) } else { None }
        })
        .map_err(|_| {
            anyhow::anyhow!(
                "Advisor call budget exhausted ({max}/{max}). Return your findings directly to the parent agent."
            )
        })?;
    let call_num = prev + 1;

    // One advisor ACP session per subagent run: opened lazily here, reused by later
    // advise calls, closed by `AdvisorRuntime::shutdown` / drop when the run ends.
    let mut slot = rt.session.lock().await;
    let adv = ensure_slot(&mut slot, || {
        open_advisor_session(guard, &rt.policy, remote.as_ref(), current_depth)
    })
    .await?;

    adv.buf.lock().await.clear();
    let advisor_prompt = if adv.calls == 0 {
        format!(
            "You are acting as a concise senior technical advisor helping a subagent that got stuck. You have NO tools; give direct, concrete, actionable guidance based on the problem description below. Follow-up questions may arrive in this same conversation.\n\n{}",
            args.prompt
        )
    } else {
        format!(
            "Follow-up question from the same subagent:\n\n{}",
            args.prompt
        )
    };
    adv.calls += 1;
    let label = adv.label.clone();

    let prompt_result =
        tokio::time::timeout(Duration::from_secs(90), adv.session.prompt(&advisor_prompt)).await;

    match prompt_result {
        Err(_) => {
            let _ = adv.session.cancel().await;
            if let Some(dead) = slot.take() {
                dead.close().await;
            }
            bail!("advisor timed out after 90s");
        }
        Ok(Err(err)) => {
            if let Some(dead) = slot.take() {
                dead.close().await;
            }
            Err(err.context(format!("advisor `{label}` failed")))
        }
        Ok(Ok(_stop_reason)) => {
            // Let trailing chunk events reach the collector before reading the buffer.
            let mut last_len = usize::MAX;
            for _ in 0..4 {
                tokio::time::sleep(Duration::from_millis(30)).await;
                let len = adv.buf.lock().await.len();
                if len == last_len {
                    break;
                }
                last_len = len;
            }
            let advice = adv.buf.lock().await.clone();
            Ok(format!(
                "[advisor {label} (call {call_num}/{max})]\n\n{}",
                advice.trim()
            ))
        }
    }
}

/// Role + advisor resolution for a remote (fleet) prompt. Backend availability on the worker
/// is unknown, so no installed-fallback is applied.
#[allow(clippy::too_many_arguments)]
pub fn resolve_remote_prompt(
    role: Option<&str>,
    backend: Option<&str>,
    model: Option<&str>,
    reasoning: Option<&str>,
    advisor: Option<bool>,
    advisor_role: Option<&str>,
    advisor_backend: Option<&str>,
    advisor_model: Option<&str>,
    advisor_max_calls: Option<usize>,
) -> anyhow::Result<(RoleSelection, Option<crate::fleet::proto::AdvisorPolicy>)> {
    let args = SubagentArgs {
        role: role.map(ToString::to_string),
        backend: backend.map(ToString::to_string),
        model: model.map(ToString::to_string),
        reasoning: reasoning.map(ToString::to_string),
        advisor,
        advisor_role: advisor_role.map(ToString::to_string),
        advisor_backend: advisor_backend.map(ToString::to_string),
        advisor_model: advisor_model.map(ToString::to_string),
        advisor_max_calls,
        ..Default::default()
    };
    let selection = select_role(&args, true)?;
    let parent = selection
        .backend
        .as_deref()
        .and_then(|b| parse_backend_name(b).ok())
        .unwrap_or(BackendPreset::Agy);
    let advisor_sel = resolve_advisor_role(&args)?;
    let policy = build_advisor_policy_with(&args, parent, advisor_sel.as_ref());
    Ok((selection, policy))
}

/// Resolves `advisor_role` (if any) to advisor backend/model/reasoning.
fn resolve_advisor_role(args: &SubagentArgs) -> anyhow::Result<Option<RoleSelection>> {
    let Some(role) = non_empty_opt(args.advisor_role.as_deref()) else {
        return Ok(None);
    };
    let settings = crate::settings::load_settings();
    let sel = roles::resolve_role(
        Some(&role),
        args.advisor_backend.as_deref(),
        args.advisor_model.as_deref(),
        None,
        false,
        &settings,
        &roles::backend_command_installed,
    )?;
    Ok((sel.role != roles::ROLE_CUSTOM).then_some(sel))
}

/// Effective upper bound for `timeout_ms`: env override, then settings, then the default.
pub fn effective_max_timeout_ms() -> u64 {
    let from_env = std::env::var(MAX_TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0);
    from_env
        .unwrap_or_else(|| crate::settings::load_settings().max_timeout_ms())
        .max(MIN_TIMEOUT_MS)
}

/// Foreground default: 120 s. Background jobs without an explicit `timeout_ms` run unbounded.
fn resolve_timeout(requested: Option<u64>, background: bool, max_ms: u64) -> Option<u64> {
    match requested {
        Some(ms) => Some(ms.clamp(MIN_TIMEOUT_MS, max_ms.max(MIN_TIMEOUT_MS))),
        None if background => None,
        None => Some(DEFAULT_TIMEOUT_MS.min(max_ms.max(MIN_TIMEOUT_MS))),
    }
}

/// Role resolution for the current call. Remote targets cannot be probed locally, so
/// availability is assumed there.
fn select_role(args: &SubagentArgs, remote_or_worker: bool) -> anyhow::Result<RoleSelection> {
    let settings = crate::settings::load_settings();
    let has_cmd = non_empty_opt(args.cmd.as_deref()).is_some();
    let installed: &dyn Fn(&str) -> bool = if remote_or_worker {
        &|_| true
    } else {
        &roles::backend_command_installed
    };
    roles::resolve_role(
        args.role.as_deref(),
        args.backend.as_deref(),
        args.model.as_deref(),
        args.reasoning.as_deref(),
        has_cmd,
        &settings,
        installed,
    )
}

#[cfg(test)]
fn prepare_run(
    guard: &WorkspaceGuard,
    args: &SubagentArgs,
    current_depth: usize,
    remote: Option<RemoteSubagentTarget>,
) -> anyhow::Result<PreparedRun> {
    prepare_run_with_allowed(guard, args, current_depth, remote, None)
}

fn prepare_run_with_allowed(
    guard: &WorkspaceGuard,
    args: &SubagentArgs,
    current_depth: usize,
    remote: Option<RemoteSubagentTarget>,
    parent_allowed_tools: Option<Vec<String>>,
) -> anyhow::Result<PreparedRun> {
    if args.prompt.trim().is_empty() {
        bail!("subagent prompt cannot be empty");
    }

    let max_depth = parse_env_usize(MAX_DEPTH_ENV).unwrap_or(DEFAULT_MAX_DEPTH);
    if current_depth >= max_depth {
        bail!(
            "subagent recursion depth limit reached (current depth {current_depth} >= max {max_depth})"
        );
    }

    let settings = crate::settings::load_settings();
    let raw_cwd = args.cwd.as_deref().unwrap_or(".");
    let requested_cwd = guard.resolve_existing(raw_cwd)?;
    if !requested_cwd.is_dir() {
        bail!(
            "cwd is not a directory: {}",
            guard.display_rel(&requested_cwd)
        );
    }

    // A child owns its cwd for writing, so a read-only grant cannot become one.
    if !guard.allow_outside() && !guard.can_delegate(&requested_cwd, ScopeAccess::Write) {
        bail!("cwd is only readable for you; a subagent needs write scope on its cwd");
    }

    // C8: optionally open the subagent at the workspace root and pass the sub-directory in the
    // prompt. Trade-offs: the root cwd gives every subagent the same ACP cwd, so the agent's
    // system prompt (which embeds the cwd) is byte-identical and the provider prompt cache can be
    // shared; but the subagent is then sandboxed to the whole workspace rather than the
    // sub-directory (the WorkspaceGuard is the root guard), relative-path resolution relies on
    // the model following the prompt note, and project-level config files (e.g. CLAUDE.md) are
    // picked from the root instead of the sub-directory. Hence default off.
    let (cwd, cwd_note) = if settings.root_cwd_enabled() && requested_cwd != guard.root() {
        let rel = guard.display_rel(&requested_cwd);
        (guard.root().to_path_buf(), Some(rel))
    } else {
        (requested_cwd, None)
    };
    let sub_guard = WorkspaceGuard::with_scope(
        cwd.clone(),
        guard.allow_outside(),
        guard.scope().attenuate(&cwd),
    )?;
    let scope_grants = attenuated_grants(
        guard,
        &cwd,
        args.scope_grants.as_deref().unwrap_or_default(),
    )?;

    let selection = select_role(args, remote.is_some())?;
    let (backend, custom_cmd) = resolve_backend_and_cmd(args, &selection)?;
    let backend_label = backend.to_string();
    let permission = parse_permission_mode(args.permission.as_deref())?;
    let background = args.background == Some(true);
    let timeout_ms = resolve_timeout(args.timeout_ms, background, effective_max_timeout_ms());

    let resume_req = args
        .resume_session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (resume_session, prior_turns, has_resume) = if let Some(raw_id) = resume_req {
        let (resolved_id, cached) = lookup_subagent_session(raw_id);
        (Some(resolved_id), cached, true)
    } else {
        (None, None, false)
    };

    let advisor_sel = resolve_advisor_role(args)?;
    let advisor = build_advisor_policy_with(args, backend, advisor_sel.as_ref());
    // C10: the leading text is constant; the dynamic parts (limits, advisor backend/model)
    // go to a trailing line so the prefix is byte-identical across runs.
    let task = args.prompt.replace("\r\n", "\n");
    let mut prompt = if let Some(ref adv) = advisor {
        let max_calls = adv.effective_max_calls();
        let adv_backend = adv.backend.as_deref().unwrap_or("default");
        let adv_model = adv.model.as_deref().unwrap_or("default");
        format!(
            "{ADVISOR_PROMPT_PREFIX}\n\n{task}\n\n[Advisor limits] up to {max_calls} advise call(s); advisor: {adv_backend}/{adv_model}."
        )
    } else {
        task
    };
    // C14: constant role text in front of the task.
    if let Some(directive) = roles::role_directive(&selection.role) {
        prompt = format!("{directive}\n\n{prompt}");
    }
    if let Some(rel) = &cwd_note {
        prompt.push_str(&format!(
            "\n\n[Working directory] Do this task in `{rel}` (relative to the workspace root, which is your current directory); resolve relative paths against it."
        ));
    }

    let cli_tools = super::Toolset::Cli.harness_tools();
    let child_allowed_tools = match parent_allowed_tools {
        Some(parent) => {
            let normalized: Vec<String> = parent
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            let canonical_parent: Vec<String> = super::HARNESS_TOOL_NAMES
                .iter()
                .copied()
                .filter(|t| normalized.iter().any(|p| p == t))
                .map(str::to_string)
                .collect();
            super::intersect_tools(&cli_tools, &canonical_parent)
        }
        None => cli_tools,
    };

    // `manager` resolves to `designer` for models but keeps its own skill audience.
    let skill_role = match args.role.as_deref().map(roles::split_role_spec) {
        Some((role, _)) if role == "manager" => role,
        _ => selection.role.clone(),
    };
    let skills = Some(
        SkillIndex::load_local(guard.root(), &settings)
            .filtered(&skill_role, Some(&child_allowed_tools)),
    )
    .filter(|index| !index.is_empty())
    .map(Arc::new);

    let config = HarnessConfig {
        backend,
        custom_cmd,
        cwd,
        permission,
        allow_agent_tools: args.allow_agent_tools.unwrap_or(false),
        allow_outside_workspace: guard.allow_outside(),
        show_thoughts: false,
        disable_mcp: false,
        model: selection.model.clone(),
        reasoning: selection.reasoning.clone(),
        resume_session,
        persist_history: false,
        allowed_tools: Some(child_allowed_tools),
    };

    Ok(PreparedRun {
        config,
        sub_guard,
        backend_label,
        prompt,
        prior_turns,
        has_resume,
        timeout_ms,
        next_depth: current_depth + 1,
        requested_model: selection.model.clone(),
        remote,
        advisor,
        selection,
        pool_ttl: Duration::from_secs(settings.session_ttl_secs()),
        stagger_enabled: settings.stagger_enabled(),
        stagger_leader: None,
        primer: primer::for_prompt(guard.root(), settings.primer_enabled()),
        skills,
        parent_task: subagent_broker::current_task(),
        forward: None,
        parent_guard: guard.clone(),
        scope_grants,
        context: subagent_broker::current_escalation_context(),
    })
}

/// Places `block` between the leading role directive (if any) and the rest of `prompt`.
fn insert_after_directive(prompt: &str, directive: Option<&str>, block: &str) -> String {
    let split = directive
        .filter(|d| prompt.starts_with(d))
        .and_then(|d| prompt[d.len()..].strip_prefix("\n\n"));
    match (directive, split) {
        (Some(directive), Some(rest)) => format!("{directive}\n\n{block}{rest}"),
        _ => format!("{block}{prompt}"),
    }
}

fn resolve_backend_and_cmd(
    args: &SubagentArgs,
    selection: &RoleSelection,
) -> anyhow::Result<(BackendPreset, Option<String>)> {
    let custom_cmd = args
        .cmd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let backend = if custom_cmd.is_some() {
        BackendPreset::Custom
    } else {
        parse_backend_name(selection.backend.as_deref().unwrap_or("agy"))?
    };
    Ok((backend, custom_cmd))
}

const PROGRESS_DELTA_FLUSH_INTERVAL: Duration = Duration::from_millis(250);
const PROGRESS_DELTA_FLUSH_BYTES: usize = 256;
const PROGRESS_MAX_TEXT_BYTES: usize = 512;

fn now_ts_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn clamp_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

struct ProgressEmitter {
    tx: mpsc::Sender<BrokerProgress>,
    task_id: u64,
    depth: u32,
    delta_buf: String,
    delta_since: Option<tokio::time::Instant>,
}

impl ProgressEmitter {
    fn new(tx: mpsc::Sender<BrokerProgress>, task_id: u64, depth: usize) -> Self {
        Self {
            tx,
            task_id,
            depth: u32::try_from(depth).unwrap_or(u32::MAX),
            delta_buf: String::new(),
            delta_since: None,
        }
    }

    fn flush_deadline(&self) -> Option<tokio::time::Instant> {
        if self.delta_buf.is_empty() {
            return None;
        }
        self.delta_since
            .map(|since| since + PROGRESS_DELTA_FLUSH_INTERVAL)
    }

    fn emit(
        &self,
        kind: &str,
        tool: Option<String>,
        summary: Option<String>,
        text: Option<String>,
        is_error: bool,
    ) {
        let progress = BrokerProgress {
            task_id: self.task_id,
            depth: self.depth,
            ts_ms: now_ts_ms(),
            kind: kind.to_string(),
            tool,
            summary: summary.map(|s| clamp_utf8_bytes(&s, PROGRESS_MAX_TEXT_BYTES)),
            text: text.map(|s| clamp_utf8_bytes(&s, PROGRESS_MAX_TEXT_BYTES)),
            is_error,
        };
        // Never block the collector on a slow consumer; drop if bounded channel is full.
        let _ = self.tx.try_send(progress);
    }

    fn push_text_delta(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        if self.delta_buf.is_empty() {
            self.delta_since = Some(tokio::time::Instant::now());
        }
        self.delta_buf.push_str(chunk);
        if self.delta_buf.len() >= PROGRESS_DELTA_FLUSH_BYTES
            || self
                .delta_since
                .is_some_and(|t| t.elapsed() >= PROGRESS_DELTA_FLUSH_INTERVAL)
        {
            self.flush_text_delta();
        }
    }

    fn flush_text_delta(&mut self) {
        if self.delta_buf.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.delta_buf);
        self.delta_since = None;
        self.emit("text_delta", None, None, Some(text), false);
    }
}

/// Collects subagent events until told to stop, then hands the channel back so a pooled
/// session can keep using it.
async fn collect_events(
    mut rx: mpsc::UnboundedReceiver<HarnessEvent>,
    collected: Arc<Mutex<CollectedSubagentEvents>>,
    bg: Option<Arc<BackgroundSubagentJob>>,
    gate: Option<Arc<StaggerGate>>,
    mut progress: Option<ProgressEmitter>,
    mut approvals: Approvals,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) -> mpsc::UnboundedReceiver<HarnessEvent> {
    loop {
        let flush_deadline = progress.as_ref().and_then(ProgressEmitter::flush_deadline);
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(HarnessEvent::PermissionPrompt(pending)) => approvals.escalate(pending),
                Some(event) => {
                    handle_collected_event(
                        event,
                        &collected,
                        bg.as_deref(),
                        gate.as_deref(),
                        progress.as_mut(),
                    )
                    .await;
                }
                None => {
                    if let Some(p) = progress.as_mut() {
                        p.flush_text_delta();
                    }
                    break;
                }
            },
            _ = async {
                match flush_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if let Some(p) = progress.as_mut() {
                    p.flush_text_delta();
                }
            },
            _ = &mut stop => {
                while let Ok(event) = rx.try_recv() {
                    // A prompt arriving after the turn is dropped, which rejects it.
                    handle_collected_event(
                        event,
                        &collected,
                        bg.as_deref(),
                        gate.as_deref(),
                        progress.as_mut(),
                    )
                    .await;
                }
                if let Some(p) = progress.as_mut() {
                    p.flush_text_delta();
                }
                break;
            }
        }
    }
    rx
}

/// Answers the permission prompts of a running subagent through its escalation route.
/// Dropping it (the run ended) withdraws whatever is still pending, which rejects the prompt.
struct Approvals {
    binding: EscalationBinding,
    tasks: tokio::task::JoinSet<()>,
}

impl Approvals {
    fn new(binding: EscalationBinding) -> Self {
        Self {
            binding,
            tasks: tokio::task::JoinSet::new(),
        }
    }

    fn escalate(&mut self, mut pending: PendingPermission) {
        while self.tasks.try_join_next().is_some() {}
        if self.binding.context.is_none() {
            let _ = pending.reply.send(PermissionDecision::Reject);
            return;
        }
        let binding = self.binding.clone();
        self.tasks.spawn(async move {
            let request = EscalationRequest::new(
                binding.task_id,
                binding.depth,
                EscalationKind::Tool {
                    title: pending.title.clone(),
                    summary: pending.summary.clone(),
                    args_hash: subagent_broker::sha256_hex(pending.input.to_string().as_bytes()),
                },
                "",
            );
            let broker = subagent_broker::broker();
            let decision = tokio::select! {
                decision = broker.escalate(&binding, request) => decision,
                _ = pending.reply.closed() => return,
            };
            let reply = match decision {
                EscalationDecision::Grant { .. } => pending
                    .options
                    .iter()
                    .find(|o| o.kind == "allow_once")
                    .or_else(|| {
                        pending
                            .options
                            .iter()
                            .find(|o| !o.kind.starts_with("reject") && o.kind != "allow_always")
                    })
                    .map_or(PermissionDecision::Reject, |o| {
                        PermissionDecision::SelectOption(o.option_id.clone())
                    }),
                _ => PermissionDecision::Reject,
            };
            let _ = pending.reply.send(reply);
        });
    }
}

/// Revokes the grants of one run when it ends, however it ends.
struct TaskGrants {
    guard: WorkspaceGuard,
    task: String,
}

impl Drop for TaskGrants {
    fn drop(&mut self) {
        self.guard.scope().end_task(&self.task);
    }
}

async fn handle_collected_event(
    event: HarnessEvent,
    collected: &Mutex<CollectedSubagentEvents>,
    bg: Option<&BackgroundSubagentJob>,
    gate: Option<&StaggerGate>,
    progress: Option<&mut ProgressEmitter>,
) {
    match event {
        HarnessEvent::AgentChunk(text) => {
            if let Some(g) = gate {
                g.signal();
            }
            collected.lock().await.agent_output.push_str(&text);
            if let Some(job) = bg {
                job.live_output.lock().await.push_str(&text);
            }
            if let Some(p) = progress {
                p.push_text_delta(&text);
            }
        }
        HarnessEvent::BlockedBuiltinTool { title } => {
            collected.lock().await.blocked_tools.push(title);
        }
        HarnessEvent::ToolCall { title, status, .. } => {
            if let Some(p) = progress {
                p.flush_text_delta();
                p.emit(
                    "tool_start",
                    Some(title),
                    (!status.is_empty()).then_some(status),
                    None,
                    false,
                );
            }
        }
        HarnessEvent::HarnessToolExecuted {
            name,
            summary,
            is_error,
        } => {
            let tag = if is_error { "err" } else { "ok" };
            let entry = if summary.is_empty() {
                format!("{name}[{tag}]")
            } else {
                format!("{name}[{tag}]: {summary}")
            };
            collected.lock().await.executed_tools.push(entry.clone());
            if let Some(job) = bg {
                job.live_tools.lock().await.push(entry);
            }
            if let Some(p) = progress {
                p.flush_text_delta();
                p.emit(
                    "tool_end",
                    Some(name),
                    (!summary.is_empty()).then_some(summary),
                    None,
                    is_error,
                );
            }
        }
        HarnessEvent::Status(msg) => {
            if let Some(p) = progress {
                p.flush_text_delta();
                p.emit("status", None, None, Some(msg), false);
            }
        }
        HarnessEvent::Error(err) => {
            collected.lock().await.errors.push(err.clone());
            if let Some(p) = progress {
                p.flush_text_delta();
                p.emit("error", None, None, Some(err), true);
            }
        }
        HarnessEvent::ThoughtChunk(_)
        | HarnessEvent::ToolUpdate { .. }
        | HarnessEvent::PermissionPrompt(_) => {}
    }
}

async fn finish_collector(
    stop_tx: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<mpsc::UnboundedReceiver<HarnessEvent>>,
) -> Option<mpsc::UnboundedReceiver<HarnessEvent>> {
    let _ = stop_tx.send(());
    let abort = task.abort_handle();
    match tokio::time::timeout(Duration::from_millis(500), task).await {
        Ok(Ok(rx)) => Some(rx),
        _ => {
            abort.abort();
            None
        }
    }
}

/// Runs a request received by the root broker, which has already admitted it.
pub(crate) async fn run_forwarded(
    run: ForwardedRun,
) -> (anyhow::Result<String>, crate::acp::TokenUsage) {
    let mut used = crate::acp::TokenUsage::default();
    let broker = subagent_broker::broker();
    // A forwarded run stays attenuated by the task that asked for it.
    let parent = broker
        .task(run.task_id)
        .and_then(|t| t.parent)
        .and_then(|p| broker.task_binding(p));
    let inherited = parent
        .as_ref()
        .and_then(|b| b.guard.as_ref())
        .filter(|g| g.can_delegate(&run.workspace_root, ScopeAccess::Write));
    let guard = match inherited {
        Some(g) => WorkspaceGuard::with_scope(
            run.workspace_root.clone(),
            run.allow_outside,
            g.scope().attenuate(&run.workspace_root),
        ),
        None => WorkspaceGuard::new(run.workspace_root.clone(), run.allow_outside),
    };
    let prepared = guard.and_then(|guard| {
        prepare_run_with_allowed(&guard, &run.spec, run.depth, None, run.allowed_tools)
    });
    let result = match prepared {
        Ok(mut prepared) => {
            prepared.parent_task = None;
            if let Some(context) = parent.and_then(|b| b.context) {
                prepared.context = Some(context);
            }
            execute_admitted(prepared, None, run.task_id, run.progress_tx, &mut used).await
        }
        Err(err) => Err(err),
    };
    (result, used)
}

/// Forwards to the root broker when nested, otherwise admits through the local one (C13).
async fn execute_prepared_run(
    mut prepared: PreparedRun,
    bg_job: Option<Arc<BackgroundSubagentJob>>,
) -> anyhow::Result<String> {
    if let Some(fwd) = prepared.forward.take() {
        let depth = prepared.next_depth - 1;
        match fwd
            .client
            .run_with_allowed(
                &fwd.spec,
                &fwd.workspace_root,
                fwd.allow_outside,
                depth,
                fwd.allowed_tools.as_deref(),
            )
            .await
        {
            Ok((output, _usage)) => return Ok(output),
            Err(ForwardError::Failed(err)) => return Err(err),
            Err(ForwardError::Unreachable(err)) => eprintln!(
                "[broker] warning: {} unreachable ({err}); running the subagent locally",
                fwd.client.sock.display()
            ),
        }
    }
    let ticket = subagent_broker::broker()
        .admit(prepared.parent_task, prepared.next_depth - 1)
        .await?;
    let mut used = crate::acp::TokenUsage::default();
    let cancelled = ticket.cancelled();
    let result = tokio::select! {
        result = execute_admitted(prepared, bg_job, ticket.id(), None, &mut used) => result,
        _ = cancelled => bail!("subagent task was cancelled with its parent"),
    };
    ticket.finish(used).await;
    result
}

async fn execute_admitted(
    prepared: PreparedRun,
    bg_job: Option<Arc<BackgroundSubagentJob>>,
    task_id: u64,
    progress_tx: Option<mpsc::Sender<BrokerProgress>>,
    used: &mut crate::acp::TokenUsage,
) -> anyhow::Result<String> {
    // Releases followers of a stagger gate when this run produced output, ended or was aborted.
    let stagger_gate = prepared.stagger_leader.clone();
    let _gate_guard = stagger_gate.clone().map(GateGuard);

    let meta = RunMeta {
        role: prepared.selection.role.clone(),
        reasoning: prepared.config.reasoning.clone(),
        note: prepared.selection.note.clone(),
    };
    // C6: only local, preset-backend, advisor-less sessions are parked (a pooled advisor runtime
    // would carry its used-call budget over to the next turn).
    let poolable = prepared.remote.is_none()
        && prepared.config.custom_cmd.is_none()
        && prepared.advisor.is_none()
        && !prepared.pool_ttl.is_zero();
    let canonical_tools = prepared.config.canonical_allowed_tools();
    let key_for = |session_id: &str| {
        subagent_pool::pool_key(
            &prepared.backend_label,
            prepared.config.model.as_deref(),
            prepared.config.reasoning.as_deref(),
            &prepared.config.cwd,
            &prepared.config.permission.to_string(),
            prepared.config.allow_agent_tools,
            canonical_tools.as_deref(),
            // Keeps a parked guard from being reused under a different parent.
            &format!(
                "{}:{}",
                prepared.parent_guard.root().display(),
                prepared.parent_guard.allow_outside()
            ),
            session_id,
        )
    };
    let pooled = if poolable && prepared.has_resume {
        prepared
            .config
            .resume_session
            .as_deref()
            .and_then(|sid| subagent_pool::session_pool().take(&key_for(sid)))
    } else {
        None
    };
    // The process may be full by now; then resume through a fresh session instead.
    let pooled = match pooled {
        Some(mut p) => {
            if p.session.unpark() {
                Some(p)
            } else {
                p.session.shutdown().await;
                None
            }
        }
        None => None,
    };
    let from_pool = pooled.is_some();

    let (sub_events_tx, fresh_rx) = mpsc::unbounded_channel();
    let (mut session, mut sub_events_rx) = if let Some(p) = pooled {
        (p.session, p.events)
    } else {
        let session = if let Some(mut target) = prepared.remote.clone()
            && prepared.config.custom_cmd.is_none()
        {
            target.advisor = prepared.advisor.clone();
            Box::pin(AcpSession::connect_remote_target(
                &target,
                Some(prepared.config.backend),
                &prepared.config,
                prepared.sub_guard.clone(),
                sub_events_tx,
                false,
                prepared.next_depth,
            ))
            .await
            .with_context(|| {
                format!(
                    "failed to launch `{}` subagent on remote server `{}`",
                    prepared.backend_label, target.server_addr
                )
            })?
        } else {
            let mut extra_env = vec![(DEPTH_ENV.to_string(), prepared.next_depth.to_string())];
            extra_env.extend(subagent_broker::child_env(
                &prepared.sub_guard,
                Some(task_id),
                prepared.next_depth,
            ));
            if prepared.context.is_some() || bg_job.is_some() {
                extra_env.push((
                    MCP_EXTRA_TOOLS_ENV.to_string(),
                    SCOPE_REQUEST_TOOL.to_string(),
                ));
            }
            // C11/C12: reuse a warm process when one has a free session slot.
            subagent_broker::with_escalation_context(
                prepared.context.clone(),
                crate::skills::with_skill_index(
                    prepared.skills.clone(),
                    AcpSession::connect_pooled(
                        &prepared.config,
                        prepared.sub_guard.clone(),
                        sub_events_tx,
                        &extra_env,
                        prepared.advisor.clone(),
                        prepared.primer.as_ref(),
                    ),
                ),
            )
            .await
            .with_context(|| format!("failed to launch `{}` subagent", prepared.backend_label))?
        };
        (session, fresh_rx)
    };

    if !from_pool {
        if let Some(model_err) = session.model_selection_error().map(str::to_string) {
            session.shutdown().await;
            bail!(
                "subagent `{}` failed to select requested model: {model_err}",
                prepared.backend_label
            );
        }
        if let Some(reasoning_err) = session.reasoning_selection_error().map(str::to_string) {
            session.shutdown().await;
            bail!(
                "subagent `{}` failed to select requested reasoning: {reasoning_err}",
                prepared.backend_label
            );
        }
    }

    if prepared.has_resume && !from_pool {
        let native_loaded = session.resumed_mode() == Some("native session/load")
            && prepared
                .config
                .resume_session
                .as_deref()
                .is_none_or(|req| req == session.session_id());
        if !native_loaded && prepared.prior_turns.is_none() {
            session.shutdown().await;
            bail!(
                "subagent resume_session `{}` was not found (neither in subagent session cache nor on `{}` ACP server)",
                prepared.config.resume_session.as_deref().unwrap_or(""),
                prepared.backend_label
            );
        }
    }

    session.mark_subagent();
    session.set_broker_task(task_id);
    // Only a background parent is free to answer; a foreground one is blocked on this run.
    let parent_decider = bg_job.as_ref().map(|job| {
        job.task_id.store(task_id, Ordering::SeqCst);
        let job = Arc::clone(job);
        ParentDecider {
            task: prepared.parent_task,
            notify: Arc::new(move |_| job.notify.notify_waiters()),
        }
    });
    let mut binding = EscalationBinding::subagent(
        task_id,
        u32::try_from(prepared.next_depth.saturating_sub(1)).unwrap_or(u32::MAX),
        session.guard().clone(),
        prepared.parent_guard.clone(),
        parent_decider,
        prepared.context.clone(),
    );
    // A nested harness hears about escalations through its progress stream.
    if let (Some(parent), Some(tx)) = (binding.parent.as_mut(), progress_tx.clone()) {
        let local = Arc::clone(&parent.notify);
        parent.notify = Arc::new(move |note: BrokerProgress| {
            let _ = tx.try_send(note.clone());
            local(note);
        });
    }
    session.set_escalation(binding.clone());
    subagent_broker::broker().bind_task(task_id, binding.clone());
    let _task_grants = TaskGrants {
        guard: session.guard().clone(),
        task: format!("task-{task_id}"),
    };
    for spec in &prepared.scope_grants {
        let mut spec = spec.clone();
        spec.task_id = format!("task-{task_id}");
        let inserted = spec
            .to_grant(Instant::now())
            .and_then(|g| session.guard().scope().insert(g));
        if let Err(err) = inserted {
            session.shutdown().await;
            return Err(err.context("failed to delegate scope_grants"));
        }
    }
    // A pooled, forked or natively loaded session already carries the primer.
    if !from_pool
        && !session.forked()
        && session.resumed_mode() != Some("native session/load")
        && let Some(p) = &prepared.primer
    {
        session.set_primer(primer::prompt_block(p));
    }
    let usage_before = session.usage_stats().total;

    let agent_name = session.agent_name().to_string();
    let session_id = session.session_id().to_string();
    let active_model = session
        .models()
        .read()
        .await
        .current_model
        .clone()
        .or(prepared.requested_model.clone())
        .unwrap_or_else(|| "default".to_string());

    if let Some(job) = &bg_job {
        *job.model.lock().unwrap() = active_model.clone();
        *job.session_id.lock().unwrap() = Some(session_id.clone());
    }

    // The index goes after the primer and role directive, never into the shared primer. Pooled
    // and natively loaded sessions have already seen it; forked ones have not.
    let task_prompt = match &prepared.skills {
        Some(index)
            if !from_pool
                && session.has_skill_read()
                && session.resumed_mode() != Some("native session/load") =>
        {
            session.set_skill_index(Arc::clone(index), String::new());
            insert_after_directive(
                &prepared.prompt,
                roles::role_directive(&prepared.selection.role),
                &crate::skills::render_index(index, &prepared.prompt),
            )
        }
        _ => prepared.prompt.clone(),
    };

    // A pooled session still holds the conversation natively: no replay needed.
    let effective_prompt = if prepared.has_resume
        && !from_pool
        && session.resumed_mode() != Some("native session/load")
        && let Some(turns) = &prepared.prior_turns
    {
        let replay = format_subagent_replay(
            turns,
            crate::settings::load_settings().replay_subagent_chars(),
        );
        if replay.is_empty() {
            task_prompt
        } else {
            format!("{replay}{task_prompt}")
        }
    } else {
        task_prompt
    };

    // Defense-in-depth: drain any pre-prompt buffered events (e.g. session/load replay)
    // before collecting output for the new turn.
    while sub_events_rx.try_recv().is_ok() {}

    let collected = Arc::new(Mutex::new(CollectedSubagentEvents::default()));
    let progress = progress_tx
        .map(|tx| ProgressEmitter::new(tx, task_id, prepared.next_depth.saturating_sub(1)));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let collector_task = tokio::spawn(collect_events(
        sub_events_rx,
        Arc::clone(&collected),
        bg_job.clone(),
        stagger_gate,
        progress,
        Approvals::new(binding),
        stop_rx,
    ));

    let started = Instant::now();
    let prompt_fut = session.prompt(&effective_prompt);
    let prompt_result = match prepared.timeout_ms {
        Some(ms) => tokio::time::timeout(Duration::from_millis(ms), prompt_fut).await,
        None => Ok(prompt_fut.await),
    };

    match prompt_result {
        Err(_) => {
            *used = session.usage_stats().total.since(&usage_before);
            let _ = session.cancel().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            session.discard_process();
            session.shutdown().await;
            drop(session);
            let _ = finish_collector(stop_tx, collector_task).await;

            let timeout_ms = prepared.timeout_ms.unwrap_or(0);
            let elapsed_ms = started.elapsed().as_millis();
            let snapshot = collected.lock().await;
            let formatted = format_subagent_output(
                &prepared.backend_label,
                &agent_name,
                &active_model,
                &session_id,
                &format!("timeout({timeout_ms}ms)"),
                elapsed_ms,
                &meta,
                &snapshot,
            );
            bail!("subagent timed out after {timeout_ms} ms\n{formatted}");
        }
        Ok(Err(err)) => {
            *used = session.usage_stats().total.since(&usage_before);
            tokio::time::sleep(Duration::from_millis(20)).await;
            session.discard_process();
            session.shutdown().await;
            drop(session);
            let _ = finish_collector(stop_tx, collector_task).await;

            let elapsed_ms = started.elapsed().as_millis();
            let snapshot = collected.lock().await;
            if snapshot.agent_output.trim().is_empty() && snapshot.errors.is_empty() {
                return Err(err.context(format!("subagent `{}` failed", prepared.backend_label)));
            }
            let formatted = format_subagent_output(
                &prepared.backend_label,
                &agent_name,
                &active_model,
                &session_id,
                "error",
                elapsed_ms,
                &meta,
                &snapshot,
            );
            bail!(
                "subagent `{}` failed: {err:#}\n{formatted}",
                prepared.backend_label
            );
        }
        Ok(Ok(stop_reason)) => {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let events = finish_collector(stop_tx, collector_task).await;

            let elapsed_ms = started.elapsed().as_millis();
            let turn_usage = session.usage_stats().total.since(&usage_before);
            *used = turn_usage;
            usage::tracker().set_role(&session_id, &meta.role);
            let output = {
                let snapshot = collected.lock().await;
                record_subagent_turn(
                    &session_id,
                    prepared.prior_turns.clone(),
                    &prepared.prompt,
                    snapshot.agent_output.trim(),
                );
                let turns = worker_turns(&session_id);
                if let Some(job) = &bg_job {
                    job.turns.store(turns, Ordering::Relaxed);
                }
                let formatted = format_subagent_output(
                    &prepared.backend_label,
                    &agent_name,
                    &active_model,
                    &session_id,
                    &stop_reason,
                    elapsed_ms,
                    &meta,
                    &snapshot,
                );
                add_worker_stats(&formatted, turns, &turn_usage)
            };

            match events {
                Some(events) if poolable && !session_id.is_empty() => {
                    session.shutdown_advisor().await;
                    session.park();
                    subagent_pool::session_pool()
                        .put(
                            key_for(&session_id),
                            PooledSession { session, events },
                            prepared.pool_ttl,
                        )
                        .await;
                }
                _ => {
                    session.shutdown().await;
                    drop(session);
                }
            }
            Ok(output)
        }
    }
}

async fn spawn_background_run(mut prepared: PreparedRun) -> anyhow::Result<String> {
    let job_num = NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed);
    let job_id = format!("sub_{job_num}");
    let backend_label = prepared.backend_label.clone();
    let initial_model = prepared
        .requested_model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "default".to_string());

    // C7: same backend/model/cwd launched close together -> only the first one starts right
    // away; the others wait for its first output chunk (or STAGGER_TIMEOUT) so that they hit a
    // warm provider prompt cache instead of all writing it concurrently.
    let mut follower_gate: Option<Arc<StaggerGate>> = None;
    if prepared.stagger_enabled && prepared.remote.is_none() {
        let key = format!(
            "{}|{}|{}|{}",
            prepared.backend_label,
            prepared.config.model.as_deref().unwrap_or(""),
            prepared.config.reasoning.as_deref().unwrap_or(""),
            prepared.config.cwd.display()
        );
        match subagent_pool::stagger_registry().register(&key) {
            StaggerRole::Leader(g) => prepared.stagger_leader = Some(g),
            StaggerRole::Follower(g) => follower_gate = Some(g),
            StaggerRole::Immediate => {}
        }
    }

    let job = Arc::new(BackgroundSubagentJob {
        id: job_id.clone(),
        backend: backend_label.clone(),
        role: prepared.selection.role.clone(),
        reasoning: prepared.config.reasoning.clone(),
        model: std::sync::Mutex::new(initial_model),
        session_id: std::sync::Mutex::new(None),
        started: Instant::now(),
        finished: std::sync::Mutex::new(None),
        status: RwLock::new(JobStatus::Running),
        notify: Arc::new(Notify::new()),
        abort_handle: std::sync::Mutex::new(None),
        live_tools: Mutex::new(Vec::new()),
        live_output: Mutex::new(String::new()),
        turns: AtomicUsize::new(0),
        task_id: AtomicU64::new(0),
    });
    let label = job.label();
    let note = prepared.selection.note.clone();

    subagent_jobs()
        .lock()
        .await
        .insert(job_id.clone(), Arc::clone(&job));

    let job_for_task = Arc::clone(&job);
    let handle = tokio::spawn(async move {
        if let Some(gate) = follower_gate {
            gate.wait(subagent_pool::STAGGER_TIMEOUT).await;
        }
        let result = execute_prepared_run(prepared, Some(Arc::clone(&job_for_task))).await;
        {
            let mut status = job_for_task.status.write().await;
            if matches!(*status, JobStatus::Running) {
                *status = match result {
                    Ok(output) => JobStatus::Completed(output),
                    Err(err) => JobStatus::Failed(format!("{err:#}")),
                };
                *job_for_task.finished.lock().unwrap() = Some(Instant::now());
            }
        }
        job_for_task.notify.notify_waiters();
    });

    *job.abort_handle.lock().unwrap() = Some(handle.abort_handle());

    let note_line = note.map(|n| format!("\nnote: {n}")).unwrap_or_default();
    let reasoning = job.reasoning.as_deref().unwrap_or("default");
    let model = job.model.lock().unwrap().clone();
    Ok(format!(
        "[subagent background job_id={job_id} backend={backend_label} role={} model={model} reasoning={reasoning} label={label} status=running]{note_line}\nUse subagent with action=\"status\" or action=\"wait\" and job_id=\"{job_id}\".",
        job.role
    ))
}

async fn subagent_status(job_id: Option<&str>) -> anyhow::Result<String> {
    let needle = job_id.map(str::trim).filter(|s| !s.is_empty());
    if let Some(id) = needle {
        let job = get_background_job(id).await?;
        return Ok(format_single_job_status(&job).await);
    }

    handle_background_list_jobs().await
}

async fn handle_background_list_jobs() -> anyhow::Result<String> {
    let jobs: Vec<Arc<BackgroundSubagentJob>> = {
        let map = subagent_jobs().lock().await;
        let mut list: Vec<(u64, Arc<BackgroundSubagentJob>)> = map
            .values()
            .map(|j| (parse_job_num(&j.id), Arc::clone(j)))
            .collect();
        list.sort_by_key(|(num, _)| *num);
        list.into_iter().map(|(_, j)| j).collect()
    };

    if jobs.is_empty() {
        return Ok("[subagent jobs] No background subagent jobs.".to_string());
    }

    let mut lines = vec!["[subagent jobs]".to_string()];
    for job in jobs {
        let model = job.model.lock().unwrap().clone();
        let label = job.label();
        let status_label = job.status.read().await.label();
        let tools_count = job.live_tools.lock().await.len();
        let elapsed_ms = job.elapsed_ms();
        let escalations = pending_escalation_lines(&job);
        lines.push(format!(
            "- job_id={} role={} backend={} model={} label={} status={} elapsed={}ms tools={} turns={}",
            job.id,
            job.role,
            job.backend,
            model,
            label,
            status_label,
            elapsed_ms,
            tools_count,
            job.turns.load(Ordering::Relaxed)
        ));
        lines.extend(escalations);
    }
    Ok(lines.join("\n"))
}

async fn subagent_wait(job_id: Option<&str>, timeout_ms: Option<u64>) -> anyhow::Result<String> {
    let id = job_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("action \"wait\" requires job_id"))?;
    let job = get_background_job(id).await?;

    let wait_ms = timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, effective_max_timeout_ms());
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);

    loop {
        match job.status.read().await.clone() {
            JobStatus::Completed(output) => return Ok(output),
            JobStatus::Failed(err) => bail!("{err}"),
            JobStatus::Cancelled => return Ok(format_single_job_status(&job).await),
            // The child is waiting on the caller: hand control back to it.
            JobStatus::Running if !pending_escalation_lines(&job).is_empty() => {
                return Ok(format_single_job_status(&job).await);
            }
            JobStatus::Running => {}
        }

        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(format_single_job_status(&job).await);
        }

        let remaining = deadline - now;
        let slice = remaining.min(Duration::from_millis(250));
        tokio::select! {
            _ = job.notify.notified() => {}
            _ = tokio::time::sleep(slice) => {}
        }
    }
}

async fn subagent_cancel(job_id: Option<&str>) -> anyhow::Result<String> {
    let id = job_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("action \"cancel\" requires job_id"))?;
    let job = get_background_job(id).await?;

    let was_running = {
        let mut status = job.status.write().await;
        if matches!(*status, JobStatus::Running) {
            *status = JobStatus::Cancelled;
            *job.finished.lock().unwrap() = Some(Instant::now());
            true
        } else {
            false
        }
    };

    if was_running {
        if let Some(handle) = job.abort_handle.lock().unwrap().take() {
            handle.abort();
        }
        job.notify.notify_waiters();
    }

    Ok(format_single_job_status(&job).await)
}

async fn get_background_job(id: &str) -> anyhow::Result<Arc<BackgroundSubagentJob>> {
    subagent_jobs()
        .lock()
        .await
        .get(id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("unknown background subagent job_id `{id}`"))
}

async fn format_single_job_status(job: &BackgroundSubagentJob) -> String {
    let model = job.model.lock().unwrap().clone();
    let session_id = job.session_id.lock().unwrap().clone();
    let status = job.status.read().await.clone();
    let tools = job.live_tools.lock().await.clone();
    let live_out = job.live_output.lock().await.clone();
    let elapsed_ms = job.elapsed_ms();

    let session_part = session_id
        .as_deref()
        .map(|s| format!(" session={s}"))
        .unwrap_or_default();
    let label = job.label();
    let reasoning = job.reasoning.as_deref().unwrap_or("default");
    let mut out = format!(
        "[subagent job_id={} backend={} role={} model={} reasoning={reasoning} label={label} status={} elapsed={}ms{session_part}]",
        job.id,
        job.backend,
        job.role,
        model,
        status.label(),
        elapsed_ms
    );

    for line in pending_escalation_lines(job) {
        out.push('\n');
        out.push_str(&line);
    }

    if !tools.is_empty() {
        out.push_str("\ntools: ");
        out.push_str(&tools.join("; "));
    }

    match status {
        JobStatus::Completed(full) => {
            out.push_str("\n\n");
            out.push_str(&full);
        }
        JobStatus::Failed(err) => {
            out.push_str("\nerror: ");
            out.push_str(&err);
            let trimmed = live_out.trim();
            if !trimmed.is_empty() {
                out.push_str("\n\n");
                out.push_str(trimmed);
            }
        }
        JobStatus::Running | JobStatus::Cancelled => {
            let trimmed = live_out.trim();
            if !trimmed.is_empty() {
                out.push_str("\n\n");
                out.push_str(trimmed);
            }
        }
    }

    out
}

/// L1 requests of a background job that its parent agent still has to answer.
fn pending_escalation_lines(job: &BackgroundSubagentJob) -> Vec<String> {
    let task = job.task_id.load(Ordering::SeqCst);
    if task == 0 {
        return Vec::new();
    }
    subagent_broker::broker()
        .pending_escalations(task)
        .into_iter()
        .filter_map(|p| {
            let req = p.request;
            let EscalationKind::Scope {
                path_canon, access, ..
            } = &req.kind
            else {
                return None;
            };
            let access = match access {
                ScopeAccess::Read => "read",
                ScopeAccess::Write => "write",
            };
            Some(format!(
                "pending escalation request_id={} access={access} path={path_canon:?} untrusted_reason={:?} (answer with subagent action=\"grant\" or \"deny\")",
                req.request_id, req.reason
            ))
        })
        .collect()
}

fn parse_job_num(id: &str) -> u64 {
    id.strip_prefix("sub_")
        .and_then(|rest| rest.parse::<u64>().ok())
        .unwrap_or(u64::MAX)
}

fn collect_family_aliases(
    primary: &dyn crate::backends::BackendProvider,
    all: &[&'static dyn crate::backends::BackendProvider],
) -> (Vec<&'static str>, Vec<&'static str>) {
    let mut aliases: Vec<&'static str> = Vec::new();
    let mut secondary_ids: Vec<&'static str> = Vec::new();
    let primary_models = primary.default_models();

    for &alias in primary.aliases() {
        if alias != primary.id() && !aliases.contains(&alias) {
            aliases.push(alias);
        }
    }

    for &other in all {
        if other.id() == primary.id() {
            continue;
        }
        let same_family = other.default_models().len() == primary_models.len()
            && other
                .default_models()
                .iter()
                .zip(primary_models.iter())
                .all(|(a, b)| a.id == b.id);
        if !same_family {
            continue;
        }
        secondary_ids.push(other.id());
        if !aliases.contains(&other.id()) {
            aliases.push(other.id());
        }
        for &alias in other.aliases() {
            if alias != primary.id() && !aliases.contains(&alias) {
                aliases.push(alias);
            }
        }
    }

    (aliases, secondary_ids)
}

fn format_backend_catalog(
    guard: &WorkspaceGuard,
    args: &SubagentArgs,
    remote: Option<&RemoteSubagentTarget>,
) -> anyhow::Result<String> {
    let header = match remote {
        Some(target) => format!("[subagent backends (remote: {})]", target.server_addr),
        None => "[subagent backends]".to_string(),
    };
    let mut lines = vec![header];
    let all = crate::backends::all_backends();
    let mut alias_notes: Vec<String> = Vec::new();
    for provider in crate::backends::picker_backends() {
        let (aliases, secondary_ids) = collect_family_aliases(provider, &all);
        for sec in secondary_ids {
            alias_notes.push(format!("{sec} -> alias of {}", provider.id()));
        }
        let alias_suffix = if aliases.is_empty() {
            String::new()
        } else {
            format!(" [aliases: {}]", aliases.join(", "))
        };
        if let Some(target) = remote {
            lines.push(format!(
                "- {} ({}){}: mode: remote server ({})",
                provider.id(),
                provider.display_name(),
                alias_suffix,
                target.server_addr
            ));
        } else {
            let (cmd_str, installed) = match provider.resolve_command() {
                Ok((prog, cmd_args)) => {
                    let full = format_command_line(&prog, &cmd_args);
                    let ok = is_program_installed(&prog);
                    (full, if ok { "yes" } else { "no" })
                }
                Err(err) => (format!("(unresolved: {err})"), "no"),
            };
            lines.push(format!(
                "- {} ({}){}: command=`{}` installed: {}",
                provider.id(),
                provider.display_name(),
                alias_suffix,
                cmd_str,
                installed
            ));
        }
        let models: Vec<String> = provider
            .default_models()
            .iter()
            .map(|m| format!("{} — {}", m.id, m.name))
            .collect();
        if models.is_empty() {
            lines.push("  models: (none)".to_string());
        } else {
            lines.push(format!("  models: {}", models.join(", ")));
        }
    }
    if !alias_notes.is_empty() {
        lines.push(format!("Aliases: {}", alias_notes.join(", ")));
    }

    if args.dry_run == Some(true)
        && (args.backend.is_some() || args.cmd.is_some() || args.role.is_some())
    {
        let selection = select_role(args, remote.is_some())?;
        let (backend, custom_cmd) = resolve_backend_and_cmd(args, &selection)?;
        let raw_cwd = args.cwd.as_deref().unwrap_or(".");
        let cwd = guard.resolve_existing(raw_cwd)?;
        if !cwd.is_dir() {
            bail!("cwd is not a directory: {}", guard.display_rel(&cwd));
        }
        let permission = parse_permission_mode(args.permission.as_deref())?;
        let model_label = selection.model.as_deref().unwrap_or("default").to_string();
        let model_label = model_label.as_str();

        lines.push(String::new());
        lines.push("[subagent dry_run]".to_string());
        lines.push(format!(
            "role={} resolved: {}{}",
            selection.role,
            roles::role_label(
                &selection.role,
                &backend.to_string(),
                selection.model.as_deref(),
                selection.reasoning.as_deref()
            ),
            selection
                .note
                .as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default()
        ));
        if let Some(target) = remote
            && custom_cmd.is_none()
        {
            lines.push(format!(
                "backend={backend} mode: remote server ({}) cwd={} permission={permission} model={model_label}",
                target.server_addr,
                guard.display_rel(&cwd)
            ));
        } else {
            let (prog, cmd_args) = resolve_backend_command(backend, custom_cmd.as_deref())?;
            let resolved_cmd = format_command_line(&prog, &cmd_args);
            let installed = if is_program_installed(&prog) {
                "yes"
            } else {
                "no"
            };
            lines.push(format!(
                "backend={backend} command=`{resolved_cmd}` installed: {installed} cwd={} permission={permission} model={model_label}",
                guard.display_rel(&cwd)
            ));
        }
    }

    Ok(lines.join("\n"))
}

fn format_command_line(prog: &str, args: &[String]) -> String {
    if args.is_empty() {
        prog.to_string()
    } else {
        format!("{prog} {}", args.join(" "))
    }
}

pub(crate) fn is_program_installed(program: &str) -> bool {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path = Path::new(trimmed);
    if path.is_absolute() || path.components().count() > 1 {
        return is_executable_file(path);
    }
    let Some(path_val) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_val).any(|dir| is_executable_file(&dir.join(trimmed)))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn lookup_subagent_session(id_or_prefix: &str) -> (String, Option<SessionTurns>) {
    let needle = id_or_prefix.trim();
    if needle.is_empty() {
        return (String::new(), None);
    }
    {
        let sessions = subagent_sessions().lock().unwrap();
        if let Some(exact) = sessions.get(needle) {
            return (needle.to_string(), Some(exact.clone()));
        }
        let mut matches = sessions.iter().filter(|(id, _)| id.starts_with(needle));
        if let Some((first_id, first_turns)) = matches.next()
            && matches.next().is_none()
        {
            return (first_id.clone(), Some(first_turns.clone()));
        }
    }
    if let Some((resolved, turns)) =
        crate::history::HistoryStore::default_store().load_subagent_turns(needle)
    {
        subagent_sessions()
            .lock()
            .unwrap()
            .insert(resolved.clone(), turns.clone());
        return (resolved, Some(turns));
    }
    (needle.to_string(), None)
}

fn record_subagent_turn(
    session_id: &str,
    prior_turns: Option<SessionTurns>,
    prompt: &str,
    reply: &str,
) {
    let sid = session_id.trim();
    if sid.is_empty() {
        return;
    }
    {
        let mut sessions = subagent_sessions().lock().unwrap();
        match prior_turns {
            Some(mut turns) => {
                turns.push((prompt.to_string(), reply.to_string()));
                sessions.insert(sid.to_string(), turns);
            }
            None => {
                sessions
                    .entry(sid.to_string())
                    .or_default()
                    .push((prompt.to_string(), reply.to_string()));
            }
        }
    }
    let _ = crate::history::HistoryStore::default_store().append_subagent_turn(sid, prompt, reply);
}

fn format_subagent_replay(turns: &[(String, String)], max_chars: usize) -> String {
    if turns.is_empty() {
        return String::new();
    }

    const HEADER: &str = "[Previous Conversation History]\n";
    const FOOTER: &str = "[End of Previous Conversation History]\n\n";

    let budget = max_chars.max(1024);
    let overhead = HEADER.chars().count() + FOOTER.chars().count();
    let avail = budget.saturating_sub(overhead);

    let mut kept: Vec<String> = Vec::new();
    let mut used = 0usize;

    for (user_text, assistant_text) in turns.iter().rev() {
        let mut block = String::new();
        if !user_text.trim().is_empty() {
            block.push_str(&format!("User: {}\n", user_text.trim()));
        }
        if !assistant_text.trim().is_empty() {
            block.push_str(&format!("Assistant: {}\n", assistant_text.trim()));
        }
        if block.is_empty() {
            continue;
        }
        let len = block.chars().count();
        if used + len <= avail {
            used += len;
            kept.push(block);
        } else {
            if kept.is_empty() && avail > 8 {
                let truncated: String = block.chars().take(avail.saturating_sub(4)).collect();
                kept.push(format!("{truncated}...\n"));
            }
            break;
        }
    }

    if kept.is_empty() {
        return String::new();
    }

    kept.reverse();
    let mut out = String::from(HEADER);
    for block in kept {
        out.push_str(&block);
    }
    out.push_str(FOOTER);
    out
}

fn parse_env_usize(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
}

fn parse_permission_mode(raw: Option<&str>) -> anyhow::Result<PermissionMode> {
    match raw.map(str::trim) {
        None | Some("") => Ok(PermissionMode::AutoRead),
        Some(other) => PermissionMode::parse(other).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown permission mode `{other}` (expected 'auto-read', 'plan', 'ask', or 'auto-all')"
            )
        }),
    }
}

#[allow(clippy::too_many_arguments)]
/// Number of completed turns of a worker session (C14).
fn worker_turns(session_id: &str) -> usize {
    subagent_sessions()
        .lock()
        .unwrap()
        .get(session_id.trim())
        .map_or(0, Vec::len)
}

/// Inserts the per-worker turn count and this turn's usage right below the result header.
fn add_worker_stats(output: &str, turns: usize, turn_usage: &crate::acp::TokenUsage) -> String {
    let (header, rest) = output.split_once('\n').unwrap_or((output, ""));
    let usage_line = if turn_usage.is_zero() {
        "n/a".to_string()
    } else {
        usage::format_usage_line(turn_usage)
    };
    format!("{header}\nworker_turns: {turns}\nusage: {usage_line}\n{rest}")
}

fn format_subagent_output(
    backend: &str,
    agent_name: &str,
    model: &str,
    session_id: &str,
    stop_reason: &str,
    elapsed_ms: u128,
    meta: &RunMeta,
    collected: &CollectedSubagentEvents,
) -> String {
    let role = &meta.role;
    let reasoning = meta.reasoning.as_deref().unwrap_or("default");
    let mut out = if session_id.trim().is_empty() {
        format!(
            "[subagent backend={backend} role={role} agent=\"{agent_name}\" model={model} reasoning={reasoning} stop={stop_reason} elapsed={elapsed_ms}ms]"
        )
    } else {
        format!(
            "[subagent backend={backend} role={role} agent=\"{agent_name}\" model={model} reasoning={reasoning} stop={stop_reason} elapsed={elapsed_ms}ms session={session_id}]"
        )
    };
    if let Some(note) = &meta.note {
        out.push_str("\nnote: ");
        out.push_str(note);
    }

    if !collected.executed_tools.is_empty() {
        out.push_str("\ntools: ");
        out.push_str(&collected.executed_tools.join("; "));
    }
    if !collected.blocked_tools.is_empty() {
        out.push_str("\nblocked_builtins: ");
        out.push_str(&collected.blocked_tools.join(", "));
    }
    if !collected.errors.is_empty() {
        out.push_str("\nerrors: ");
        out.push_str(&collected.errors.join("; "));
    }

    let body = collected.agent_output.trim();
    if !body.is_empty() {
        out.push_str("\n\n");
        out.push_str(body);
    } else {
        out.push_str("\n\n(no output)");
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_turns_are_counted_per_session_and_reported() {
        let sid = "turn-count-test-session";
        assert_eq!(worker_turns(sid), 0);
        record_subagent_turn(sid, None, "one", "a");
        let (_, prior) = lookup_subagent_session(sid);
        record_subagent_turn(sid, prior, "two", "b");
        assert_eq!(worker_turns(sid), 2);

        let usage = crate::acp::TokenUsage {
            input: 25,
            cached_read: 75,
            ..Default::default()
        };
        let out = add_worker_stats("[subagent x]\n\nbody", 2, &usage);
        assert!(out.starts_with("[subagent x]\nworker_turns: 2\nusage: in 25"));
        assert!(out.contains("cache hit 75%"));
        assert!(out.ends_with("\n\nbody"));
    }

    /// Real root broker and runner; the "agent" is a shell script speaking minimal ACP.
    #[cfg(unix)]
    #[tokio::test]
    async fn forwarded_runs_execute_on_the_root_and_fall_back_when_it_is_gone() {
        use crate::tools::subagent_broker::{BrokerServer, Runner, broker};

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("agent.sh");
        std::fs::write(
            &script,
            r#"while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) r='{"protocolVersion":1}' ;;
    *'"session/new"'*) r='{"sessionId":"broker-e2e"}' ;;
    *'"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"broker-e2e","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"streamed-reply"}}}}\n'
      r='{"stopReason":"end_turn"}'
      ;;
    *) continue ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done
"#,
        )
        .unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        // A private socket: the process-wide one dies with whichever test runtime bound it.
        let runner: Runner = Arc::new(|run| Box::pin(run_forwarded(run)));
        let server = BrokerServer::start(broker(), runner, &dir.path().join("b")).unwrap();
        server.allow_root(guard.root(), false);
        let args = SubagentArgs {
            cmd: Some(format!("sh {}", script.display())),
            prompt: "hi".to_string(),
            ..Default::default()
        };
        let client = BrokerClient {
            sock: server.path().to_path_buf(),
            token: server.token().to_string(),
            parent_task: None,
            depth: 0,
        };
        let (prog_tx, mut prog_rx) = mpsc::unbounded_channel();
        let (out, _) = client
            .run_with_allowed_and_progress(&args, guard.root(), false, 0, None, Some(prog_tx))
            .await
            .unwrap();
        assert!(out.contains("session=broker-e2e"), "{out}");
        assert!(out.contains("streamed-reply"), "{out}");
        let mut deltas = Vec::new();
        while let Ok(ev) = prog_rx.try_recv() {
            if ev.kind == "text_delta" {
                deltas.push(ev.text.unwrap_or_default());
            }
        }
        assert!(
            deltas.concat().contains("streamed-reply"),
            "expected broker/progress text_delta, got {deltas:?}"
        );

        let mut prepared = prepare_run(&guard, &args, 0, None).unwrap();
        prepared.forward = Some(Forward {
            client: BrokerClient {
                sock: dir.path().join("gone.sock"),
                ..client
            },
            spec: args.clone(),
            workspace_root: guard.root().to_path_buf(),
            allow_outside: false,
            allowed_tools: prepared.config.allowed_tools.clone(),
        });
        let local = execute_prepared_run(prepared, None).await.unwrap();
        assert!(local.contains("session=broker-e2e"), "{local}");
    }

    #[tokio::test]
    async fn rejects_empty_prompt_and_bad_permission() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let err = run_subagent(
            &guard,
            SubagentArgs {
                prompt: "   ".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("empty"));

        let err = run_subagent(
            &guard,
            SubagentArgs {
                backend: Some("gemini".to_string()),
                prompt: "hello".to_string(),
                permission: Some("invalid-mode".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("unknown permission mode"));
    }

    #[test]
    fn format_output_includes_header_and_tool_summaries() {
        let collected = CollectedSubagentEvents {
            agent_output: "Done analyzing.".to_string(),
            blocked_tools: vec!["Bash".to_string()],
            executed_tools: vec!["read[ok]: src/lib.rs".to_string()],
            errors: Vec::new(),
        };
        let meta = RunMeta {
            role: "coder".to_string(),
            reasoning: Some("high".to_string()),
            note: Some("backend `agy` is not installed; fell back to `claude`".to_string()),
        };
        let text = format_subagent_output(
            "claude",
            "claude-code",
            "sonnet",
            "sess-123",
            "end_turn",
            420,
            &meta,
            &collected,
        );
        assert!(text.starts_with(
            "[subagent backend=claude role=coder agent=\"claude-code\" model=sonnet reasoning=high stop=end_turn elapsed=420ms session=sess-123]\nnote: backend `agy` is not installed"
        ));
        assert!(text.contains("tools: read[ok]: src/lib.rs"));
        assert!(text.contains("blocked_builtins: Bash"));
        assert!(text.ends_with("\n\nDone analyzing."));
    }

    #[tokio::test]
    async fn list_backends_and_dry_run_work_without_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let listed = run_subagent(
            &guard,
            SubagentArgs {
                action: Some("list_backends".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(listed.contains("[subagent backends]"));
        assert!(listed.contains("- agy ("));
        assert!(listed.contains("- claude ("));
        assert!(!listed.contains("- gemini ("));
        assert!(!listed.contains("- claude-adapter ("));
        assert!(listed.contains("aliases:"));
        assert!(listed.contains("gemini -> alias of agy"));
        assert!(listed.contains("claude-adapter -> alias of claude"));
        assert!(listed.contains("installed: "));
        assert!(listed.contains(" — "));

        let dry = run_subagent(
            &guard,
            SubagentArgs {
                backend: Some("claude".to_string()),
                model: Some("sonnet".to_string()),
                permission: Some("auto-read".to_string()),
                dry_run: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(dry.contains("[subagent backends]"));
        assert!(dry.contains("[subagent dry_run]"));
        assert!(dry.contains("backend=claude"));
        assert!(dry.contains("permission=auto-read"));
        assert!(dry.contains("model=sonnet"));
    }

    #[tokio::test]
    async fn background_status_and_validation_work() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let listed = run_subagent(
            &guard,
            SubagentArgs {
                action: Some("status".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(listed.contains("[subagent jobs]"));

        let err = run_subagent(
            &guard,
            SubagentArgs {
                action: Some("status".to_string()),
                job_id: Some("sub_nonexistent_99999".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown background subagent job_id")
        );

        let wait_err = run_subagent(
            &guard,
            SubagentArgs {
                action: Some("wait".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(wait_err.to_string().contains("requires job_id"));
    }

    #[tokio::test]
    async fn background_list_and_unknown_action_work() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let listed = run_subagent(
            &guard,
            SubagentArgs {
                action: Some("list".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(listed.contains("[subagent jobs]"));
        assert!(listed.contains("No background subagent jobs."));

        let err = run_subagent(
            &guard,
            SubagentArgs {
                action: Some("bogus".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("'list'"));
        assert!(msg.contains("'list_backends'"));
        assert!(msg.contains("'status'"));
        assert!(msg.contains("'wait'"));
        assert!(msg.contains("'cancel'"));
    }

    #[test]
    fn subagent_session_cache_and_replay_work() {
        let sid = "subagent-unit-test-sess-42";
        record_subagent_turn(sid, None, "check Cargo.toml", "It is mini_harness.");
        let (resolved, turns) = lookup_subagent_session("subagent-unit-test-sess-");
        assert_eq!(resolved, sid);
        let turns = turns.expect("cached turns");
        assert_eq!(turns.len(), 1);

        let replay = format_subagent_replay(&turns, 4096);
        assert!(replay.contains("User: check Cargo.toml"));
        assert!(replay.contains("Assistant: It is mini_harness."));
    }

    #[test]
    fn background_job_elapsed_freezes_when_finished() {
        let job = BackgroundSubagentJob {
            id: "sub_test_freeze".to_string(),
            backend: "agy".to_string(),
            role: "custom".to_string(),
            reasoning: None,
            model: std::sync::Mutex::new("default".to_string()),
            session_id: std::sync::Mutex::new(None),
            started: Instant::now() - Duration::from_millis(50),
            finished: std::sync::Mutex::new(None),
            status: RwLock::new(JobStatus::Running),
            notify: Arc::new(Notify::new()),
            abort_handle: std::sync::Mutex::new(None),
            live_tools: Mutex::new(Vec::new()),
            live_output: Mutex::new(String::new()),
            turns: AtomicUsize::new(0),
            task_id: AtomicU64::new(0),
        };

        assert!(job.elapsed_ms() >= 50);
        *job.finished.lock().unwrap() = Some(Instant::now());
        let frozen_first = job.elapsed_ms();
        std::thread::sleep(Duration::from_millis(20));
        let frozen_second = job.elapsed_ms();
        assert_eq!(frozen_first, frozen_second);
    }

    #[tokio::test]
    async fn remote_backend_catalog_displays_remote_mode() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let remote = Some(RemoteSubagentTarget {
            server_addr: "127.0.0.1:9443".to_string(),
            token: Some("tok".to_string()),
            fleet: None,
            tls: None,
            advisor: None,
        });

        let listed = run_subagent_with_context(
            &guard,
            SubagentArgs {
                action: Some("list_backends".to_string()),
                ..Default::default()
            },
            0,
            remote.clone(),
        )
        .await
        .unwrap();
        assert!(listed.contains("[subagent backends (remote: 127.0.0.1:9443)]"));
        assert!(listed.contains("mode: remote server (127.0.0.1:9443)"));
        assert!(!listed.contains("installed: no"));

        let dry = run_subagent_with_context(
            &guard,
            SubagentArgs {
                backend: Some("claude".to_string()),
                model: Some("sonnet".to_string()),
                dry_run: Some(true),
                ..Default::default()
            },
            0,
            remote,
        )
        .await
        .unwrap();
        assert!(dry.contains("[subagent backends (remote: 127.0.0.1:9443)]"));
        assert!(dry.contains("[subagent dry_run]"));
        assert!(dry.contains("backend=claude mode: remote server (127.0.0.1:9443)"));
    }

    #[tokio::test]
    async fn advise_fails_when_disabled_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let err = run_subagent_with_full_context(
            &guard,
            SubagentArgs {
                action: Some("advise".to_string()),
                prompt: "I am stuck on a borrow checker error".to_string(),
                ..Default::default()
            },
            0,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("disabled"));

        let disabled_rt = Arc::new(AdvisorRuntime::new(crate::fleet::proto::AdvisorPolicy {
            enabled: false,
            backend: Some("claude".to_string()),
            model: Some("opus".to_string()),
            reasoning: None,
            max_calls: 3,
        }));
        let err = run_subagent_with_full_context(
            &guard,
            SubagentArgs {
                action: Some("advise".to_string()),
                prompt: "still stuck".to_string(),
                ..Default::default()
            },
            0,
            None,
            Some(disabled_rt),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("disabled"));
    }

    #[tokio::test]
    async fn advise_fails_when_budget_exhausted() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let rt = Arc::new(AdvisorRuntime {
            policy: crate::fleet::proto::AdvisorPolicy {
                enabled: true,
                backend: Some("claude".to_string()),
                model: Some("opus".to_string()),
                reasoning: None,
                max_calls: 2,
            },
            used_calls: AtomicUsize::new(2),
            session: Mutex::new(None),
        });

        let err = run_subagent_with_full_context(
            &guard,
            SubagentArgs {
                action: Some("advise".to_string()),
                prompt: "need one more call".to_string(),
                ..Default::default()
            },
            0,
            None,
            Some(rt),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("budget exhausted (2/2)"));
    }

    #[test]
    fn build_advisor_policy_defaults_and_clamping() {
        assert!(build_advisor_policy(&SubagentArgs::default(), BackendPreset::Claude).is_none());
        assert!(
            build_advisor_policy(
                &SubagentArgs {
                    advisor: Some(false),
                    ..Default::default()
                },
                BackendPreset::Agy,
            )
            .is_none()
        );

        let policy_default = build_advisor_policy(
            &SubagentArgs {
                advisor: Some(true),
                ..Default::default()
            },
            BackendPreset::Claude,
        )
        .expect("enabled policy");
        assert!(policy_default.enabled);
        assert_eq!(policy_default.max_calls, 3);
        assert!(policy_default.backend.is_some());
        assert!(policy_default.model.is_some());

        let policy_low = build_advisor_policy(
            &SubagentArgs {
                advisor: Some(true),
                advisor_backend: Some("agy".to_string()),
                advisor_max_calls: Some(0),
                ..Default::default()
            },
            BackendPreset::Claude,
        )
        .expect("clamped low");
        assert_eq!(policy_low.max_calls, 1);
        assert_eq!(policy_low.backend.as_deref(), Some("agy"));

        let policy_high = build_advisor_policy(
            &SubagentArgs {
                advisor: Some(true),
                advisor_backend: Some("claude".to_string()),
                advisor_model: Some("opus".to_string()),
                advisor_max_calls: Some(99),
                ..Default::default()
            },
            BackendPreset::Agy,
        )
        .expect("clamped high");
        assert_eq!(policy_high.max_calls, 5);
        assert_eq!(policy_high.backend.as_deref(), Some("claude"));
        assert_eq!(policy_high.model.as_deref(), Some("opus"));

        assert_eq!(
            default_advisor_model_for(Some("claude")).as_deref(),
            Some("opus")
        );
        assert_eq!(
            default_advisor_model_for(Some("agy")).as_deref(),
            Some("gemini-4-neon")
        );
    }

    #[test]
    fn timeout_resolution_defaults_and_caps() {
        let max = 3_600_000;
        assert_eq!(resolve_timeout(None, false, max), Some(120_000));
        assert_eq!(
            resolve_timeout(None, true, max),
            None,
            "background: unbounded"
        );
        assert_eq!(resolve_timeout(Some(10), false, max), Some(1_000));
        assert_eq!(resolve_timeout(Some(1_800_000), true, max), Some(1_800_000));
        assert_eq!(resolve_timeout(Some(9_999_999), false, max), Some(max));
        assert_eq!(resolve_timeout(None, false, 60_000), Some(60_000));
    }

    #[test]
    fn max_timeout_env_overrides_settings_default() {
        // Single test touching this env var.
        unsafe { std::env::set_var(MAX_TIMEOUT_ENV, "7200000") };
        assert_eq!(effective_max_timeout_ms(), 7_200_000);
        unsafe { std::env::set_var(MAX_TIMEOUT_ENV, "garbage") };
        assert!(effective_max_timeout_ms() >= MIN_TIMEOUT_MS);
        unsafe { std::env::remove_var(MAX_TIMEOUT_ENV) };
    }

    #[test]
    fn advisor_prompt_prefix_is_constant_and_dynamic_parts_trail() {
        let a = SubagentArgs {
            advisor: Some(true),
            advisor_max_calls: Some(2),
            advisor_backend: Some("claude".into()),
            advisor_model: Some("opus".into()),
            prompt: "task A".into(),
            ..Default::default()
        };
        let b = SubagentArgs {
            advisor_max_calls: Some(5),
            advisor_backend: Some("agy".into()),
            advisor_model: Some("gemini-4-neon".into()),
            prompt: "task B".into(),
            ..a.clone()
        };
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let pa = prepare_run(&guard, &a, 0, None).unwrap().prompt;
        let pb = prepare_run(&guard, &b, 0, None).unwrap().prompt;
        assert!(pa.starts_with(ADVISOR_PROMPT_PREFIX));
        assert!(pb.starts_with(ADVISOR_PROMPT_PREFIX));
        assert!(!ADVISOR_PROMPT_PREFIX.contains('{'));
        assert!(pa.ends_with("up to 2 advise call(s); advisor: claude/opus."));
        assert!(pb.ends_with("up to 5 advise call(s); advisor: agy/gemini-4-neon."));
    }

    #[test]
    fn prepare_run_resolves_roles_and_reports_selection() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let p = prepare_run(
            &guard,
            &SubagentArgs {
                role: Some("designer/claude".into()),
                prompt: "x".into(),
                reasoning: Some("max".into()),
                ..Default::default()
            },
            0,
            // remote -> availability assumed, deterministic regardless of PATH
            Some(RemoteSubagentTarget::default()),
        )
        .unwrap();
        assert_eq!(p.selection.role, "designer");
        assert_eq!(p.config.model.as_deref(), Some("opus"));
        assert_eq!(
            p.config.reasoning.as_deref(),
            Some("max"),
            "explicit override"
        );
        assert_eq!(p.backend_label, "claude");

        let err = prepare_run(
            &guard,
            &SubagentArgs {
                role: Some("wizard".into()),
                prompt: "x".into(),
                ..Default::default()
            },
            0,
            None,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("unknown subagent role"));

        // legacy call: custom
        let p = prepare_run(
            &guard,
            &SubagentArgs {
                backend: Some("claude".into()),
                model: Some("haiku".into()),
                prompt: "x".into(),
                ..Default::default()
            },
            0,
            None,
        )
        .unwrap();
        assert_eq!(p.selection.role, "custom");
        assert_eq!(p.config.model.as_deref(), Some("haiku"));
        assert_eq!(p.config.reasoning, None);
        // background without explicit timeout is unbounded; foreground is 120 s
        assert_eq!(p.timeout_ms, Some(120_000));
        let p = prepare_run(
            &guard,
            &SubagentArgs {
                backend: Some("claude".into()),
                prompt: "x".into(),
                background: Some(true),
                ..Default::default()
            },
            0,
            None,
        )
        .unwrap();
        assert_eq!(p.timeout_ms, None);
    }

    #[tokio::test]
    async fn dry_run_shows_role_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let out = run_subagent_with_context(
            &guard,
            SubagentArgs {
                role: Some("fast/claude".into()),
                dry_run: Some(true),
                ..Default::default()
            },
            0,
            Some(RemoteSubagentTarget::default()),
        )
        .await
        .unwrap();
        assert!(
            out.contains("role=fast resolved: fast/claude:haiku-medium"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn advisor_slot_opens_once_and_is_reused() {
        let opens = Arc::new(AtomicUsize::new(0));
        let mut slot: Option<usize> = None;
        for _ in 0..3 {
            let o = Arc::clone(&opens);
            let v = ensure_slot(&mut slot, || async move {
                Ok(o.fetch_add(1, Ordering::SeqCst) + 100)
            })
            .await
            .unwrap();
            assert_eq!(*v, 100);
        }
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        // a failed open leaves the slot empty so the next call retries
        let mut empty: Option<usize> = None;
        let err = ensure_slot(&mut empty, || async { Err(anyhow::anyhow!("boom")) }).await;
        assert!(err.is_err());
        assert!(empty.is_none());
    }

    #[tokio::test]
    async fn advisor_runtime_shutdown_without_session_is_noop() {
        let rt = AdvisorRuntime::new(crate::fleet::proto::AdvisorPolicy {
            enabled: true,
            backend: None,
            model: None,
            reasoning: None,
            max_calls: 3,
        });
        rt.shutdown().await;
    }

    #[test]
    fn prepare_run_with_allowed_defaults_to_cli_and_never_escalates() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let args = SubagentArgs {
            backend: Some("claude".into()),
            prompt: "hi".into(),
            ..Default::default()
        };

        let default_run = prepare_run_with_allowed(&guard, &args, 0, None, None).unwrap();
        assert_eq!(
            default_run.config.allowed_tools,
            Some(crate::tools::Toolset::Cli.harness_tools())
        );

        let interactive_parent = crate::tools::Toolset::Interactive.harness_tools();
        let from_interactive =
            prepare_run_with_allowed(&guard, &args, 0, None, Some(interactive_parent)).unwrap();
        assert_eq!(
            from_interactive.config.allowed_tools,
            Some(crate::tools::Toolset::Cli.harness_tools()),
            "subagent should not inherit fleet by default"
        );

        let ro_parent = vec!["read".to_string(), "ls".to_string()];
        let from_ro = prepare_run_with_allowed(&guard, &args, 0, None, Some(ro_parent)).unwrap();
        assert_eq!(
            from_ro.config.allowed_tools,
            Some(vec!["ls".to_string(), "read".to_string()])
        );
    }

    #[test]
    fn child_guards_are_attenuated_and_spawn_grants_cannot_widen() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        for dir in ["parent/child", "parent/sibling", "shared", "secret"] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
        }
        let guard = WorkspaceGuard::new(base.join("parent"), false).unwrap();
        let grant = ScopeGrantSpec {
            grant_id: "g".into(),
            path: base.join("shared").to_string_lossy().into_owned(),
            access: ScopeAccess::Read,
            origin: GrantOrigin::Human,
            task_id: "t".into(),
            ttl_secs: 60,
            max_uses: None,
        };
        guard
            .scope()
            .insert(grant.to_grant(Instant::now()).unwrap())
            .unwrap();

        let args = |cwd: &str, grants: serde_json::Value| -> SubagentArgs {
            serde_json::from_value(serde_json::json!({
                "prompt": "p", "cwd": cwd, "scope_grants": grants
            }))
            .unwrap()
        };
        let ok = prepare_run(
            &guard,
            &args(
                "child",
                serde_json::json!([{ "path": "../parent/sibling", "access": "write" }]),
            ),
            0,
            None,
        )
        .unwrap();
        // The child inherits the parent's grants, not its root.
        assert!(
            ok.sub_guard
                .can_delegate(&base.join("shared"), ScopeAccess::Read)
        );
        assert!(
            !ok.sub_guard
                .can_delegate(&base.join("shared"), ScopeAccess::Write)
        );
        assert!(
            !ok.sub_guard
                .can_delegate(&base.join("parent/sibling"), ScopeAccess::Read)
        );
        assert_eq!(ok.scope_grants.len(), 1);
        assert_eq!(ok.scope_grants[0].origin, GrantOrigin::Parent);

        for (path, access) in [("../secret", "read"), ("../shared", "write")] {
            let err = prepare_run(
                &guard,
                &args(
                    "child",
                    serde_json::json!([{ "path": path, "access": access }]),
                ),
                0,
                None,
            )
            .err()
            .unwrap();
            assert!(err.to_string().contains("cannot delegate"), "{err}");
        }
        let shared = base.join("shared").to_string_lossy().into_owned();
        let err = prepare_run(&guard, &args(&shared, serde_json::json!([])), 0, None)
            .err()
            .unwrap();
        assert!(err.to_string().contains("only readable"), "{err}");
    }

    #[tokio::test]
    async fn progress_emitter_coalesces_clamps_utf8_and_drops_when_full() {
        // UTF-8 safe byte clamping
        let utf8 = format!("a{}", "🦀".repeat(200));
        let clamped = clamp_utf8_bytes(&utf8, PROGRESS_MAX_TEXT_BYTES);
        assert!(clamped.len() <= PROGRESS_MAX_TEXT_BYTES);
        assert_eq!(clamped.len(), 509);
        assert!(clamped.starts_with("a🦀"));

        // Coalescing by byte threshold (>= 256 bytes), flushing before tool events, and error/status
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let (prog_tx, mut prog_rx) = mpsc::channel(16);
        let collected = Arc::new(Mutex::new(CollectedSubagentEvents::default()));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let emitter = ProgressEmitter::new(prog_tx, 7, 2);
        let task = tokio::spawn(collect_events(
            ev_rx,
            Arc::clone(&collected),
            None,
            None,
            Some(emitter),
            Approvals::new(EscalationBinding::top_level(
                WorkspaceGuard::new(std::env::temp_dir(), false).unwrap(),
                None,
            )),
            stop_rx,
        ));

        // Two small chunks under 256 bytes coalesced, flushed by ToolCall
        ev_tx.send(HarnessEvent::AgentChunk("hel".into())).unwrap();
        ev_tx.send(HarnessEvent::AgentChunk("lo".into())).unwrap();
        ev_tx
            .send(HarnessEvent::ToolCall {
                id: "1".into(),
                title: "read".into(),
                status: "running".into(),
            })
            .unwrap();
        ev_tx
            .send(HarnessEvent::HarnessToolExecuted {
                name: "read".into(),
                summary: "x".repeat(700),
                is_error: false,
            })
            .unwrap();
        // Large chunk >= 256 bytes flushes immediately and clamps to 512 bytes
        ev_tx
            .send(HarnessEvent::AgentChunk("z".repeat(600)))
            .unwrap();
        ev_tx.send(HarnessEvent::Status("working".into())).unwrap();
        ev_tx.send(HarnessEvent::Error("boom".into())).unwrap();
        // Trailing small chunk flushed on stop
        ev_tx.send(HarnessEvent::AgentChunk("tail".into())).unwrap();
        drop(ev_tx);

        let _ = finish_collector(stop_tx, task).await;
        let mut events = Vec::new();
        while let Ok(p) = prog_rx.try_recv() {
            events.push(p);
        }
        assert_eq!(events.len(), 7, "got {events:?}");
        assert_eq!(events[0].kind, "text_delta");
        assert_eq!(events[0].text.as_deref(), Some("hello"));
        assert_eq!((events[0].task_id, events[0].depth), (7, 2));
        assert_eq!(events[1].kind, "tool_start");
        assert_eq!(events[1].tool.as_deref(), Some("read"));
        assert_eq!(events[2].kind, "tool_end");
        assert_eq!(
            events[2].summary.as_deref().map(str::len),
            Some(PROGRESS_MAX_TEXT_BYTES)
        );
        assert_eq!(events[3].kind, "text_delta");
        assert_eq!(
            events[3].text.as_deref().map(str::len),
            Some(PROGRESS_MAX_TEXT_BYTES)
        );
        assert_eq!(events[4].kind, "status");
        assert_eq!(events[4].text.as_deref(), Some("working"));
        assert_eq!(events[5].kind, "error");
        assert!(events[5].is_error);
        assert_eq!(events[6].kind, "text_delta");
        assert_eq!(events[6].text.as_deref(), Some("tail"));

        // Bounded full channel never blocks (try_send drops excess)
        let (full_tx, mut full_rx) = mpsc::channel(1);
        let full_emitter = ProgressEmitter::new(full_tx, 9, 1);
        for i in 0..10 {
            full_emitter.emit("status", None, None, Some(format!("msg-{i}")), false);
        }
        let first = full_rx.try_recv().unwrap();
        assert_eq!(first.text.as_deref(), Some("msg-0"));
        assert!(full_rx.try_recv().is_err());
    }
}
