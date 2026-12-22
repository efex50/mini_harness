use super::*;

pub struct AdvisorRuntime {
    pub policy: crate::fleet::proto::AdvisorPolicy,
    pub used_calls: AtomicUsize,
    /// Lazily opened advisor session shared by all advise calls of one subagent run (C5).
    pub(super) session: Mutex<Option<AdvisorSession>>,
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

pub(super) fn non_empty_opt(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub(super) fn default_advisor_model_for(backend: Option<&str>) -> Option<String> {
    crate::settings::advisor_defaults(parse_backend_name(backend?).ok()?).0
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
    let reasoning = non_empty_opt(settings.advisor_reasoning.as_deref()).or_else(|| {
        let preset = parse_backend_name(backend.as_deref()?).ok()?;
        crate::settings::advisor_defaults(preset).1
    });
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
pub(super) fn build_advisor_policy_with(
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

/// A live advisor ACP session kept for the duration of one subagent run (TODO C5).
pub(super) struct AdvisorSession {
    pub(super) session: AcpSession,
    pub(super) buf: Arc<Mutex<String>>,
    pub(super) collector: tokio::task::JoinHandle<()>,
    pub(super) label: String,
    pub(super) calls: usize,
}

impl AdvisorSession {
    pub(super) async fn close(mut self) {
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
pub(super) async fn ensure_slot<T, F, Fut>(slot: &mut Option<T>, open: F) -> anyhow::Result<&mut T>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    if slot.is_none() {
        *slot = Some(open().await?);
    }
    Ok(slot.as_mut().expect("slot just filled"))
}

pub(super) async fn open_advisor_session(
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

    let (model, reasoning) = if adv_backend == BackendPreset::Codex {
        crate::settings::advisor_defaults(adv_backend)
    } else {
        (None, None)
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
        model: policy.model.clone().or(model),
        reasoning: policy.reasoning.clone().or(reasoning),
        resume_session: None,
        persist_history: false,
        allowed_tools: None,
        account: None,
        role_fallback: policy
            .model
            .is_none()
            .then(|| roles::ROLE_ADVISOR.to_string()),
    };

    let sub_guard = guard.clone();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let session = if let Some(target) = remote {
        let mut advisor_target = target.clone();
        advisor_target.advisor = None;
        // Never inherit the parent subagent's role (e.g. `coder`/`fast`) or parent account:
        // spread advisor runs across eligible accounts and let the server resolve `advisor`
        // candidates when no explicit backend/model override was requested.
        advisor_target.parent_account = None;
        let explicit_backend = non_empty_opt(policy.backend.as_deref()).is_some();
        let explicit_model = non_empty_opt(policy.model.as_deref()).is_some();
        advisor_target.role =
            (!explicit_backend && !explicit_model).then(|| roles::ROLE_ADVISOR.to_string());
        let backend_override = if advisor_target.role.is_some() {
            None
        } else {
            Some(adv_backend)
        };
        crate::tools::tg_reply::with_tg_reply(
            None,
            crate::tools::knowledge::with_knowledge_sink(
                None,
                crate::tools::bug_report::with_bug_sink(
                    None,
                    Box::pin(AcpSession::connect_remote_target(
                        &advisor_target,
                        backend_override,
                        &adv_cfg,
                        sub_guard,
                        ev_tx,
                        false,
                        current_depth + 1,
                    )),
                ),
            ),
        )
        .await
        .with_context(|| {
            format!(
                "failed to launch `{adv_backend}` advisor on remote server `{}`",
                target.server_addr
            )
        })?
    } else {
        let extra_env = [(DEPTH_ENV.to_string(), (current_depth + 1).to_string())];
        crate::tools::tg_reply::with_tg_reply(
            None,
            crate::tools::knowledge::with_knowledge_sink(
                None,
                crate::tools::bug_report::with_bug_sink(
                    None,
                    Box::pin(AcpSession::connect_local_with_env(
                        &adv_cfg, sub_guard, ev_tx, false, &extra_env,
                    )),
                ),
            ),
        )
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

pub(super) async fn handle_advise(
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
            let account_part = adv
                .session
                .account()
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|a| format!(" account={a}"))
                .unwrap_or_default();
            let advice = adv.buf.lock().await.clone();
            Ok(format!(
                "[advisor {label}{account_part} (call {call_num}/{max})]\n\n{}",
                advice.trim()
            ))
        }
    }
}
