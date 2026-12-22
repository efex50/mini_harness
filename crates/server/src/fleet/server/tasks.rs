use super::*;

pub(super) fn send_worker_cancel(worker: &Arc<WorkerHandle>, task_id: &str) {
    let w = Arc::clone(worker);
    let task_id = task_id.to_string();
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(async move {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                w.rpc.request("fleet/cancel", json!({ "task_id": task_id })),
            )
            .await;
        });
    }
}

impl FleetState {
    pub(super) fn is_main_agent_conn(&self, conn_id: u64) -> bool {
        self.registry
            .list()
            .into_iter()
            .any(|c| c.conn_id == conn_id && c.token_id == INTERNAL_MAIN_AGENT_TOKEN_ID)
    }

    /// Removes a task entry and kills its ACP sessions. Returns whether it was still present.
    pub(super) fn finish_task(&self, task_id: &str) -> bool {
        if let Some(hub) = self.main_hub() {
            hub.unregister_main_origin_task(task_id);
        }
        self.scope_ledger
            .lock()
            .expect("scope ledger lock poisoned")
            .remove(task_id);
        match self.remove_task(task_id) {
            Some(entry) => {
                for kill_tx in &entry.acp_kills {
                    let _ = kill_tx.send(true);
                }
                true
            }
            None => false,
        }
    }

    /// Validates and starts a prompt task on exactly one worker matched by `req.selector`.
    ///
    /// Returns once the worker acknowledged `fleet/run_task`. `start_audit` (if any) is written
    /// as `fleet.prompt.start` once the target is known and within `scope`.
    pub async fn start_prompt(
        self: &Arc<Self>,
        req: &PromptRequest,
        owner: TaskOwner,
        scope: Option<&TokenScope>,
        start_audit: Option<PromptStartAudit>,
    ) -> std::result::Result<TaskHandle, (i64, String)> {
        self.start_prompt_with(req, owner, scope, start_audit, None)
            .await
    }

    /// [`FleetState::start_prompt`] confined to a project directory.
    pub async fn start_prompt_with(
        self: &Arc<Self>,
        req: &PromptRequest,
        owner: TaskOwner,
        scope: Option<&TokenScope>,
        start_audit: Option<PromptStartAudit>,
        project: Option<TaskProject>,
    ) -> std::result::Result<TaskHandle, (i64, String)> {
        self.start_prompt_with_origin(req, owner, scope, start_audit, project, None)
            .await
    }

    /// [`FleetState::start_prompt_with`] with an optional Telegram reply [`OriginRef`].
    pub async fn start_prompt_with_origin(
        self: &Arc<Self>,
        req: &PromptRequest,
        owner: TaskOwner,
        scope: Option<&TokenScope>,
        start_audit: Option<PromptStartAudit>,
        project: Option<TaskProject>,
        origin: Option<harness_core::fleet::proto::OriginRef>,
    ) -> std::result::Result<TaskHandle, (i64, String)> {
        if let Some(ref sid) = req.resume_session {
            validate_session_id(sid)
                .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid `resume_session`: {e}")))?;
        }
        let raw_sel = req.selector.as_str();
        let selector = Selector::parse(raw_sel).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;
        let matched = self.snapshot_workers(&selector);
        if matched.is_empty() {
            return Err((
                ERR_NO_WORKERS,
                format!("no connected workers matched `{raw_sel}`"),
            ));
        }
        scope_check_workers(scope, &matched)?;
        if matched.len() > 1 {
            return Err((
                ERR_INVALID_PARAMS,
                format!(
                    "fleet/prompt requires a selector matching exactly 1 worker (matched {})",
                    matched.len()
                ),
            ));
        }
        let worker = matched.into_iter().next().expect("checked len == 1");

        // Only now is the target known and in scope: record the start.
        if let Some(start_audit) = start_audit {
            let mut start_detail = start_audit.detail;
            if let Some(obj) = start_detail.as_object_mut() {
                obj.insert("workers".to_string(), json!([worker.info.id.clone()]));
            }
            self.audit.ok(
                "fleet.prompt.start",
                start_audit.actor,
                start_audit.target,
                start_detail,
            );
        }

        if !worker.info.caps.prompt {
            return Err((
                ERR_DENIED,
                format!("worker `{}` does not allow remote prompts", worker.info.id),
            ));
        }
        // An older worker would ignore `subdir` and run in its whole root.
        if project.is_some() && !worker.caps().subdir {
            return Err((
                ERR_DENIED,
                format!(
                    "worker `{}` does not support project directories",
                    worker.info.id
                ),
            ));
        }
        // Confinement comes from the project record, never from the caller.
        let confined_subdir = project
            .as_ref()
            .and_then(|p| self.projects.get(&p.project_id))
            .filter(|record| record.confined)
            .map(|record| record.subdir);
        let confined = confined_subdir.is_some();
        // An older worker would ignore `confined` and leave the filesystem open.
        if confined && !worker.caps().confined {
            return Err((
                ERR_DENIED,
                format!(
                    "worker `{}` cannot run confined projects (missing the `confined` capability)",
                    worker.info.id
                ),
            ));
        }
        if req.resume_session.is_some() && !worker.info.caps.sessions {
            return Err((
                ERR_WORKER_BUSY,
                "worker does not support session resume".to_string(),
            ));
        }

        let max_tasks = worker.caps().max_tasks.max(1);
        if worker
            .active_tasks
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                if cur < max_tasks { Some(cur + 1) } else { None }
            })
            .is_err()
        {
            return Err((
                ERR_WORKER_BUSY,
                format!("worker `{}` is at max concurrent tasks", worker.info.id),
            ));
        }
        let active_guard = ActiveTaskGuard {
            worker: Arc::clone(&worker),
        };

        let permit = tokio::time::timeout(
            Duration::from_secs(req.queue_secs),
            self.acp_slots.clone().acquire_owned(),
        )
        .await
        .map_err(|_| {
            (
                ERR_ACP_CAPACITY,
                "server ACP capacity exhausted (queue timeout)".to_string(),
            )
        })?
        .map_err(|_| (-32000, "ACP semaphore closed".to_string()))?;

        let is_main_origin = match owner {
            TaskOwner::Ctl(conn_id) => self.is_main_agent_conn(conn_id),
            TaskOwner::Admin(_) => false,
        } || project.as_ref().is_some_and(|p| {
            matches!(
                self.project_gate.holder(&p.project_id),
                Some(crate::project_gate::GateHolder::MainHandoff { .. })
            )
        });

        let task_id = format!("t-{}", self.task_seq.fetch_add(1, Ordering::Relaxed));
        let ticket = random_hex(16);
        let (events_tx, events_rx) = mpsc::channel::<Value>(EVENT_CHANNEL_BOUND);
        let (done_tx, done_rx) = oneshot::channel::<Value>();
        let dropped = Arc::new(AtomicU64::new(0));

        self.tasks.lock().expect("tasks lock poisoned").insert(
            task_id.clone(),
            TaskEntry {
                worker_id: worker.info.id.clone(),
                worker_conn_id: worker.conn_id,
                token_id: worker.token_id.clone(),
                token_name: worker.token_name.clone(),
                ticket: ticket.clone(),
                owner,
                first_slot: Some(permit),
                acp_count: Arc::new(AtomicUsize::new(0)),
                slot_freed: Arc::new(Notify::new()),
                acp_kills: Vec::new(),
                events: events_tx,
                done: Some(done_tx),
                dropped: Arc::clone(&dropped),
                project_id: project.as_ref().map(|p| p.project_id.clone()),
            },
        );
        if is_main_origin && let Some(hub) = self.main_hub() {
            hub.register_main_origin_task(&task_id);
        }

        // From here on the handle owns the entry: early returns drop it, which cleans up.
        let mut handle = TaskHandle {
            task_id: task_id.clone(),
            worker_id: worker.info.id.clone(),
            events: Some(events_rx),
            state: Arc::clone(self),
            worker: Arc::clone(&worker),
            done_rx: Some(done_rx),
            dropped,
            timeout_secs: req.timeout_secs,
            finished: false,
            _active_guard: active_guard,
        };

        // Only the bound project's skills, and only to workers that accept them. `main:`
        // skills never enter a fleet frame.
        let skills = match project.as_ref() {
            Some(p) if worker.caps().skills => crate::main_agent::skills::pushed_for_project(
                self.cfg.token_store_path.as_deref(),
                &p.project_id,
            ),
            _ => Vec::new(),
        };

        let run_params = RunTaskParams {
            task_id: task_id.clone(),
            skills,
            ticket,
            prompt: req.prompt.clone(),
            backend: req.backend.clone(),
            model: req.model.clone(),
            reasoning: req.reasoning.clone(),
            timeout_secs: Some(req.timeout_secs),
            show_thoughts: req.show_thoughts,
            advisor: req.advisor.clone(),
            resume_session: req.resume_session.clone(),
            subdir: confined_subdir.or_else(|| project.as_ref().map(|p| p.subdir.clone())),
            scope_grants: Vec::new(),
            permission: project.as_ref().map(|p| p.permission),
            net_policy: project.as_ref().map(|p| p.net_policy).unwrap_or_default(),
            podman_policy: project
                .as_ref()
                .filter(|_| !confined)
                .map(|p| p.podman_policy)
                .unwrap_or_default(),
            git_policy: project
                .as_ref()
                .filter(|_| !confined)
                .map(|p| p.git_policy)
                .unwrap_or_default(),
            podman_limits: project
                .as_ref()
                .map(|p| p.podman_limits.clamped())
                .unwrap_or_default(),
            origin: origin.filter(|_| worker.caps().tg_relay),
            // The knowledge base is shared across projects; confined users never see it.
            knowledge_enabled: project.is_some()
                && !confined
                && worker.caps().knowledge_relay
                && self.main_hub().is_some(),
            bug_report_enabled: self.main_hub().is_some(),
            allow_outside_workspace: project.as_ref().is_some_and(|p| {
                self.projects
                    .effective_allow_outside_workspace(&p.project_id)
            }),
            confined,
        };
        let run_payload = serde_json::to_value(&run_params)
            .map_err(|e| (-32000, format!("failed to serialize run_task params: {e}")))?;

        let ack_res = tokio::time::timeout(
            Duration::from_secs(15),
            worker.rpc.request("fleet/run_task", run_payload),
        )
        .await;
        match ack_res {
            Ok(Ok(_)) => Ok(handle),
            Ok(Err(err)) => {
                // The worker never started it: no cancel RPC needed.
                handle.finished = true;
                self.finish_task(&task_id);
                Err((
                    ERR_WORKER_DISCONNECTED,
                    format!("worker rejected or failed run_task: {err}"),
                ))
            }
            Err(_) => {
                handle.finished = true;
                self.finish_task(&task_id);
                Err((
                    ERR_TIMEOUT,
                    "timed out waiting for worker run_task acknowledgement".to_string(),
                ))
            }
        }
    }

    /// Cancels a running prompt task after checking `scope` and ownership.
    ///
    /// `expected_worker` (admin API) additionally requires the task to run on that worker.
    /// `caller_token_id` (G12, ctl authority) must match the token that started the task, so
    /// one authorized ctl connection cannot cancel another controller's task by guessing the
    /// sequential `t-N` ids. Returns `Ok(false)` when the task is unknown or already finished.
    pub fn cancel_task(
        &self,
        task_id: &str,
        authority: CancelAuthority,
        scope: Option<&TokenScope>,
        expected_worker: Option<&str>,
        caller_token_id: Option<&str>,
    ) -> std::result::Result<bool, (i64, String)> {
        let (worker_id, owner, task_token_id) = {
            let tasks = self.tasks.lock().expect("tasks lock poisoned");
            let Some(entry) = tasks.get(task_id) else {
                return Ok(false);
            };
            (
                entry.worker_id.clone(),
                entry.owner,
                Some(entry.token_id.clone()),
            )
        };
        if expected_worker.is_some_and(|w| w != worker_id) {
            return Ok(false);
        }
        if let Some(scope) = scope.filter(|sc| !sc.workers.is_empty()) {
            let in_scope = self
                .workers
                .lock()
                .expect("workers lock poisoned")
                .get(&worker_id)
                .is_some_and(|w| scope.allows_worker(&w.eff_info()));
            if !in_scope {
                return Err((
                    ERR_DENIED,
                    format!("token scope does not cover worker(s): {worker_id}"),
                ));
            }
        }
        // G12 (neon review): fail closed — when the task was started by a specific ctl
        // token, the caller must present that same token (a tokenless/unauthenticated ctl
        // connection must not cancel another controller's task).
        if authority == CancelAuthority::Ctl
            && let Some(task_token) = task_token_id.as_deref()
            && !task_token.is_empty()
            && caller_token_id != Some(task_token)
        {
            return Err((
                ERR_DENIED,
                format!("task `{task_id}` belongs to another controller token"),
            ));
        }
        match (authority, owner) {
            (CancelAuthority::AdminFull, _)
            | (CancelAuthority::Ctl, TaskOwner::Ctl(_))
            | (CancelAuthority::AdminOperator, TaskOwner::Admin(_)) => {}
            (CancelAuthority::Ctl, TaskOwner::Admin(_)) => {
                return Err((
                    ERR_DENIED,
                    format!("task `{task_id}` was started from the admin panel"),
                ));
            }
            (CancelAuthority::AdminOperator, TaskOwner::Ctl(_)) => {
                return Err((
                    ERR_DENIED,
                    format!("task `{task_id}` belongs to a fleet controller (requires admin)"),
                ));
            }
        }

        {
            let tasks = self.tasks.lock().expect("tasks lock poisoned");
            let Some(entry) = tasks.get(task_id) else {
                return Ok(false);
            };
            for kill_tx in &entry.acp_kills {
                let _ = kill_tx.send(true);
            }
        }
        let worker = self
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(&worker_id)
            .cloned();
        if let Some(w) = worker {
            send_worker_cancel(&w, task_id);
        }
        Ok(true)
    }

    /// G12: cancels every running task started by `token_id` (token freeze/revoke must stop
    /// work it already started, not just future connections). Returns the number cancelled.
    pub fn cancel_tasks_of_token(&self, token_id: &str) -> usize {
        let ids: Vec<String> = {
            let tasks = self.tasks.lock().expect("tasks lock poisoned");
            tasks
                .iter()
                .filter(|(_, e)| e.token_id == token_id)
                .map(|(id, _)| id.clone())
                .collect()
        };
        let mut cancelled = 0usize;
        for id in ids {
            if self
                .cancel_task(&id, CancelAuthority::AdminFull, None, None, None)
                .unwrap_or(false)
            {
                cancelled += 1;
            }
        }
        cancelled
    }

    /// Owner of a running task (`None` if unknown / finished).
    pub fn task_owner(&self, task_id: &str) -> Option<(TaskOwner, String)> {
        self.tasks
            .lock()
            .expect("tasks lock poisoned")
            .get(task_id)
            .map(|e| (e.owner, e.worker_id.clone()))
    }

    pub(super) fn emit_task_event(&self, task_id: &str, event: Value) {
        let tasks = self.tasks.lock().expect("tasks lock poisoned");
        if let Some(entry) = tasks.get(task_id)
            && entry.events.try_send(event).is_err()
        {
            entry.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}
