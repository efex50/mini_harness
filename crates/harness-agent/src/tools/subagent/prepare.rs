use super::*;
use crate::backends::account_family;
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
    /// The caller's bug sink, tagged with the child's role. Carried here because spawned runs
    /// do not see the caller's task-locals.
    pub(super) bug_sink: Option<Arc<dyn crate::tools::BugSink>>,
    /// The caller's live agent tracker context, captured before any `tokio::spawn`.
    pub(super) tracker_ctx: Option<crate::tools::agent_tracker::AgentTrackerContext>,
    /// Parent account inherited by child runs when `CacheRobin` is active.
    pub(super) parent_account: Option<String>,
    /// Parent-account routing policy (`auto`, `parent`, or `spread`).
    pub(super) account_policy: crate::accounts::ParentAccountPolicy,
    /// Raw role spec forwarded to the remote server (never resolved locally).
    pub(super) remote_role: Option<String>,
    /// Explicit backend override only (`None` lets the remote server resolve role/default).
    pub(super) remote_backend_override: Option<BackendPreset>,
    /// Original subagent arguments (used to re-resolve role candidates on in-band quota failover).
    pub(super) original_args: SubagentArgs,
    /// Inherited parent tool allowlist (used when re-preparing on in-band quota failover).
    pub(super) parent_allowed_tools: Option<Vec<String>>,
}

pub(super) struct Forward {
    pub(super) client: BrokerClient,
    pub(super) spec: SubagentArgs,
    pub(super) workspace_root: std::path::PathBuf,
    pub(super) allow_outside: bool,
    pub(super) allowed_tools: Option<Vec<String>>,
}

/// Role/reasoning/account facts reported in result headers.
pub(super) struct RunMeta {
    pub(super) role: String,
    pub(super) reasoning: Option<String>,
    pub(super) note: Option<String>,
    pub(super) account: Option<String>,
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

/// Resolves `advisor_role` (or configured `role_candidates["advisor"]` when `advisor=true`
/// without explicit advisor backend/model overrides) to advisor backend/model/reasoning.
pub(super) fn resolve_advisor_role(args: &SubagentArgs) -> anyhow::Result<Option<RoleSelection>> {
    let settings = crate::settings::load_settings();
    if let Some(role) = non_empty_opt(args.advisor_role.as_deref()) {
        let sel = roles::resolve_role_with_eval(
            Some(&role),
            args.advisor_backend.as_deref(),
            args.advisor_model.as_deref(),
            None,
            false,
            &settings,
            |b, m, a| roles::local_candidate_eval(&settings, b, m, a),
        )?;
        return Ok((sel.role != roles::ROLE_CUSTOM).then_some(sel));
    }
    if args.advisor == Some(true)
        && non_empty_opt(args.advisor_backend.as_deref()).is_none()
        && non_empty_opt(args.advisor_model.as_deref()).is_none()
        && non_empty_opt(settings.advisor_backend.as_deref()).is_none()
        && non_empty_opt(settings.advisor_model.as_deref()).is_none()
    {
        let loaded = crate::settings::load_effective_role_candidates(&settings);
        if loaded.for_role(roles::ROLE_ADVISOR).is_some() {
            let sel = roles::resolve_role_with_loaded_eval(
                Some(roles::ROLE_ADVISOR),
                None,
                None,
                None,
                false,
                &settings,
                &loaded,
                |b, m, a| roles::local_candidate_eval(&settings, b, m, a),
            )?;
            return Ok(Some(sel));
        }
    }
    Ok(None)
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
    let explicit_account = non_empty_opt(args.account.as_deref()).is_some();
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
    } else if explicit_account {
        // Explicit `--account` disables candidate list auto-routing.
        roles::resolve_role_with(
            args.role.as_deref(),
            args.backend.as_deref(),
            args.model.as_deref(),
            args.reasoning.as_deref(),
            has_cmd,
            &settings,
            roles::local_backend_health,
        )
    } else {
        roles::resolve_role_with_eval(
            args.role.as_deref(),
            args.backend.as_deref(),
            args.model.as_deref(),
            args.reasoning.as_deref(),
            has_cmd,
            &settings,
            |b, m, a| roles::local_candidate_eval(&settings, b, m, a),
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

    let custom_cmd = non_empty_opt(args.cmd.as_deref());
    let is_remote_acp = remote.is_some() && custom_cmd.is_none();
    let account_policy = parse_account_policy(args.account_policy.as_deref())?;
    let pinned_account = non_empty_opt(args.account.as_deref());
    let (selection, backend, custom_cmd, remote_role, remote_backend_override, backend_label) =
        if is_remote_acp {
            let rp = plan_remote_run(args)?;
            let label = rp
                .backend_override
                .map(|b| b.to_string())
                .unwrap_or_else(|| rp.selection.role.clone());
            (
                rp.selection,
                rp.backend_override.unwrap_or(BackendPreset::Agy),
                None,
                rp.raw_role,
                rp.backend_override,
                label,
            )
        } else {
            let selection = select_role(args, remote.is_some())?;
            let (backend, custom_cmd) = resolve_backend_and_cmd(args, &selection)?;
            let label = backend.to_string();
            (selection, backend, custom_cmd, None, None, label)
        };
    let research = selection.role == roles::ROLE_RESEARCH;
    if research {
        if guard.confined() {
            bail!("role `research` is not available in confined projects");
        }
        if guard.scope().net_policy() == NetPolicy::Off {
            bail!(
                "research subagent requires network policy ask or on (currently off); enable via --net ask|on, /net ask|on, or /projects net <id> ask|on"
            );
        }
    }

    let pinned_account = pinned_account.or_else(|| selection.account.clone());
    if let Some(ref pin) = pinned_account {
        validate_subagent_pinned_account(pin, is_remote_acp, backend, remote_backend_override)?;
    }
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
        format_advisor_prompt(
            &task,
            adv.effective_max_calls(),
            adv.backend.as_deref(),
            adv.model.as_deref(),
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
    let child_allowed_tools = match parent_allowed_tools.as_ref() {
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
        account: pinned_account.clone(),
        role_fallback: (!is_remote_acp && selection.model_source != roles::ModelSource::Explicit)
            .then(|| selection.role.clone()),
    };

    let raw_parent_account = crate::accounts::current_parent_account()
        .or_else(|| remote.as_ref().and_then(|r| r.parent_account.clone()));
    let parent_account = resolve_child_parent_account(
        raw_parent_account,
        pinned_account.as_deref(),
        account_policy,
        is_remote_acp,
        selection.model.as_deref(),
    );

    let bug_sink = crate::tools::bug_report::current_bug_sink()
        .map(|sink| crate::tools::bug_report::with_role(sink, &selection.role));
    let tracker_ctx = crate::tools::agent_tracker::resolve_caller_tracker(remote.as_ref());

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
        bug_sink,
        tracker_ctx,
        parent_account,
        account_policy,
        remote_role,
        remote_backend_override,
        original_args: args.clone(),
        parent_allowed_tools,
    })
}

pub(super) fn validate_subagent_pinned_account(
    pin: &str,
    is_remote_acp: bool,
    local_backend: BackendPreset,
    remote_backend_override: Option<BackendPreset>,
) -> anyhow::Result<()> {
    if crate::accounts::validate_name(pin).is_err() {
        bail!("invalid account name");
    }
    if is_remote_acp {
        if let Some(b) = remote_backend_override
            && account_family(b).is_none()
        {
            bail!("account `{pin}` is not available for backend {b}");
        }
        return Ok(());
    }
    if account_family(local_backend).is_none() {
        bail!("account `{pin}` is not available for backend {local_backend}");
    }
    let store = crate::accounts::AccountStore::open_for_runtime().map_err(|_| {
        anyhow::anyhow!("account `{pin}` is not available for backend {local_backend}")
    })?;
    crate::accounts::validate_pinned_account(&store, local_backend, pin)?;
    Ok(())
}

fn resolve_child_parent_account(
    raw_parent: Option<String>,
    pinned_account: Option<&str>,
    policy: crate::accounts::ParentAccountPolicy,
    is_remote_acp: bool,
    model: Option<&str>,
) -> Option<String> {
    if pinned_account.is_some() || policy == crate::accounts::ParentAccountPolicy::Spread {
        return None;
    }
    let parent = raw_parent?;
    if is_remote_acp
        && policy == crate::accounts::ParentAccountPolicy::Auto
        && let Ok(store) = crate::accounts::AccountStore::open_for_runtime()
    {
        let min_pct = crate::accounts::CacheRobinTuning::effective().parent_affinity_min_quota_pct;
        if !crate::accounts::parent_account_is_comfortable(&store, &parent, model, min_pct) {
            return None;
        }
    }
    Some(parent)
}

struct RemotePlan {
    selection: RoleSelection,
    raw_role: Option<String>,
    backend_override: Option<BackendPreset>,
}

/// Validates role/backend syntax for a remote subagent without reading local role settings.
fn plan_remote_run(args: &SubagentArgs) -> anyhow::Result<RemotePlan> {
    let mut backend = non_empty_opt(args.backend.as_deref());
    let model = non_empty_opt(args.model.as_deref());
    let reasoning = non_empty_opt(args.reasoning.as_deref());
    let raw_role_arg = non_empty_opt(args.role.as_deref());

    let mut role_name = raw_role_arg.as_deref().map(|r| r.to_ascii_lowercase());
    let mut spec_backend: Option<String> = None;
    if let Some(r) = role_name.take() {
        let (name, b) = roles::split_role_spec(&r);
        role_name = Some(name);
        spec_backend = b;
    } else if let Some(b) = backend.clone() {
        let (name, sb) = roles::split_role_spec(&b);
        if crate::settings::SUBAGENT_ROLES.contains(&name.as_str()) && name != roles::ROLE_CUSTOM {
            role_name = Some(name);
            spec_backend = sb;
            backend = None;
        }
    }

    let mut role_name = role_name.unwrap_or_else(|| roles::ROLE_CUSTOM.to_string());
    if role_name == "manager" {
        role_name = "designer".to_string();
    }
    if !crate::settings::SUBAGENT_ROLES.contains(&role_name.as_str()) {
        bail!(
            "unknown subagent role `{role_name}` (expected one of: {})",
            crate::settings::SUBAGENT_ROLES.join(", ")
        );
    }
    if let (Some(a), Some(b)) = (&spec_backend, &backend)
        && !a.eq_ignore_ascii_case(b)
    {
        bail!("conflicting backends: role spec says `{a}` but backend is `{b}`");
    }

    let explicit_backend_str = spec_backend.or(backend);
    let backend_override = explicit_backend_str
        .as_deref()
        .map(parse_backend_name)
        .transpose()?;
    if role_name != roles::ROLE_CUSTOM
        && let Some(preset) = backend_override
    {
        roles::role_backend_id(preset)?;
    }
    if backend_override == Some(BackendPreset::Custom) {
        bail!("custom backend requires a non-empty custom command");
    }

    let raw_role = match raw_role_arg {
        Some(r) => {
            let base = r.split('/').next().map(str::trim).unwrap_or("");
            (!base.is_empty()).then(|| base.to_string())
        }
        None => (role_name != roles::ROLE_CUSTOM).then(|| role_name.clone()),
    };
    let model_source = if model.is_some() {
        roles::ModelSource::Explicit
    } else {
        roles::ModelSource::RoleDefault
    };
    let selection = RoleSelection {
        role: role_name,
        backend: backend_override.map(|b| b.to_string()),
        model,
        reasoning,
        account: None,
        model_source,
        note: None,
    };
    Ok(RemotePlan {
        selection,
        raw_role,
        backend_override,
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

#[cfg(test)]
mod remote_tests {
    use super::*;

    #[tokio::test]
    async fn prepare_run_remote_forwards_raw_role_model_reasoning_explicit_backend_and_parent_account()
     {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        // Unpinned role: forwarded raw, backend_override stays None, model/reasoning stay None.
        let p = crate::accounts::with_parent_account(Some("parent-acc".to_string()), async {
            prepare_run_with_allowed(
                &guard,
                &SubagentArgs {
                    role: Some("coder".to_string()),
                    prompt: "do work".to_string(),
                    ..Default::default()
                },
                0,
                Some(RemoteSubagentTarget::default()),
                None,
            )
        })
        .await
        .unwrap();
        assert_eq!(p.remote_role.as_deref(), Some("coder"));
        assert_eq!(p.remote_backend_override, None);
        assert_eq!(p.config.model, None);
        assert_eq!(p.config.reasoning, None);
        assert_eq!(p.config.role_fallback, None);
        assert_eq!(p.parent_account.as_deref(), Some("parent-acc"));

        // Explicit role/backend + raw model/reasoning: splits cleanly and preserves overrides.
        let p2 = prepare_run_with_allowed(
            &guard,
            &SubagentArgs {
                role: Some("designer/claude".to_string()),
                model: Some("opus".to_string()),
                reasoning: Some("max".to_string()),
                prompt: "review".to_string(),
                ..Default::default()
            },
            0,
            Some(RemoteSubagentTarget::default()),
            None,
        )
        .unwrap();
        assert_eq!(p2.remote_role.as_deref(), Some("designer"));
        assert_eq!(p2.remote_backend_override, Some(BackendPreset::Claude));
        assert_eq!(p2.config.model.as_deref(), Some("opus"));
        assert_eq!(p2.config.reasoning.as_deref(), Some("max"));
        assert!(p2.prompt.starts_with(roles::manager_directive()));

        // Convenience `backend: "fast"` form works remotely too.
        let p3 = prepare_run_with_allowed(
            &guard,
            &SubagentArgs {
                backend: Some("fast".to_string()),
                prompt: "quick".to_string(),
                ..Default::default()
            },
            0,
            Some(RemoteSubagentTarget::default()),
            None,
        )
        .unwrap();
        assert_eq!(p3.remote_role.as_deref(), Some("fast"));
        assert_eq!(p3.remote_backend_override, None);

        // `advisor` works remotely and gets the advisor directive prefix.
        let p4 = prepare_run_with_allowed(
            &guard,
            &SubagentArgs {
                role: Some("advisor".to_string()),
                prompt: "review architecture".to_string(),
                ..Default::default()
            },
            0,
            Some(RemoteSubagentTarget::default()),
            None,
        )
        .unwrap();
        assert_eq!(p4.remote_role.as_deref(), Some("advisor"));
        assert_eq!(p4.remote_backend_override, None);
        assert!(p4.prompt.starts_with(roles::advisor_directive()));
    }

    #[test]
    fn remote_research_keeps_the_read_only_intersection_and_disables_native_tools() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        guard.scope().set_net_policy(NetPolicy::Ask);
        for (role, backend) in [
            ("research", None),
            ("research/claude", Some(BackendPreset::Claude)),
        ] {
            let prepared = prepare_run_with_allowed(
                &guard,
                &SubagentArgs {
                    role: Some(role.into()),
                    prompt: "search".into(),
                    allow_agent_tools: Some(true),
                    ..Default::default()
                },
                0,
                Some(RemoteSubagentTarget::default()),
                Some(vec![
                    "read".into(),
                    "search".into(),
                    "edit".into(),
                    "shell".into(),
                ]),
            )
            .unwrap();
            assert_eq!(prepared.remote_role.as_deref(), Some(roles::ROLE_RESEARCH));
            assert_eq!(prepared.remote_backend_override, backend);
            assert_eq!(
                prepared.config.allowed_tools,
                Some(vec!["read".into(), "search".into()])
            );
            assert!(!prepared.config.allow_agent_tools);
            assert!(prepared.prompt.starts_with(roles::RESEARCH_DIRECTIVE));
        }
    }

    #[test]
    fn remote_research_refuses_net_off_confined_projects_and_custom_commands() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let mut args = SubagentArgs {
            role: Some("research".into()),
            prompt: "search".into(),
            ..Default::default()
        };
        let remote = Some(RemoteSubagentTarget::default());

        let err = prepare_run(&guard, &args, 0, remote.clone()).err().unwrap();
        assert!(err.to_string().contains("currently off"), "{err}");

        guard.scope().set_net_policy(NetPolicy::Ask);
        args.cmd = Some("custom-acp".into());
        let err = prepare_run(&guard, &args, 0, remote.clone()).err().unwrap();
        assert!(err.to_string().contains("`cmd` can only be used"), "{err}");

        args.cmd = None;
        let scope = harness_core::tools::ScopeSet::new();
        scope.set_confined();
        scope.set_net_policy(NetPolicy::Ask);
        let confined = WorkspaceGuard::with_scope(dir.path().to_path_buf(), false, scope).unwrap();
        let err = prepare_run(&confined, &args, 0, remote).err().unwrap();
        assert!(err.to_string().contains("confined projects"), "{err}");
    }

    #[test]
    fn remote_role_keeps_adapter_presets_and_shared_eligibility() {
        let mut args = SubagentArgs {
            role: Some("coder/gemini-acp".into()),
            ..Default::default()
        };
        let plan = plan_remote_run(&args).unwrap();
        assert_eq!(plan.backend_override, Some(BackendPreset::Gemini));
        assert_eq!(plan.selection.backend.as_deref(), Some("gemini"));

        args.role = Some("coder/custom".into());
        let remote_error = plan_remote_run(&args).err().unwrap().to_string();
        let role_error = roles::role_backend_id(BackendPreset::Custom)
            .unwrap_err()
            .to_string();
        assert_eq!(remote_error, role_error);
    }

    #[test]
    fn advisor_prompt_prefix_uses_registry_facts_and_is_deterministic() {
        use crate::tools::{HARNESS_TOOL_NAMES, SubagentAction};

        let advise = SubagentAction::Advise.as_str();
        assert!(HARNESS_TOOL_NAMES.contains(&"subagent"));
        assert!(SubagentAction::ALL.contains(&SubagentAction::Advise));
        assert!(
            ADVISOR_PROMPT_PREFIX.contains(&format!("`subagent(action=\"{advise}\"")),
            "{ADVISOR_PROMPT_PREFIX}"
        );
        assert!(
            !ADVISOR_PROMPT_PREFIX.contains('{') && !ADVISOR_PROMPT_PREFIX.contains('}'),
            "{ADVISOR_PROMPT_PREFIX}"
        );

        let a1 = format_advisor_prompt("line1\r\nline2", 3, Some("claude"), Some("opus"));
        let a2 = format_advisor_prompt("line1\r\nline2", 3, Some("claude"), Some("opus"));
        assert_eq!(a1, a2);
        assert!(!a1.contains("\r\n"), "{a1}");
        assert!(!a1.contains('{') && !a1.contains('}'), "{a1}");
        assert!(a1.starts_with(ADVISOR_PROMPT_PREFIX));
        assert!(a1.ends_with(&format!(
            "[Advisor limits] up to 3 {advise} call(s); advisor: claude/opus."
        )));

        let b = format_advisor_prompt("other", 5, None, None);
        assert!(b.starts_with(ADVISOR_PROMPT_PREFIX));
        assert!(b.ends_with(&format!(
            "[Advisor limits] up to 5 {advise} call(s); advisor: default/default."
        )));
    }
}
