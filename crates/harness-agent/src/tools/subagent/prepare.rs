use super::*;
use harness_core::net_policy::NetPolicy;

pub(super) struct PreparedRun {
    pub(super) config: HarnessConfig,
    pub(super) sub_guard: WorkspaceGuard,
    pub(super) backend_label: String,
    pub(super) prompt: String,
    pub(super) prior_turns: Option<SessionTurns>,
    pub(super) has_resume: bool,
    /// `None` = no timeout (background job without explicit `timeout_ms`).
    pub(super) timeout_ms: Option<u64>,
    pub(super) next_depth: usize,
    pub(super) requested_model: Option<String>,
    pub(super) remote: Option<RemoteSubagentTarget>,
    pub(super) advisor: Option<crate::fleet::proto::AdvisorPolicy>,
    pub(super) selection: RoleSelection,
    pub(super) pool_ttl: Duration,
    pub(super) stagger_enabled: bool,
    pub(super) stagger_leader: Option<Arc<StaggerGate>>,
    pub(super) primer: Option<Primer>,
    /// Role-filtered skills; `None` when there are none.
    pub(super) skills: Option<Arc<SkillIndex>>,
    /// Broker task that asked for this run (C13).
    pub(super) parent_task: Option<u64>,
    /// Set in a nested harness: run on the root broker instead of locally.
    pub(super) forward: Option<Forward>,
    /// Guard of the caller, the child's possible L1 decider.
    pub(super) parent_guard: WorkspaceGuard,
    pub(super) scope_grants: Vec<ScopeGrantSpec>,
    /// Root decider inherited from the caller.
    pub(super) context: Option<EscalationContext>,
    /// Always `None`: subagents must never inherit `telegram_reply`.
    pub(super) tg_reply: Option<Arc<dyn crate::tools::TgReplySink>>,
    /// Parent account inherited by child runs when `CacheRobin` is active.
    pub(super) parent_account: Option<String>,
}

pub(super) struct Forward {
    pub(super) client: BrokerClient,
    pub(super) spec: SubagentArgs,
    pub(super) workspace_root: std::path::PathBuf,
    pub(super) allow_outside: bool,
    pub(super) allowed_tools: Option<Vec<String>>,
}

/// Role/reasoning facts reported in result headers.
pub(super) struct RunMeta {
    pub(super) role: String,
    pub(super) reasoning: Option<String>,
    pub(super) note: Option<String>,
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
pub(super) fn resolve_advisor_role(args: &SubagentArgs) -> anyhow::Result<Option<RoleSelection>> {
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
/// `0` disables the upper bound (unlimited).
pub fn effective_max_timeout_ms() -> u64 {
    let raw = std::env::var(MAX_TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or_else(|| crate::settings::load_settings().max_timeout_ms());
    if raw == 0 { 0 } else { raw.max(MIN_TIMEOUT_MS) }
}

/// Foreground default: 120 s. Background jobs without an explicit `timeout_ms` run unbounded.
/// `requested == Some(0)` explicitly disables the timeout (unbounded), even for foreground runs.
/// `max_ms == 0` disables the upper bound cap.
pub(super) fn resolve_timeout(
    requested: Option<u64>,
    background: bool,
    max_ms: u64,
) -> Option<u64> {
    match requested {
        Some(0) => None,
        Some(ms) if max_ms == 0 => Some(ms.max(MIN_TIMEOUT_MS)),
        Some(ms) => Some(ms.clamp(MIN_TIMEOUT_MS, max_ms.max(MIN_TIMEOUT_MS))),
        None if background => None,
        None if max_ms == 0 => Some(DEFAULT_TIMEOUT_MS),
        None => Some(DEFAULT_TIMEOUT_MS.min(max_ms.max(MIN_TIMEOUT_MS))),
    }
}

/// Role resolution for the current call. Remote targets cannot be probed locally, so
/// availability is assumed there.
pub(super) fn select_role(
    args: &SubagentArgs,
    remote_or_worker: bool,
) -> anyhow::Result<RoleSelection> {
    let settings = crate::settings::load_settings();
    let has_cmd = non_empty_opt(args.cmd.as_deref()).is_some();
    if remote_or_worker {
        roles::resolve_role_with(
            args.role.as_deref(),
            args.backend.as_deref(),
            args.model.as_deref(),
            args.reasoning.as_deref(),
            has_cmd,
            &settings,
            |_| roles::BackendHealth::Ready,
        )
    } else {
        roles::resolve_role_with(
            args.role.as_deref(),
            args.backend.as_deref(),
            args.model.as_deref(),
            args.reasoning.as_deref(),
            has_cmd,
            &settings,
            roles::local_backend_health,
        )
    }
}

#[cfg(test)]
pub(super) fn prepare_run(
    guard: &WorkspaceGuard,
    args: &SubagentArgs,
    current_depth: usize,
    remote: Option<RemoteSubagentTarget>,
) -> anyhow::Result<PreparedRun> {
    prepare_run_with_allowed(guard, args, current_depth, remote, None)
}

pub(super) fn prepare_run_with_allowed(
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
    let research = selection.role == roles::ROLE_RESEARCH;
    if research && remote.is_some() {
        // A remote target cannot be held to the research tool allowlist.
        bail!("role `research` is not available for remote subagents");
    }
    if research && guard.scope().net_policy() == NetPolicy::Off {
        bail!(
            "research subagent requires network policy ask or on (currently off); enable via --net ask|on, /net ask|on, or /projects net <id> ask|on"
        );
    }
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

    let cli_tools = super::super::Toolset::Cli.harness_tools();
    let child_allowed_tools = match parent_allowed_tools {
        Some(parent) => {
            let normalized: Vec<String> = parent
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            let canonical_parent: Vec<String> = super::super::HARNESS_TOOL_NAMES
                .iter()
                .copied()
                .filter(|t| normalized.iter().any(|p| p == t))
                .map(str::to_string)
                .collect();
            super::super::intersect_tools(&cli_tools, &canonical_parent)
        }
        None => cli_tools,
    };
    // Local tools of a researcher are read-only; the web tools travel as opt-in extras.
    let child_allowed_tools = if research {
        super::super::intersect_tools(
            &child_allowed_tools,
            &super::super::Toolset::ReadOnly.harness_tools(),
        )
    } else {
        child_allowed_tools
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
        // Built-in agent tools would bypass the researcher's allowlist.
        allow_agent_tools: !research && args.allow_agent_tools.unwrap_or(false),
        allow_outside_workspace: guard.allow_outside(),
        show_thoughts: false,
        disable_mcp: false,
        model: selection.model.clone(),
        reasoning: selection.reasoning.clone(),
        resume_session,
        persist_history: false,
        allowed_tools: Some(child_allowed_tools),
        account: None,
        role_fallback: (selection.model_source != roles::ModelSource::Explicit)
            .then(|| selection.role.clone()),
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
        // Security invariant: subagents never inherit `telegram_reply` from a parent session.
        tg_reply: None,
        parent_account: crate::accounts::current_parent_account(),
    })
}

/// Places `block` between the leading role directive (if any) and the rest of `prompt`.
pub(super) fn insert_after_directive(prompt: &str, directive: Option<&str>, block: &str) -> String {
    let split = directive
        .filter(|d| prompt.starts_with(d))
        .and_then(|d| prompt[d.len()..].strip_prefix("\n\n"));
    match (directive, split) {
        (Some(directive), Some(rest)) => format!("{directive}\n\n{block}{rest}"),
        _ => format!("{block}{prompt}"),
    }
}

pub(super) fn resolve_backend_and_cmd(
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
