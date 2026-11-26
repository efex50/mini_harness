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

use super::WorkspaceGuard;

pub const DEPTH_ENV: &str = "MINI_HARNESS_SUBAGENT_DEPTH";
pub const MAX_DEPTH_ENV: &str = "MINI_HARNESS_MAX_SUBAGENT_DEPTH";
pub const DEFAULT_MAX_DEPTH: usize = 2;

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MIN_TIMEOUT_MS: u64 = 1_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const REPLAY_MAX_CHARS: usize = 12_000;

#[derive(Debug, Clone, Default)]
pub struct RemoteSubagentTarget {
    pub server_addr: String,
    pub token: Option<String>,
    pub fleet: Option<crate::fleet::proto::FleetTicket>,
    pub tls: Option<crate::tls::TlsClientOptions>,
    pub advisor: Option<crate::fleet::proto::AdvisorPolicy>,
}

#[derive(Debug)]
pub struct AdvisorRuntime {
    pub policy: crate::fleet::proto::AdvisorPolicy,
    pub used_calls: AtomicUsize,
}

impl AdvisorRuntime {
    pub fn new(policy: crate::fleet::proto::AdvisorPolicy) -> Self {
        Self {
            policy,
            used_calls: AtomicUsize::new(0),
        }
    }
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct SubagentArgs {
    pub action: Option<String>,
    pub backend: Option<String>,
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
    #[serde(default)]
    pub advisor_max_calls: Option<usize>,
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
    model: std::sync::Mutex<String>,
    session_id: std::sync::Mutex<Option<String>>,
    started: Instant,
    finished: std::sync::Mutex<Option<Instant>>,
    status: RwLock<JobStatus>,
    notify: Arc<Notify>,
    abort_handle: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    live_tools: Mutex<Vec<String>>,
    live_output: Mutex<String>,
}

impl BackgroundSubagentJob {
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
    timeout_ms: u64,
    next_depth: usize,
    requested_model: Option<String>,
    remote: Option<RemoteSubagentTarget>,
    advisor: Option<crate::fleet::proto::AdvisorPolicy>,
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
    let fallback = parent_backend.to_string();
    build_advisor_policy_from_opts(
        args.advisor,
        args.advisor_backend.as_deref(),
        args.advisor_model.as_deref(),
        args.advisor_max_calls,
        Some(&fallback),
    )
}

pub fn current_depth_from_env() -> usize {
    parse_env_usize(DEPTH_ENV).unwrap_or(0)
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
    let action = args
        .action
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("run")
        .to_ascii_lowercase();

    match action.as_str() {
        "list" => handle_background_list_jobs().await,
        "list_backends" => format_backend_catalog(guard, &args, remote.as_ref()),
        "status" => subagent_status(args.job_id.as_deref()).await,
        "wait" => subagent_wait(args.job_id.as_deref(), args.timeout_ms).await,
        "cancel" => subagent_cancel(args.job_id.as_deref()).await,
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
                let parent_backend = args
                    .backend
                    .as_deref()
                    .and_then(|b| parse_backend_name(b).ok())
                    .unwrap_or(BackendPreset::Agy);
                let child_advisor = build_advisor_policy(&args, parent_backend);
                let target = super::fleet::resolve_fleet_target(None, remote.as_ref());
                let timeout_secs = args
                    .timeout_ms
                    .map(|ms| ms.div_ceil(1000).max(1))
                    .unwrap_or(1800);
                return crate::fleet::ctl::call_fleet_prompt(
                    &target,
                    worker_id,
                    &args.prompt,
                    args.backend.as_deref(),
                    args.model.as_deref(),
                    args.reasoning.as_deref(),
                    timeout_secs,
                    30,
                    child_advisor,
                )
                .await;
            }
            let prepared = prepare_run(guard, &args, current_depth, remote)?;
            if args.background == Some(true) {
                return spawn_background_run(prepared).await;
            }
            execute_prepared_run(prepared, None).await
        }
        other => bail!(
            "unknown subagent action `{other}` (expected 'run', 'advise', 'list', 'list_backends', 'status', 'wait', or 'cancel')"
        ),
    }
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

    let adv_backend = if let Some(b) = non_empty_opt(rt.policy.backend.as_deref()) {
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
        model: rt.policy.model.clone(),
        reasoning: rt.policy.reasoning.clone(),
        resume_session: None,
        persist_history: false,
    };

    let sub_guard = guard.clone();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let session = if let Some(ref target) = remote {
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
        .or_else(|| rt.policy.model.clone())
        .unwrap_or_else(|| "default".to_string());

    let advice_buf = Arc::new(Mutex::new(String::new()));
    let advice_buf_clone = Arc::clone(&advice_buf);
    let collector_task = tokio::spawn(async move {
        while let Some(event) = ev_rx.recv().await {
            if let HarnessEvent::AgentChunk(text) = event {
                advice_buf_clone.lock().await.push_str(&text);
            }
        }
    });

    let advisor_prompt = format!(
        "You are acting as a concise senior technical advisor helping a subagent that got stuck. You have NO tools; give direct, concrete, actionable guidance based on the problem description below.\n\n{}",
        args.prompt
    );

    let prompt_result =
        tokio::time::timeout(Duration::from_secs(90), session.prompt(&advisor_prompt)).await;

    match prompt_result {
        Err(_) => {
            let _ = session.cancel().await;
            finish_subagent_session(session, collector_task).await;
            bail!("advisor timed out after 90s");
        }
        Ok(Err(err)) => {
            finish_subagent_session(session, collector_task).await;
            Err(err.context(format!("advisor `{adv_backend}` failed")))
        }
        Ok(Ok(_stop_reason)) => {
            finish_subagent_session(session, collector_task).await;
            let advice = advice_buf.lock().await.clone();
            Ok(format!(
                "[advisor {adv_backend}/{active_model} (call {call_num}/{max})]\n\n{}",
                advice.trim()
            ))
        }
    }
}

fn prepare_run(
    guard: &WorkspaceGuard,
    args: &SubagentArgs,
    current_depth: usize,
    remote: Option<RemoteSubagentTarget>,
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

    let raw_cwd = args.cwd.as_deref().unwrap_or(".");
    let cwd = guard.resolve_existing(raw_cwd)?;
    if !cwd.is_dir() {
        bail!("cwd is not a directory: {}", guard.display_rel(&cwd));
    }
    let sub_guard = WorkspaceGuard::new(cwd.clone(), guard.allow_outside())?;

    let (backend, custom_cmd) = resolve_backend_and_cmd(args)?;
    let backend_label = backend.to_string();
    let permission = parse_permission_mode(args.permission.as_deref())?;
    let timeout_ms = args
        .timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);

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

    let advisor = build_advisor_policy(args, backend);
    let prompt = if let Some(ref adv) = advisor {
        let max_calls = adv.effective_max_calls();
        let adv_backend = adv.backend.as_deref().unwrap_or("default");
        let adv_model = adv.model.as_deref().unwrap_or("default");
        format!(
            "[Advisor enabled] You may call `subagent(action=\"advise\", prompt=\"...\")` up to {max_calls} time(s) to consult a senior technical advisor ({adv_backend}/{adv_model}) if you get stuck.\n\n{}",
            args.prompt
        )
    } else {
        args.prompt.clone()
    };

    let config = HarnessConfig {
        backend,
        custom_cmd,
        cwd,
        permission,
        allow_agent_tools: args.allow_agent_tools.unwrap_or(false),
        allow_outside_workspace: guard.allow_outside(),
        show_thoughts: false,
        disable_mcp: false,
        model: args.model.clone(),
        reasoning: args.reasoning.clone(),
        resume_session,
        persist_history: false,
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
        requested_model: args.model.clone(),
        remote,
        advisor,
    })
}

fn resolve_backend_and_cmd(args: &SubagentArgs) -> anyhow::Result<(BackendPreset, Option<String>)> {
    let custom_cmd = args
        .cmd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let backend = if custom_cmd.is_some() {
        BackendPreset::Custom
    } else {
        parse_backend_name(args.backend.as_deref().unwrap_or("agy"))?
    };
    Ok((backend, custom_cmd))
}

async fn execute_prepared_run(
    prepared: PreparedRun,
    bg_job: Option<Arc<BackgroundSubagentJob>>,
) -> anyhow::Result<String> {
    let (sub_events_tx, mut sub_events_rx) = mpsc::unbounded_channel();
    let mut session = if let Some(mut target) = prepared.remote
        && prepared.config.custom_cmd.is_none()
    {
        target.advisor = prepared.advisor;
        Box::pin(AcpSession::connect_remote_target(
            &target,
            Some(prepared.config.backend),
            &prepared.config,
            prepared.sub_guard,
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
        let extra_env = [(DEPTH_ENV.to_string(), prepared.next_depth.to_string())];
        AcpSession::connect_local_with_advisor(
            &prepared.config,
            prepared.sub_guard,
            sub_events_tx,
            false,
            &extra_env,
            prepared.advisor,
        )
        .await
        .with_context(|| format!("failed to launch `{}` subagent", prepared.backend_label))?
    };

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

    if prepared.has_resume {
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

    let agent_name = session.agent_name().to_string();
    let session_id = session.session_id().to_string();
    let active_model = session
        .models()
        .read()
        .await
        .current_model
        .clone()
        .or(prepared.requested_model)
        .unwrap_or_else(|| "default".to_string());

    if let Some(job) = &bg_job {
        *job.model.lock().unwrap() = active_model.clone();
        *job.session_id.lock().unwrap() = Some(session_id.clone());
    }

    let effective_prompt = if prepared.has_resume
        && session.resumed_mode() != Some("native session/load")
        && let Some(turns) = &prepared.prior_turns
    {
        let replay = format_subagent_replay(turns, REPLAY_MAX_CHARS);
        if replay.is_empty() {
            prepared.prompt.clone()
        } else {
            format!("{replay}{}", prepared.prompt)
        }
    } else {
        prepared.prompt.clone()
    };

    // Defense-in-depth: drain any pre-prompt buffered events (e.g. session/load replay)
    // before collecting output for the new turn.
    while sub_events_rx.try_recv().is_ok() {}

    let collected = Arc::new(Mutex::new(CollectedSubagentEvents::default()));
    let collected_clone = Arc::clone(&collected);
    let bg_clone = bg_job.clone();
    let collector_task = tokio::spawn(async move {
        while let Some(event) = sub_events_rx.recv().await {
            match event {
                HarnessEvent::AgentChunk(text) => {
                    collected_clone.lock().await.agent_output.push_str(&text);
                    if let Some(job) = &bg_clone {
                        job.live_output.lock().await.push_str(&text);
                    }
                }
                HarnessEvent::BlockedBuiltinTool { title } => {
                    collected_clone.lock().await.blocked_tools.push(title);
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
                    collected_clone
                        .lock()
                        .await
                        .executed_tools
                        .push(entry.clone());
                    if let Some(job) = &bg_clone {
                        job.live_tools.lock().await.push(entry);
                    }
                }
                HarnessEvent::Error(err) => {
                    collected_clone.lock().await.errors.push(err);
                }
                HarnessEvent::ThoughtChunk(_)
                | HarnessEvent::ToolCall { .. }
                | HarnessEvent::ToolUpdate { .. }
                | HarnessEvent::PermissionPrompt(_)
                | HarnessEvent::Status(_) => {}
            }
        }
    });

    let started = Instant::now();
    let prompt_result = tokio::time::timeout(
        Duration::from_millis(prepared.timeout_ms),
        session.prompt(&effective_prompt),
    )
    .await;

    match prompt_result {
        Err(_) => {
            let _ = session.cancel().await;
            finish_subagent_session(session, collector_task).await;

            let elapsed_ms = started.elapsed().as_millis();
            let snapshot = collected.lock().await;
            let formatted = format_subagent_output(
                &prepared.backend_label,
                &agent_name,
                &active_model,
                &session_id,
                &format!("timeout({}ms)", prepared.timeout_ms),
                elapsed_ms,
                &snapshot,
            );
            bail!(
                "subagent timed out after {} ms\n{formatted}",
                prepared.timeout_ms
            );
        }
        Ok(Err(err)) => {
            finish_subagent_session(session, collector_task).await;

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
                &snapshot,
            );
            bail!(
                "subagent `{}` failed: {err:#}\n{formatted}",
                prepared.backend_label
            );
        }
        Ok(Ok(stop_reason)) => {
            finish_subagent_session(session, collector_task).await;

            let elapsed_ms = started.elapsed().as_millis();
            let snapshot = collected.lock().await;
            record_subagent_turn(
                &session_id,
                prepared.prior_turns,
                &prepared.prompt,
                snapshot.agent_output.trim(),
            );
            Ok(format_subagent_output(
                &prepared.backend_label,
                &agent_name,
                &active_model,
                &session_id,
                &stop_reason,
                elapsed_ms,
                &snapshot,
            ))
        }
    }
}

async fn spawn_background_run(prepared: PreparedRun) -> anyhow::Result<String> {
    let job_num = NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed);
    let job_id = format!("sub_{job_num}");
    let backend_label = prepared.backend_label.clone();
    let initial_model = prepared
        .requested_model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "default".to_string());

    let job = Arc::new(BackgroundSubagentJob {
        id: job_id.clone(),
        backend: backend_label.clone(),
        model: std::sync::Mutex::new(initial_model),
        session_id: std::sync::Mutex::new(None),
        started: Instant::now(),
        finished: std::sync::Mutex::new(None),
        status: RwLock::new(JobStatus::Running),
        notify: Arc::new(Notify::new()),
        abort_handle: std::sync::Mutex::new(None),
        live_tools: Mutex::new(Vec::new()),
        live_output: Mutex::new(String::new()),
    });

    subagent_jobs()
        .lock()
        .await
        .insert(job_id.clone(), Arc::clone(&job));

    let job_for_task = Arc::clone(&job);
    let handle = tokio::spawn(async move {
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

    Ok(format!(
        "[subagent background job_id={job_id} backend={backend_label} status=running]\nUse subagent with action=\"status\" or action=\"wait\" and job_id=\"{job_id}\"."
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
        let status_label = job.status.read().await.label();
        let tools_count = job.live_tools.lock().await.len();
        let elapsed_ms = job.elapsed_ms();
        lines.push(format!(
            "- job_id={} backend={} model={} status={} elapsed={}ms tools={}",
            job.id, job.backend, model, status_label, elapsed_ms, tools_count
        ));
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
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);

    loop {
        match job.status.read().await.clone() {
            JobStatus::Completed(output) => return Ok(output),
            JobStatus::Failed(err) => bail!("{err}"),
            JobStatus::Cancelled => return Ok(format_single_job_status(&job).await),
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
    let mut out = format!(
        "[subagent job_id={} backend={} model={} status={} elapsed={}ms{session_part}]",
        job.id,
        job.backend,
        model,
        status.label(),
        elapsed_ms
    );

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

    if args.dry_run == Some(true) && (args.backend.is_some() || args.cmd.is_some()) {
        let (backend, custom_cmd) = resolve_backend_and_cmd(args)?;
        let raw_cwd = args.cwd.as_deref().unwrap_or(".");
        let cwd = guard.resolve_existing(raw_cwd)?;
        if !cwd.is_dir() {
            bail!("cwd is not a directory: {}", guard.display_rel(&cwd));
        }
        let permission = parse_permission_mode(args.permission.as_deref())?;
        let model_label = args
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default");

        lines.push(String::new());
        lines.push("[subagent dry_run]".to_string());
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

fn is_program_installed(program: &str) -> bool {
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

async fn finish_subagent_session(
    mut session: AcpSession,
    mut collector_task: tokio::task::JoinHandle<()>,
) {
    tokio::time::sleep(Duration::from_millis(20)).await;
    session.shutdown().await;
    drop(session);
    let _ = tokio::time::timeout(Duration::from_millis(250), &mut collector_task).await;
    collector_task.abort();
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

fn format_subagent_output(
    backend: &str,
    agent_name: &str,
    model: &str,
    session_id: &str,
    stop_reason: &str,
    elapsed_ms: u128,
    collected: &CollectedSubagentEvents,
) -> String {
    let mut out = if session_id.trim().is_empty() {
        format!(
            "[subagent backend={backend} agent=\"{agent_name}\" model={model} stop={stop_reason} elapsed={elapsed_ms}ms]"
        )
    } else {
        format!(
            "[subagent backend={backend} agent=\"{agent_name}\" model={model} stop={stop_reason} elapsed={elapsed_ms}ms session={session_id}]"
        )
    };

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
        let text = format_subagent_output(
            "claude",
            "claude-code",
            "sonnet",
            "sess-123",
            "end_turn",
            420,
            &collected,
        );
        assert!(text.starts_with(
            "[subagent backend=claude agent=\"claude-code\" model=sonnet stop=end_turn elapsed=420ms session=sess-123]"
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
            model: std::sync::Mutex::new("default".to_string()),
            session_id: std::sync::Mutex::new(None),
            started: Instant::now() - Duration::from_millis(50),
            finished: std::sync::Mutex::new(None),
            status: RwLock::new(JobStatus::Running),
            notify: Arc::new(Notify::new()),
            abort_handle: std::sync::Mutex::new(None),
            live_tools: Mutex::new(Vec::new()),
            live_output: Mutex::new(String::new()),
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
}
