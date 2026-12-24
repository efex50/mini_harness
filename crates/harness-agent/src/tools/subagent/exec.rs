use super::*;
use crate::tools::{SubagentAction, browser, web};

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
    let action = SubagentAction::parse(args.action.as_deref().unwrap_or_default())?;

    match action {
        SubagentAction::List => handle_background_list_jobs().await,
        SubagentAction::Primer => match args.prompt.trim() {
            arg @ ("" | "status" | "show" | "refresh") => primer::command(guard.root(), arg),
            _ => bail!("action \"primer\" accepts prompt 'status', 'show' or 'refresh'"),
        },
        SubagentAction::ListBackends => format_backend_catalog(guard, &args, remote.as_ref()),
        SubagentAction::Status => subagent_status(args.job_id.as_deref()).await,
        SubagentAction::Wait => subagent_wait(args.job_id.as_deref(), args.timeout_ms).await,
        SubagentAction::Cancel => subagent_cancel(args.job_id.as_deref()).await,
        SubagentAction::Message => {
            subagent_message(args.job_id.as_deref(), &args.prompt, args.mode.as_deref()).await
        }
        SubagentAction::Grant | SubagentAction::Deny => {
            let request_id = non_empty_opt(args.request_id.as_deref())
                .with_context(|| format!("action \"{}\" requires request_id", action.as_str()))?;
            subagent_broker::broker().decide(
                &request_id,
                subagent_broker::current_task(),
                guard,
                action == SubagentAction::Grant,
            )
        }
        SubagentAction::Advise => {
            Box::pin(handle_advise(
                guard,
                &args,
                current_depth,
                remote,
                advisor_runtime,
            ))
            .await
        }
        SubagentAction::Run => {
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
                let _ = parse_account_policy(args.account_policy.as_deref())?;
                if non_empty_opt(args.account.as_deref()).is_some() {
                    bail!("account pinning is not supported with worker");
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
                if selection.role == roles::ROLE_RESEARCH {
                    bail!("role `research` is not available on remote workers");
                }
                let target = super::super::fleet::resolve_fleet_target(None, remote.as_ref());
                let timeout_secs = match args.timeout_ms {
                    Some(0) => 0,
                    Some(ms) => ms.div_ceil(1000).max(1),
                    None => 1800,
                };
                let tracker_guard = crate::tools::agent_tracker::resolve_caller_tracker(
                    remote.as_ref(),
                )
                .map(|ctx| {
                    let g = ctx.tracker.register_subagent(
                        ctx.parent_id.as_deref(),
                        &selection.role,
                        selection.backend.as_deref().unwrap_or(""),
                        selection.model.as_deref(),
                        None,
                    );
                    g.set_step_thinking();
                    g
                });
                let res = crate::fleet::ctl::call_fleet_prompt(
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
                if let Some(ref g) = tracker_guard {
                    match &res {
                        Ok(_) => g.finish_ok(),
                        Err(_) => g.finish_failed(),
                    }
                }
                return res;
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
            Box::pin(execute_prepared_run(prepared, None)).await
        }
    }
}

/// Erased: the nested scopes around a session open otherwise exceed the compiler's type depth.
type SessionOpen<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<AcpSession>> + Send + 'a>>;

/// Runs a request received by the root broker, which has already admitted it.
pub(crate) async fn run_forwarded(
    run: ForwardedRun,
) -> (anyhow::Result<String>, crate::acp::TokenUsage) {
    let mut used = crate::acp::TokenUsage::default();
    let broker = subagent_broker::broker();
    // A forwarded run stays attenuated by the task that asked for it.
    let parent_task_id = broker.task(run.task_id).and_then(|t| t.parent);
    let parent = parent_task_id.and_then(|p| broker.task_binding(p));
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
    // The broker task that spawned the nested harness lends its bug sink; an unknown caller
    // gets none rather than another task's ticket.
    let bug_sink = parent.as_ref().and_then(|b| b.bug_sink.clone());
    // Nested subagents whose parent broker task is unknown attach to the root tracker's top node.
    let tracker_ctx = parent_task_id
        .and_then(crate::tools::agent_tracker::tracker_for_broker_task)
        .or_else(crate::tools::agent_tracker::current_agent_tracker)
        .or_else(|| crate::tools::agent_tracker::tracker_for_unknown_parent(&run.workspace_root));
    let prepared = guard.and_then(|guard| {
        prepare_run_with_allowed(&guard, &run.spec, run.depth, None, run.allowed_tools)
    });
    let result = match prepared {
        Ok(mut prepared) => {
            prepared.parent_task = None;
            prepared.bug_sink = bug_sink
                .map(|sink| crate::tools::bug_report::with_role(sink, &prepared.selection.role));
            prepared.tracker_ctx = tracker_ctx;
            if let Some(context) = parent.and_then(|b| b.context) {
                prepared.context = Some(context);
            }
            let node_guard = register_node_for_run(&prepared);
            let res = Box::pin(execute_admitted(
                prepared,
                None,
                run.task_id,
                run.progress_tx,
                &mut used,
                node_guard.as_ref(),
            ))
            .await;
            if let Some(ref node) = node_guard {
                match &res {
                    Ok(_) => node.finish_ok(),
                    Err(_) => node.finish_failed(),
                }
            }
            res
        }
        Err(err) => Err(err),
    };
    (result, used)
}

pub(super) fn register_node_for_run(
    prepared: &PreparedRun,
) -> Option<crate::tools::agent_tracker::AgentGuard> {
    let ctx = prepared.tracker_ctx.as_ref()?;
    Some(ctx.tracker.register_subagent(
        ctx.parent_id.as_deref(),
        &prepared.selection.role,
        &prepared.backend_label,
        prepared.requested_model.as_deref(),
        prepared.config.account.as_deref(),
    ))
}

/// Forwards to the root broker when nested, otherwise admits through the local one (C13).
pub(super) async fn execute_prepared_run(
    prepared: PreparedRun,
    bg_job: Option<Arc<BackgroundSubagentJob>>,
) -> anyhow::Result<String> {
    execute_prepared_run_tracked(prepared, bg_job, None).await
}

pub(super) async fn execute_prepared_run_tracked(
    mut prepared: PreparedRun,
    bg_job: Option<Arc<BackgroundSubagentJob>>,
    node_guard: Option<crate::tools::agent_tracker::AgentGuard>,
) -> anyhow::Result<String> {
    if let Some(fwd) = prepared.forward.take() {
        let depth = prepared.next_depth - 1;
        let on_progress = bg_job.as_ref().map(|job| {
            *harness_core::sync::lock_or_recover(&job.forwarded_broker, "subagent-job-broker") =
                Some(fwd.client.clone());
            let (tx, mut rx) = mpsc::unbounded_channel::<BrokerProgress>();
            let job_clone = Arc::clone(job);
            tokio::spawn(async move {
                while let Some(note) = rx.recv().await {
                    if note.task_id > 0 && job_clone.task_id.load(Ordering::SeqCst) == 0 {
                        job_clone.task_id.store(note.task_id, Ordering::SeqCst);
                        job_clone.notify.notify_waiters();
                    }
                }
            });
            tx
        });
        match fwd
            .client
            .run_with_allowed_and_progress(
                &fwd.spec,
                &fwd.workspace_root,
                fwd.allow_outside,
                depth,
                fwd.allowed_tools.as_deref(),
                on_progress,
            )
            .await
        {
            Ok((output, _usage)) => return Ok(output),
            Err(ForwardError::Failed(err)) => return Err(err),
            Err(ForwardError::Unreachable(err)) => {
                if let Some(job) = &bg_job {
                    *harness_core::sync::lock_or_recover(
                        &job.forwarded_broker,
                        "subagent-job-broker",
                    ) = None;
                }
                eprintln!(
                    "[broker] warning: {} unreachable ({err}); running the subagent locally",
                    fwd.client.sock.display()
                );
            }
        }
    }
    let node_guard = node_guard.or_else(|| register_node_for_run(&prepared));
    let ticket = match subagent_broker::broker()
        .admit(prepared.parent_task, prepared.next_depth - 1)
        .await
    {
        Ok(t) => t,
        Err(err) => {
            if let Some(ref node) = node_guard {
                node.finish_failed();
            }
            return Err(err);
        }
    };
    let mut used = crate::acp::TokenUsage::default();
    let cancelled = ticket.cancelled();
    let result = tokio::select! {
        result = Box::pin(execute_admitted(
            prepared,
            bg_job,
            ticket.id(),
            None,
            &mut used,
            node_guard.as_ref(),
        )) => result,
        _ = cancelled => {
            if let Some(ref node) = node_guard {
                node.finish_failed();
            }
            bail!("subagent task was cancelled with its parent");
        }
    };
    if let Some(ref node) = node_guard {
        match &result {
            Ok(_) => node.finish_ok(),
            Err(_) => node.finish_failed(),
        }
    }
    ticket.finish(used).await;
    result
}

const MAX_QUOTA_FAILOVER_ATTEMPTS: usize = 4;

pub(super) async fn execute_admitted(
    mut prepared: PreparedRun,
    bg_job: Option<Arc<BackgroundSubagentJob>>,
    task_id: u64,
    progress_tx: Option<mpsc::Sender<BrokerProgress>>,
    used: &mut crate::acp::TokenUsage,
    node: Option<&crate::tools::agent_tracker::AgentGuard>,
) -> anyhow::Result<String> {
    let mut seen_accounts: Vec<String> = Vec::new();
    let mut retry_exclude: Vec<String> = Vec::new();
    let mut seen_candidates: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    let mut attempt = 0usize;
    let job_inbox = bg_job
        .as_ref()
        .map(|job| job.inbox())
        .unwrap_or_else(|| Arc::new(harness_core::inbox::AgentInbox::with_defaults()));

    loop {
        if let Some(node) = node {
            node.set_session_info(
                Some(&prepared.backend_label),
                prepared.requested_model.as_deref(),
                Some(prepared.config.account.as_deref()),
            );
            if attempt > 0 {
                node.set_step_starting();
            }
        }
        let prev_backend = prepared.backend_label.clone();
        let prev_model = prepared.requested_model.clone();
        let prev_pin = prepared.config.account.clone();
        let mut attempt_used = crate::acp::TokenUsage::default();
        let res = crate::accounts::with_excluded_accounts(
            retry_exclude.clone(),
            Box::pin(execute_admitted_once(
                &prepared,
                bg_job.clone(),
                task_id,
                progress_tx.clone(),
                &mut attempt_used,
                &job_inbox,
                node,
            )),
        )
        .await;
        used.add(&attempt_used);

        let err = match res {
            Ok(output) => return Ok(output),
            Err(err) => err,
        };
        let Some(in_band) = err.downcast_ref::<crate::accounts::InBandQuotaError>() else {
            return Err(err);
        };
        attempt += 1;
        if prepared.has_resume
            || prepared.config.custom_cmd.is_some()
            || attempt >= MAX_QUOTA_FAILOVER_ATTEMPTS
        {
            return Err(err);
        }
        let failed_account = in_band.account.clone().or(prev_pin.clone());
        if let Some(ref acct) = failed_account
            && !seen_accounts.iter().any(|a| a == acct)
        {
            seen_accounts.push(acct.clone());
        }
        seen_candidates.push((
            prev_backend.clone(),
            prev_model.clone(),
            failed_account.clone(),
        ));

        if prepared.remote.is_none()
            && let (Some(acct), Some(family), Ok(store)) = (
                failed_account.as_deref(),
                crate::accounts::AccountBackend::from_preset(prepared.config.backend),
                crate::accounts::AccountStore::open_for_runtime(),
            )
        {
            crate::accounts::mark_session_quota_group_exhausted(
                &store,
                acct,
                family,
                prev_model.as_deref(),
                crate::accounts::parse_reset_time_now(&in_band.warning),
            );
        }

        let mut next_exclude = seen_accounts.clone();
        let next_res = crate::accounts::with_excluded_accounts(
            seen_accounts.clone(),
            Box::pin(async {
                prepare_run_with_allowed(
                    &prepared.parent_guard,
                    &prepared.original_args,
                    prepared.next_depth.saturating_sub(1),
                    prepared.remote.clone(),
                    prepared.parent_allowed_tools.clone(),
                )
            }),
        )
        .await;
        let mut next = if prepared.remote.is_none() {
            let settings = crate::settings::load_settings();
            match next_res {
                Ok(cand)
                    if crate::tools::roles::local_candidate_eval_excluding(
                        &settings,
                        &cand.backend_label,
                        cand.requested_model.as_deref(),
                        cand.config.account.as_deref(),
                        &seen_accounts,
                    )
                    .tier
                    .is_usable() =>
                {
                    cand
                }
                _ => {
                    let Ok(fallback) = prepare_run_with_allowed(
                        &prepared.parent_guard,
                        &prepared.original_args,
                        prepared.next_depth.saturating_sub(1),
                        prepared.remote.clone(),
                        prepared.parent_allowed_tools.clone(),
                    ) else {
                        return Err(err);
                    };
                    next_exclude = Vec::new();
                    fallback
                }
            }
        } else {
            let Ok(cand) = next_res else {
                return Err(err);
            };
            cand
        };
        next.parent_task = prepared.parent_task;
        next.context = prepared.context.clone();
        next.bug_sink = prepared.bug_sink.clone();
        next.tracker_ctx = prepared.tracker_ctx.clone();
        // Never bias a quota-failover retry back onto the parent/exhausted account.
        next.parent_account = None;
        next.account_policy = crate::accounts::ParentAccountPolicy::Spread;

        let same_backend_model =
            next.backend_label == prev_backend && next.requested_model == prev_model;
        if same_backend_model {
            if prepared.original_args.account.is_some()
                || (prepared.remote.is_none() && failed_account.is_none())
            {
                return Err(err);
            }
            if prepared.remote.is_none() {
                let has_other_account = crate::accounts::AccountStore::open_for_runtime()
                    .ok()
                    .and_then(|store| {
                        let strategy = crate::settings::load_settings().account_strategy;
                        crate::accounts::select_with_hint(
                            &store,
                            next.config.backend,
                            None,
                            None,
                            strategy,
                            &seen_accounts,
                            Some(&crate::accounts::AffinityHint {
                                cwd: Some(next.config.cwd.clone()),
                                model: next.config.model.clone(),
                                parent_account: None,
                            }),
                        )
                        .ok()
                    })
                    .and_then(|sel| sel.account)
                    .is_some();
                if !has_other_account {
                    return Err(err);
                }
            }
        } else if seen_candidates.iter().any(|(b, m, a)| {
            *b == next.backend_label
                && *m == next.requested_model
                && (*a == next.config.account || next.config.account.is_none())
        }) {
            return Err(err);
        }

        let failover_note = format!(
            "quota failover after {prev_backend}/{} -> {}/{}",
            prev_model.as_deref().unwrap_or("default"),
            next.backend_label,
            next.requested_model.as_deref().unwrap_or("default"),
        );
        match &mut next.selection.note {
            Some(existing) => {
                existing.push_str("; ");
                existing.push_str(&failover_note);
            }
            None => next.selection.note = Some(failover_note),
        }
        retry_exclude = next_exclude;
        prepared = next;
    }
}

async fn execute_admitted_once(
    prepared: &PreparedRun,
    bg_job: Option<Arc<BackgroundSubagentJob>>,
    task_id: u64,
    progress_tx: Option<mpsc::Sender<BrokerProgress>>,
    used: &mut crate::acp::TokenUsage,
    job_inbox: &Arc<harness_core::inbox::AgentInbox>,
    node: Option<&crate::tools::agent_tracker::AgentGuard>,
) -> anyhow::Result<String> {
    // Releases followers of a stagger gate when this run produced output, ended or was aborted.
    let stagger_gate = prepared.stagger_leader.clone();
    let _gate_guard = stagger_gate.clone().map(GateGuard);
    let _broker_tracker = node.map(|n| n.bind_broker_task(task_id));
    let _ws_tracker = if prepared.parent_task.is_none() {
        node.map(|n| n.bind_workspace_root(prepared.parent_guard.root()))
    } else {
        None
    };

    let mut meta = RunMeta {
        role: prepared.selection.role.clone(),
        reasoning: prepared.config.reasoning.clone(),
        note: prepared.selection.note.clone(),
        account: prepared.config.account.clone(),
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
                "{}:{}{}",
                prepared.parent_guard.root().display(),
                prepared.parent_guard.allow_outside(),
                // A research session has other opt-in tools than a read-only custom one.
                if prepared.selection.role == roles::ROLE_RESEARCH {
                    ":research"
                } else {
                    ""
                }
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
            if let Some(ref req) = prepared.config.account
                && let Some(bound) = p.session.account()
                && bound != *req
            {
                let sid = p.session.session_id().to_string();
                subagent_pool::session_pool()
                    .put(key_for(&sid), p, prepared.pool_ttl)
                    .await;
                bail!("session is bound to account `{bound}`, not the requested account");
            }
            // The parked session still holds the sink of the run that parked it.
            p.session.set_bug_sink(prepared.bug_sink.clone());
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

    let mut backend_label = prepared.backend_label.clone();
    let active_inbox = if let Some(existing) = pooled.as_ref().and_then(|p| p.session.inbox()) {
        if let Some(job) = &bg_job {
            job.adopt_inbox(Arc::clone(&existing))?;
        }
        existing
    } else {
        Arc::clone(job_inbox)
    };
    subagent_broker::broker().bind_inbox(task_id, active_inbox);
    let progress = progress_tx
        .clone()
        .map(|tx| ProgressEmitter::new(tx, task_id, prepared.next_depth.saturating_sub(1)));
    if let Some(progress) = &progress {
        // Announce the task only once its inbox is ready, including during session startup.
        progress.emit("status", None, Some("admitted".to_string()), None, false);
    }

    let (sub_events_tx, fresh_rx) = mpsc::unbounded_channel();
    let (mut session, mut sub_events_rx) = if let Some(p) = pooled {
        (p.session, p.events)
    } else {
        let session = if let Some(mut target) = prepared.remote.clone()
            && prepared.config.custom_cmd.is_none()
        {
            target.advisor = prepared.advisor.clone();
            target.role = prepared.remote_role.clone();
            target.parent_account = prepared.parent_account.clone();
            let mut busy_attempt = 0usize;
            const REMOTE_BUSY_BACKOFF_MS: &[u64] = &[100, 200, 400];
            let session = loop {
                let connect_res = crate::tools::agent_tracker::with_agent_tracker(
                    node.map(crate::tools::agent_tracker::AgentGuard::child_context),
                    crate::tools::tg_reply::with_tg_reply(
                        prepared.tg_reply.clone(),
                        crate::tools::knowledge::with_knowledge_sink(
                            None,
                            crate::tools::bug_report::with_bug_sink(
                                prepared.bug_sink.clone(),
                                crate::tools::inbox::with_inbox(
                                    Some(Arc::clone(job_inbox)),
                                    Box::pin(AcpSession::connect_remote_target(
                                        &target,
                                        prepared.remote_backend_override,
                                        &prepared.config,
                                        prepared.sub_guard.clone(),
                                        sub_events_tx.clone(),
                                        false,
                                        prepared.next_depth,
                                    )) as SessionOpen<'_>,
                                ),
                            ),
                        ),
                    ),
                )
                .await;
                match connect_res {
                    Ok(session) => break session,
                    Err(err)
                        if crate::acp::is_transient_remote_busy_error(&err)
                            && busy_attempt < REMOTE_BUSY_BACKOFF_MS.len() =>
                    {
                        let delay = Duration::from_millis(REMOTE_BUSY_BACKOFF_MS[busy_attempt]);
                        busy_attempt += 1;
                        tokio::time::sleep(delay).await;
                    }
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!(
                                "failed to launch `{backend_label}` subagent on remote server `{}`",
                                target.server_addr
                            )
                        });
                    }
                }
            };
            backend_label = session.backend().to_string();
            session
        } else {
            let mut extra_env = vec![(DEPTH_ENV.to_string(), prepared.next_depth.to_string())];
            extra_env.extend(subagent_broker::child_env(
                &prepared.sub_guard,
                Some(task_id),
                prepared.next_depth,
            ));
            let mut requested_tools = Vec::new();
            if prepared.context.is_some() || bg_job.is_some() {
                requested_tools.push(SCOPE_REQUEST_TOOL);
            }
            // Still subject to the project policy when the session opens.
            if prepared.selection.role == roles::ROLE_RESEARCH {
                requested_tools.extend([
                    web::WEB_SEARCH_TOOL,
                    web::WEB_FETCH_TOOL,
                    browser::BROWSER_TOOL,
                ]);
            }
            if !requested_tools.is_empty() {
                extra_env.push((MCP_EXTRA_TOOLS_ENV.to_string(), requested_tools.join(",")));
            }
            // C11/C12: reuse a warm process when one has a free session slot.
            // Security invariant: prepared.tg_reply is always None so children never inherit it.
            crate::tools::agent_tracker::with_agent_tracker(
                node.map(crate::tools::agent_tracker::AgentGuard::child_context),
                crate::accounts::with_parent_account(
                    prepared.parent_account.clone(),
                    crate::accounts::with_parent_account_policy(
                        prepared.account_policy,
                        crate::tools::tg_reply::with_tg_reply(
                            prepared.tg_reply.clone(),
                            crate::tools::knowledge::with_knowledge_sink(
                                None,
                                crate::tools::bug_report::with_bug_sink(
                                    prepared.bug_sink.clone(),
                                    crate::tools::inbox::with_inbox(
                                        Some(Arc::clone(job_inbox)),
                                        subagent_broker::with_escalation_context(
                                            prepared.context.clone(),
                                            crate::skills::with_skill_index(
                                                prepared.skills.clone(),
                                                Box::pin(AcpSession::connect_pooled(
                                                    &prepared.config,
                                                    prepared.sub_guard.clone(),
                                                    sub_events_tx,
                                                    &extra_env,
                                                    prepared.advisor.clone(),
                                                    prepared.primer.as_ref(),
                                                ))
                                                    as SessionOpen<'_>,
                                            ),
                                        ),
                                    ),
                                ),
                            ),
                        ),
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
            bail!("subagent `{backend_label}` failed to select requested model: {model_err}",);
        }
        if let Some(reasoning_err) = session.reasoning_selection_error().map(str::to_string) {
            session.shutdown().await;
            bail!(
                "subagent `{backend_label}` failed to select requested reasoning: {reasoning_err}",
            );
        }
    }

    if let Some(fallback_note) = session.model_fallback_note() {
        match &mut meta.note {
            Some(existing) => {
                existing.push_str("; ");
                existing.push_str(fallback_note);
            }
            None => meta.note = Some(fallback_note.to_string()),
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
                "subagent resume_session `{}` was not found (neither in subagent session cache nor on `{backend_label}` ACP server)",
                prepared.config.resume_session.as_deref().unwrap_or(""),
            );
        }
    }

    session.mark_subagent();
    session.set_broker_task(task_id);
    session.bind_broker_inbox(task_id, &subagent_broker::broker());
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
    binding.bug_sink = prepared.bug_sink.clone();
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
    let (active_model, active_reasoning) = {
        let models = session.models();
        let guard = models.read().await;
        (
            guard
                .current_model
                .clone()
                .or(prepared.requested_model.clone())
                .unwrap_or_else(|| "default".to_string()),
            guard.current_reasoning.clone(),
        )
    };
    if meta.reasoning.is_none() {
        meta.reasoning = active_reasoning;
    }
    let active_account = session.account();
    if active_account.is_some() {
        meta.account = active_account.clone();
    }
    if let Some(node) = node {
        node.set_session_info(
            Some(&backend_label),
            Some(&active_model),
            Some(meta.account.as_deref()),
        );
        node.set_step_thinking();
    }

    if let Some(job) = &bg_job {
        *harness_core::sync::lock_or_recover(&job.model, "subagent-job-model") =
            active_model.clone();
        *harness_core::sync::lock_or_recover(&job.session_id, "subagent-job-session") =
            Some(session_id.clone());
        *harness_core::sync::lock_or_recover(&job.account, "subagent-job-account") = active_account;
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
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let node_handle = node.map(crate::tools::agent_tracker::AgentGuard::handle);
    let collector_task = tokio::spawn(collect_events_tracked(
        sub_events_rx,
        Arc::clone(&collected),
        bg_job.clone(),
        stagger_gate,
        progress,
        Approvals::new(binding).with_tracker(node_handle.clone()),
        node_handle,
        stop_rx,
    ));

    let started = Instant::now();
    let prompt_fut = Box::pin(crate::tools::agent_tracker::with_agent_tracker(
        node.map(crate::tools::agent_tracker::AgentGuard::child_context),
        session.prompt(&effective_prompt),
    ));
    let prompt_result = match prepared.timeout_ms {
        Some(ms) => tokio::time::timeout(Duration::from_millis(ms), prompt_fut).await,
        None => Ok(prompt_fut.await),
    };

    match prompt_result {
        Err(_) => {
            *used = session.usage_stats().total.since(&usage_before);
            let _ = session.cancel().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            meta.account = session.account().or_else(|| meta.account.take());
            if let Some(node) = node {
                node.set_account(meta.account.as_deref());
            }
            if let Some(job) = &bg_job {
                *harness_core::sync::lock_or_recover(&job.account, "subagent-job-account") =
                    meta.account.clone();
            }
            session.discard_process();
            session.shutdown().await;
            drop(session);
            let _ = finish_collector(stop_tx, collector_task).await;

            let timeout_ms = prepared.timeout_ms.unwrap_or(0);
            let elapsed_ms = started.elapsed().as_millis();
            let snapshot = collected.lock().await;
            let formatted = format_subagent_output(
                &backend_label,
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
            meta.account = session.account().or_else(|| meta.account.take());
            if let Some(node) = node {
                node.set_account(meta.account.as_deref());
            }
            if let Some(job) = &bg_job {
                *harness_core::sync::lock_or_recover(&job.account, "subagent-job-account") =
                    meta.account.clone();
            }
            session.discard_process();
            session.shutdown().await;
            drop(session);
            let _ = finish_collector(stop_tx, collector_task).await;

            let elapsed_ms = started.elapsed().as_millis();
            let snapshot = collected.lock().await;
            if err
                .downcast_ref::<crate::accounts::InBandQuotaError>()
                .is_some()
            {
                // Preserve typed InBandQuotaError so outer failover loops can rotate accounts/candidates.
                return Err(err);
            }
            if snapshot.agent_output.trim().is_empty() && snapshot.errors.is_empty() {
                return Err(err.context(format!("subagent `{backend_label}` failed")));
            }
            let formatted = format_subagent_output(
                &backend_label,
                &agent_name,
                &active_model,
                &session_id,
                "error",
                elapsed_ms,
                &meta,
                &snapshot,
            );
            bail!("subagent `{backend_label}` failed: {err:#}\n{formatted}",);
        }
        Ok(Ok(stop_reason)) => {
            tokio::time::sleep(Duration::from_millis(20)).await;
            meta.account = session.account().or_else(|| meta.account.take());
            if let Some(node) = node {
                node.set_account(meta.account.as_deref());
            }
            if let Some(job) = &bg_job {
                *harness_core::sync::lock_or_recover(&job.account, "subagent-job-account") =
                    meta.account.clone();
            }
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
                    &backend_label,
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
                    // A parked worker keeps neither a container nor a browser grant.
                    session.close_browser().await;
                    session.guard().scope().revoke_browser();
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
