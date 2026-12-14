use super::*;

impl UiActor {
    // ----- per-tab sessions -------------------------------------------------

    pub(super) fn connect_tab(&mut self, id: &str) {
        if self.is_main_tab(id) {
            self.connect_main(id);
            return;
        }
        let store = self.account_store();
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        if tab.connecting || tab.session.is_some() {
            return;
        }
        let Some(spec) = tab.spec.clone() else {
            return;
        };
        tab.connecting = true;
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        tab.done_tx = Some(done_tx);
        tab.tasks.retain(|t| !t.is_finished());
        tab.tasks.push(tokio::spawn(pump_tab_events(
            id.to_string(),
            events_rx,
            done_rx,
            spec.guard.clone(),
            self.inbound.clone(),
        )));
        let mut config = spec.config.clone();
        config.permission = tab.permission;
        config.account = accounts::resolve_account(&tab.account_override, config.backend);
        // The account may have been disabled since it was picked; there is no fallback.
        let pinned =
            config
                .account
                .clone()
                .zip(harness_agent::accounts::AccountBackend::from_preset(
                    config.backend,
                ));
        tracing::info!(
            target: "mh::bridge",
            tab = %id,
            backend = %config.backend,
            model = config.model.as_deref().unwrap_or("default"),
            remote = spec.remote_addr.as_deref().unwrap_or("local"),
            "connecting agent session"
        );
        let escalation = local_escalation_context(events_tx.clone());
        let switcher = SessionSwitcher {
            base_config: config,
            remote_addr: spec.remote_addr,
            remote_token: spec.remote_token,
            remote_tls: spec.remote_tls,
            remote_backend_override: spec.remote_backend_override,
            remote_role: None,
            events_tx,
            interactive: true,
        };
        let inbound = self.inbound.clone();
        let tab_id = id.to_string();
        let inbox = Arc::clone(&tab.inbox);
        tab.tasks.push(tokio::spawn(async move {
            let usable = pinned.map_or(Ok(()), |(name, family)| {
                accounts::check_account(store.as_ref(), family, &name)
            });
            let event = match usable {
                Err(err) => TabEvent::Failed(err),
                Ok(()) => {
                    let connect = crate::tools::with_inbox(
                        Some(inbox),
                        switcher.connect_initial(&spec.guard),
                    );
                    match with_escalation_context(Some(escalation), connect).await {
                        Ok(session) => {
                            let info = session_info(&session).await;
                            TabEvent::Ready(Arc::new(session), info)
                        }
                        Err(err) => TabEvent::Failed(redact_secrets(&format!("{err:#}"))),
                    }
                }
            };
            let event = Event::Tab { tab: tab_id, event };
            let _ = inbound.send(Inbound::event(event)).await;
        }));
        self.emit_tab_status(id);
    }

    pub(super) fn start_tab_turn(&mut self, id: &str, text: String) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let (Some(session), Some(done)) = (tab.session.clone(), tab.done_tx.clone()) else {
            return;
        };
        let (turn, permission) = (tab.turn, tab.permission);
        tab.turn_started_at = Some(Instant::now());
        tracing::info!(
            target: "mh::bridge",
            tab = %id,
            turn,
            backend = %tab.info.backend,
            model = tab.info.model.as_deref().unwrap_or("default"),
            permission = %permission,
            prompt_bytes = text.len(),
            "starting turn"
        );
        tab.tasks.retain(|t| !t.is_finished());
        let tab_id = id.to_string();
        tab.tasks.push(tokio::spawn(async move {
            *session.permission_mode().write().await = permission;
            tracing::info!(
                target: "mh::bridge",
                tab = %tab_id,
                turn,
                "sending session prompt"
            );
            let result = session
                .prompt(&text)
                .await
                .map_err(|e| redact_secrets(&format!("{e:#}")));
            let _ = done.send((turn, result));
        }));
    }

    pub(super) fn send_tab_prompt(&mut self, id: &str, text: String) -> Option<SessionEvent> {
        enum SendAction {
            Start(String),
            Queued { connect: bool, len: usize },
            Full,
        }
        let action = {
            let tab = self.state.tabs.get_mut(id)?;
            tab.turn += 1;
            if tab.spec.is_none() {
                return Some(SessionEvent::Error {
                    turn: tab.turn,
                    message: "no agent session; restart `ui` without --no-connect".into(),
                });
            }
            if tab.compacting || tab.connecting || tab.session.is_none() {
                if tab.pending_queue.len() >= MAX_PENDING_QUEUE {
                    SendAction::Full
                } else {
                    tab.pending_queue.push_back(text);
                    SendAction::Queued {
                        connect: tab.session.is_none() && !tab.connecting,
                        len: tab.pending_queue.len(),
                    }
                }
            } else {
                SendAction::Start(text)
            }
        };
        match action {
            SendAction::Start(text) => {
                self.start_tab_turn(id, text);
            }
            SendAction::Queued { connect, len } => {
                if len > 1 {
                    self.tab_notice(
                        id,
                        NoticeLevel::Info,
                        format!("Queued ({len}/{MAX_PENDING_QUEUE})"),
                    );
                }
                if connect {
                    self.connect_tab(id);
                }
                self.sync_queue_status(id);
            }
            SendAction::Full => {
                self.tab_notice(
                    id,
                    NoticeLevel::Warn,
                    format!(
                        "Queue is full ({MAX_PENDING_QUEUE}); wait for the turn to end or clear it with :MhQueueClear"
                    ),
                );
            }
        }
        None
    }

    pub(super) fn cancel_tab_turn(&mut self, id: &str) -> Option<SessionEvent> {
        let (interrupted, session) = {
            let Some(tab) = self.state.tabs.get_mut(id) else {
                return None;
            };
            // A prompt still waiting for the connection was never sent.
            let unsent = tab.session.is_none() || tab.turn_started_at.is_none();
            let mut interrupted = None;
            if unsent {
                let had = !tab.pending_queue.is_empty();
                tab.pending_queue.clear();
                if let Some(session) = &tab.session
                    && let Some(inbox) = session.inbox()
                {
                    inbox.clear();
                }
                if had {
                    interrupted = Some(tab.turn);
                }
            }
            let session = if interrupted.is_some() {
                None
            } else {
                tab.session.clone()
            };
            (interrupted, session)
        };
        if let Some(turn) = interrupted {
            self.sync_queue_status(id);
            return Some(SessionEvent::Interrupted { turn });
        }
        if let Some(session) = session {
            let task = tokio::spawn(async move {
                let _ = session.cancel().await;
            });
            if let Some(tab) = self.state.tabs.get_mut(id) {
                tab.tasks.push(task);
            } else {
                task.abort();
            }
        }
        None
    }

    /// Queues or steers a prompt while the core is busy (or falls back to the bridge queue).
    /// Returns `false` when the prompt should start a regular turn through the core.
    pub(super) fn intercept_tab_prompt(&mut self, id: &str, text: String, steer: bool) -> bool {
        enum Route {
            Inbox(Arc<AgentInbox>),
            Pending,
            Full,
        }
        let route = {
            let Some(tab) = self.state.tabs.get_mut(id) else {
                return false;
            };
            let core_busy = tab.core.state() != CoreState::Idle;
            if tab.spec.is_none() || (!core_busy && tab.pending_queue.is_empty()) {
                return false;
            }
            if tab.effective_queue_len() >= MAX_PENDING_QUEUE {
                Route::Full
            } else if core_busy
                && tab.pending_queue.is_empty()
                && !tab.compacting
                && !tab.connecting
                && let Some(inbox) = tab.session.as_ref().and_then(|s| s.inbox())
            {
                Route::Inbox(inbox)
            } else {
                Route::Pending
            }
        };
        match route {
            Route::Full => {
                self.tab_notice(
                    id,
                    NoticeLevel::Warn,
                    format!(
                        "Queue is full ({MAX_PENDING_QUEUE}); wait for the turn to end or clear it with :MhQueueClear"
                    ),
                );
                true
            }
            Route::Inbox(inbox) => {
                let kind = if steer {
                    InboxKind::Steer
                } else {
                    InboxKind::Queued
                };
                match inbox.push("user", kind, text.clone()) {
                    Ok(_) => {
                        let len = self
                            .state
                            .tabs
                            .get(id)
                            .map_or(0, TabState::effective_queue_len);
                        self.emit(id, ReplEvent::HistoryAppend(text));
                        self.tab_notice(
                            id,
                            NoticeLevel::Info,
                            if steer {
                                "Steer queued".to_string()
                            } else {
                                format!("Queued ({len}/{MAX_PENDING_QUEUE})")
                            },
                        );
                        self.emit_queue_status(id);
                        true
                    }
                    Err(err) => {
                        let msg = redact_secrets(&err.to_string());
                        self.tab_notice(id, NoticeLevel::Warn, msg);
                        true
                    }
                }
            }
            Route::Pending => {
                let pushed = self
                    .state
                    .tabs
                    .get_mut(id)
                    .map(|tab| tab.pending_queue_push(text.clone()));
                match pushed {
                    Some(Ok(_)) => {
                        let len = self
                            .state
                            .tabs
                            .get(id)
                            .map_or(0, TabState::effective_queue_len);
                        self.emit(id, ReplEvent::HistoryAppend(text));
                        self.tab_notice(
                            id,
                            NoticeLevel::Info,
                            if steer {
                                "Steer queued".to_string()
                            } else {
                                format!("Queued ({len}/{MAX_PENDING_QUEUE})")
                            },
                        );
                        self.emit_queue_status(id);
                        true
                    }
                    Some(Err(msg)) => {
                        self.tab_notice(id, NoticeLevel::Warn, msg);
                        true
                    }
                    None => false,
                }
            }
        }
    }

    /// Drains messages left in the session inbox or bridge queue after a turn ended.
    pub(super) fn after_tab_turn(&mut self, id: &str) {
        let Some(tab) = self.state.tabs.get(id) else {
            return;
        };
        let skip = tab.main.is_some() || tab.core.state() != CoreState::Idle;
        if skip {
            self.sync_queue_status(id);
            return;
        }
        let (pending_texts, inbox_msgs) = {
            let Some(tab) = self.state.tabs.get_mut(id) else {
                return;
            };
            let pending = tab.drain_pending_prompts();
            let inbox = tab
                .session
                .as_ref()
                .and_then(|s| s.inbox())
                .map(|inbox| inbox.read_all())
                .unwrap_or_default();
            (pending, inbox)
        };
        let merged = if inbox_msgs.is_empty() {
            (!pending_texts.is_empty()).then(|| format_queued_prompts(&pending_texts))
        } else {
            let mut all: Vec<InboxMessage> = pending_texts
                .into_iter()
                .enumerate()
                .map(|(idx, text)| InboxMessage {
                    id: idx as u64 + 1,
                    from: "user".to_string(),
                    kind: InboxKind::Queued,
                    text,
                    ts: 0,
                    untrusted_data: false,
                })
                .collect();
            let start_id = all.len() as u64 + 1;
            let max_inbox_id = inbox_msgs.iter().map(|m| m.id).max().unwrap_or(0);
            let offset = (start_id + max_inbox_id).max(start_id);
            for mut msg in inbox_msgs {
                msg.id = msg.id.saturating_add(offset);
                all.push(msg);
            }
            Some(format_merged_prompt(&all))
        };
        if let Some(merged) = merged {
            self.feed(id, CoreInput::Cmd(ReplCommand::Submit(merged)));
        }
        self.sync_queue_status(id);
    }

    /// Starts the oldest queued prompt once the tab is ready; the rest wait for turn end.
    pub(super) fn start_pending_front(&mut self, id: &str) {
        let next = {
            let Some(tab) = self.state.tabs.get_mut(id) else {
                return;
            };
            let Some(text) = tab.take_pending_front() else {
                return;
            };
            (tab.core.state() == CoreState::Idle, text)
        };
        let (core_idle, text) = next;
        if core_idle {
            self.feed(id, CoreInput::Cmd(ReplCommand::Submit(text)));
        } else {
            self.start_tab_turn(id, text);
        }
        self.sync_queue_status(id);
    }

    /// Mirrors each tab's permission mode into its session, including during a turn.
    pub(super) async fn apply_tab_permissions(&self) {
        for tab in self.state.tabs.values() {
            if let Some(session) = &tab.session {
                let mode = session.permission_mode();
                if *mode.read().await != tab.permission {
                    *mode.write().await = tab.permission;
                }
            }
        }
    }

    pub(super) fn handle_tab_event(&mut self, id: &str, event: TabEvent) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            // The tab closed meanwhile; never leave the agent waiting.
            match event {
                TabEvent::Permission { pending, .. } => {
                    let _ = pending.reply.send(PermissionDecision::Reject);
                }
                TabEvent::Ready(session, _) => {
                    self.tasks
                        .push(tokio::spawn(close_session(session, Vec::new(), false)));
                }
                TabEvent::Compacted {
                    result: Ok(Some(c)),
                    ..
                } => {
                    self.tasks
                        .push(tokio::spawn(close_session(c.session, Vec::new(), false)));
                }
                _ => {}
            }
            return;
        };
        let turn = tab.turn;
        match event {
            TabEvent::MainReady {
                client,
                history,
                approvals,
            } => self.main_ready(id, client, history, approvals),
            TabEvent::Main(event) => self.main_event(id, event),
            TabEvent::MainClosed => self.main_closed(id),
            TabEvent::Design { id: design, update } => self.design_update(id, design, update),
            TabEvent::Ready(session, info) => {
                tab.connecting = false;
                let mut contention = None;
                let resumed = session.resumed_mode();
                let requested = tab
                    .spec
                    .as_mut()
                    .and_then(|s| s.config.resume_session.take());
                // A context seed continues under a new session id, which needs its own lock.
                if requested.is_some_and(|r| r != session.session_id()) {
                    tab.lock = None;
                }
                if tab.lock.is_none() {
                    let url = tab.server().unwrap_or("local").to_string();
                    match SessionLock::try_acquire_as(&url, session.session_id(), "nvim") {
                        Ok(lock) => tab.lock = Some(lock),
                        Err(err) => contention = Some(err.to_string()),
                    }
                }
                let name = session.agent_name().to_string();
                tracing::info!(
                    target: "mh::bridge",
                    tab = %id,
                    backend = %info.backend,
                    session_id = %info.session_id,
                    model = info.model.as_deref().unwrap_or("default"),
                    "agent session ready"
                );
                tab.session = Some(session);
                tab.info = info;
                let prev_status = tab.status.clone();
                self.sync_tab(id);
                if self
                    .state
                    .tabs
                    .get(id)
                    .is_some_and(|t| t.status == prev_status)
                {
                    self.emit_tab_status(id);
                }
                if let Some(warning) = contention {
                    self.tab_notice(id, NoticeLevel::Warn, warning);
                }
                self.tab_notice(id, NoticeLevel::Info, format!("connected to {name}"));
                if let Some(mode) = resumed {
                    self.replay_resumed(id, mode);
                }
                self.start_pending_front(id);
                self.sync_queue_status(id);
            }
            TabEvent::Failed(err) => {
                tab.connecting = false;
                tab.pending_queue.clear();
                tab.inbox.clear();
                let prev_status = tab.status.clone();
                tracing::error!(
                    target: "mh::bridge",
                    tab = %id,
                    error = %err,
                    "agent connection failed"
                );
                let message = redact_secrets(&format!(
                    "agent connection failed: {err} (send a prompt to retry)"
                ));
                self.tab_notice(id, NoticeLevel::Error, message.clone());
                self.feed(
                    id,
                    CoreInput::Session(SessionEvent::Error { turn, message }),
                );
                if self
                    .state
                    .tabs
                    .get(id)
                    .is_some_and(|t| t.status == prev_status)
                {
                    self.emit_tab_status(id);
                }
            }
            TabEvent::Harness(event) => self.tab_harness_event(id, event),
            TabEvent::Permission { pending, diff } => self.add_tab_approval(id, pending, diff),
            TabEvent::PromptDone { turn, result } => {
                let elapsed_ms = tab
                    .turn_started_at
                    .take()
                    .map_or(0, |started| started.elapsed().as_millis() as u64);
                let event = match result {
                    Ok(reason) if reason == "cancelled" => {
                        tracing::info!(
                            target: "mh::bridge",
                            tab = %id,
                            turn,
                            stop_reason = %reason,
                            elapsed_ms,
                            "turn finished"
                        );
                        SessionEvent::Interrupted { turn }
                    }
                    Ok(reason) => {
                        tracing::info!(
                            target: "mh::bridge",
                            tab = %id,
                            turn,
                            stop_reason = %reason,
                            elapsed_ms,
                            "turn finished"
                        );
                        SessionEvent::TurnEnd { turn }
                    }
                    Err(message) => {
                        tracing::error!(
                            target: "mh::bridge",
                            tab = %id,
                            turn,
                            elapsed_ms,
                            error = %message,
                            "turn failed"
                        );
                        SessionEvent::Error {
                            turn,
                            message: redact_secrets(&message),
                        }
                    }
                };
                if let Some(session) = &tab.session {
                    tab.info.usage = session.usage_stats().report_lines();
                }
                self.update_tab_activity(id, Some(None), Some(None), true);
                self.feed(id, CoreInput::Session(event));
                self.after_tab_turn(id);
            }
            TabEvent::Info(Ok(info)) => {
                tab.info = info;
                self.sync_tab(id);
            }
            TabEvent::Info(Err(err)) => {
                self.tab_notice(id, NoticeLevel::Error, redact_secrets(&err))
            }
            TabEvent::Timer(token) => self.feed(id, CoreInput::Timer(token)),
            TabEvent::Output {
                label,
                lang,
                result,
            } => match result {
                Ok(text) => {
                    let body = format!("{label}\n{}", fenced(lang, &text));
                    self.push_block(id, BlockKind::System, &body);
                    self.tab_notice(id, NoticeLevel::Info, format!("{label} finished"));
                }
                Err(err) => {
                    let message = redact_secrets(&format!("{label} failed: {err}"));
                    self.push_block(id, BlockKind::Error, &message);
                    self.tab_notice(id, NoticeLevel::Error, message);
                }
            },
            TabEvent::Compacted {
                generation,
                result,
                done_tx,
            } => self.finish_compact(id, generation, result, done_tx),
        }
    }

    pub(super) fn tab_harness_event(&mut self, id: &str, event: HarnessEvent) {
        let Some(tab) = self.state.tabs.get(id) else {
            return;
        };
        let turn = tab.turn;
        let finished = |status: &str| match status {
            "completed" => Some(true),
            "failed" => Some(false),
            _ => None,
        };
        let mut activity_tool_update: Option<Option<String>> = None;
        let mut activity_plan_update: Option<Option<String>> = None;
        let events = match event {
            HarnessEvent::AgentChunk(text) => vec![SessionEvent::TextDelta { turn, text }],
            HarnessEvent::ThoughtChunk(text) if tab.show_thoughts => {
                vec![SessionEvent::ThoughtDelta { turn, text }]
            }
            HarnessEvent::ThoughtChunk(_) => Vec::new(),
            HarnessEvent::ToolCall {
                id: call_id,
                title,
                status,
            } => {
                let done = finished(&status);
                if done.is_some() {
                    activity_tool_update = Some(None);
                } else {
                    activity_tool_update = Some(Some(normalize_activity_tool(&title)));
                }
                let mut events = vec![SessionEvent::ToolStart {
                    turn,
                    call_id: call_id.clone(),
                    title,
                }];
                if let Some(ok) = done {
                    events.push(SessionEvent::ToolEnd { turn, call_id, ok });
                }
                events
            }
            // Output in an update replaces earlier output, so only the final one is appended.
            HarnessEvent::ToolUpdate {
                id: call_id,
                title,
                status,
                output,
            } => {
                let mut events = Vec::new();
                if let Some(ref updated_title) = title
                    && !updated_title.trim().is_empty()
                {
                    if status.as_deref().and_then(finished).is_none() {
                        activity_tool_update = Some(Some(normalize_activity_tool(updated_title)));
                    }
                    events.push(SessionEvent::ToolTitle {
                        turn,
                        call_id: call_id.clone(),
                        title: updated_title.clone(),
                    });
                }
                if let Some(ok) = status.as_deref().and_then(finished) {
                    activity_tool_update = Some(None);
                    if let Some(text) = output {
                        events.push(SessionEvent::ToolDelta {
                            turn,
                            call_id: call_id.clone(),
                            text,
                        });
                    }
                    events.push(SessionEvent::ToolEnd { turn, call_id, ok });
                }
                events
            }
            HarnessEvent::BlockedBuiltinTool { title } => {
                tracing::info!(target: "mh::bridge", "blocked built-in tool: {title}");
                Vec::new()
            }
            HarnessEvent::HarnessToolExecuted {
                name,
                summary,
                is_error,
            } => {
                tracing::info!(target: "mh::bridge", is_error, "{name}: {summary}");
                let label = if summary.trim().is_empty() {
                    name
                } else {
                    format!("{name} · {}", truncate_activity(&summary, 48))
                };
                activity_tool_update = Some(Some(label));
                Vec::new()
            }
            HarnessEvent::Status(status) => {
                tracing::info!(target: "mh::bridge", "{status}");
                if let Some(plan_body) = status.strip_prefix("Plan:\n") {
                    activity_plan_update = Some(summarize_plan_activity(plan_body));
                }
                Vec::new()
            }
            // Not fatal for the turn, so it must not become `SessionEvent::Error`.
            HarnessEvent::Error(err) => {
                self.tab_notice(id, NoticeLevel::Error, redact_secrets(&err));
                Vec::new()
            }
            // The event pump turns these into `TabEvent::Permission`.
            HarnessEvent::PermissionPrompt(pending) => {
                let diff = DiffData {
                    path: pending.title.clone(),
                    new: pending.summary.clone(),
                    ..DiffData::default()
                };
                self.add_tab_approval(id, pending, diff);
                Vec::new()
            }
        };
        for event in events {
            self.feed(id, CoreInput::Session(event));
        }
        if activity_tool_update.is_some() || activity_plan_update.is_some() {
            self.update_tab_activity(id, activity_tool_update, activity_plan_update, false);
        }
        self.sync_queue_status(id);
    }

    pub(super) fn update_tab_activity(
        &mut self,
        id: &str,
        tool: Option<Option<String>>,
        plan: Option<Option<String>>,
        force: bool,
    ) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let mut changed = false;
        if let Some(next_tool) = tool
            && tab.activity_tool != next_tool
        {
            tab.activity_tool = next_tool;
            changed = true;
        }
        if let Some(next_plan) = plan
            && tab.activity_plan != next_plan
        {
            tab.activity_plan = next_plan;
            changed = true;
        }
        if !changed && !force {
            return;
        }
        let now = Instant::now();
        if !force
            && tab
                .last_activity_emit
                .is_some_and(|prev| now.duration_since(prev) < Duration::from_millis(100))
        {
            return;
        }
        tab.last_activity_emit = Some(now);
        let payload = json!({
            "tab": id,
            "tool": tab.activity_tool,
            "plan": tab.activity_plan,
        });
        self.notify_ui("activity/update", payload);
    }

    // ----- per-tab approvals ------------------------------------------------

    pub(super) fn add_tab_approval(
        &mut self,
        id: &str,
        pending: PendingPermission,
        diff: DiffData,
    ) {
        let expires = Instant::now() + self.cfg.approval_ttl;
        let Some(tab) = self.state.tabs.get_mut(id) else {
            let _ = pending.reply.send(PermissionDecision::Reject);
            return;
        };
        if tab.approvals.len() >= MAX_APPROVALS {
            let _ = pending.reply.send(PermissionDecision::Reject);
            self.tab_notice(
                id,
                NoticeLevel::Error,
                "approval queue full; request rejected",
            );
            return;
        }
        tab.next_approval += 1;
        let view = ApprovalView {
            id: tab.next_approval,
            tool: pending.kind.clone().unwrap_or_else(|| "tool".into()),
            summary: pending.title.clone(),
            diff_hash: Some(diff_hash(&diff)),
            diff_path: Some(diff.path.clone()),
        };
        let turn = tab.turn;
        tab.approvals.insert(
            view.id,
            TabApproval {
                view: view.clone(),
                diff,
                pending,
                expires,
            },
        );
        self.state.dirty(Panel::Approvals);
        self.feed(
            id,
            CoreInput::Session(SessionEvent::ApprovalRequested { turn, view }),
        );
    }

    pub(super) fn reply_approval(&mut self, id: &str, approval: u64, decision: &ApprovalDecision) {
        let Some(a) = self
            .state
            .tabs
            .get_mut(id)
            .and_then(|t| t.approvals.remove(&approval))
        else {
            return;
        };
        let reply = match decision {
            ApprovalDecision::AllowOnce => approve_decision(&a.pending, ApproveScope::Once),
            ApprovalDecision::AllowSession => approve_decision(&a.pending, ApproveScope::Session),
            // Edited content cannot be delivered to the agent; `approval/decide` refuses it.
            ApprovalDecision::AllowEdited { .. } | ApprovalDecision::Deny => {
                PermissionDecision::Reject
            }
        };
        tracing::info!(target: "mh::bridge", tab = id, "approval `{}`: {reply:?}", a.view.summary);
        self.state.dirty(Panel::Approvals);
        if a.pending.reply.send(reply).is_err() {
            self.tab_notice(
                id,
                NoticeLevel::Warn,
                "the agent no longer waits for this approval",
            );
        }
    }

    pub(super) fn expire_tab_approvals(&mut self) {
        let now = Instant::now();
        let expired: Vec<(String, ApprovalView)> = self
            .state
            .tabs
            .iter()
            .flat_map(|(id, tab)| {
                tab.approvals
                    .values()
                    .filter(|a| a.expires <= now)
                    .map(|a| (id.clone(), a.view.clone()))
            })
            .collect();
        for (tab, view) in expired {
            if self.is_main_tab(&tab) {
                // Left pending on the server, where another front-end may still answer.
                self.main_drop_approval(&tab, view.id);
                continue;
            }
            self.tab_notice(
                &tab,
                NoticeLevel::Warn,
                format!("approval for `{}` expired", view.summary),
            );
            self.feed(
                &tab,
                CoreInput::Cmd(ReplCommand::DecideApproval {
                    id: view.id,
                    shown_hash: view.diff_hash,
                    decision: ApprovalDecision::Deny,
                }),
            );
            // In case the core no longer tracked it.
            self.reply_approval(&tab, view.id, &ApprovalDecision::Deny);
        }
    }

    pub(super) fn decide(&mut self, id: &str, params: &Value) -> Result<Value, RpcError> {
        let stale = || {
            (
                ERR_STALE_APPROVAL,
                "unknown or expired approval id; refresh the approvals panel".to_string(),
            )
        };
        let raw = params
            .get("id")
            .or_else(|| params.get("approval_id"))
            .ok_or_else(|| invalid_params("missing `id`"))?;
        let approval = raw
            .as_u64()
            .or_else(|| {
                raw.as_str()?
                    .strip_prefix(&format!("ap_{id}_"))?
                    .parse()
                    .ok()
            })
            .ok_or_else(stale)?;
        let shown = match opt_str(params, "shown")? {
            Some(hash) => Some(hash),
            None => opt_str(params, "shown_hash")?,
        };
        let decision = req_str(params, "decision")?;
        self.expire_tab_approvals();
        let tab = self.state.tabs.get_mut(id).ok_or_else(stale)?;
        let pending = tab.approvals.get(&approval).ok_or_else(stale)?;
        let decision = match decision {
            "AllowOnce" | "allow_once" => ApprovalDecision::AllowOnce,
            "AllowSession" | "allow_session" => ApprovalDecision::AllowSession,
            "Deny" | "deny" => ApprovalDecision::Deny,
            "AllowEdited" | "allow_edited" => {
                // The permission reply cannot carry replacement content. Approving would run
                // the original, so only an unchanged "edit" is accepted.
                if req_str(params, "content")? != pending.diff.new {
                    return Err((
                        ERR_DENIED,
                        "this agent cannot apply edited content; deny and describe the change, or allow the original".into(),
                    ));
                }
                ApprovalDecision::AllowOnce
            }
            other => {
                return Err(invalid_params(format!(
                    "unknown decision `{other}`; use AllowOnce, AllowSession, AllowEdited or Deny"
                )));
            }
        };
        if self.is_main_tab(id) {
            let current = self
                .state
                .tabs
                .get(id)
                .and_then(|t| t.approvals.get(&approval))
                .and_then(|a| a.view.diff_hash.clone());
            if !matches!(decision, ApprovalDecision::Deny) && shown.map(str::to_string) != current {
                return Err((
                    ERR_STALE_HASH,
                    "the shown request does not match the pending one; review it again".into(),
                ));
            }
            self.reply_approval(id, approval, &decision);
            self.main_drop_approval(id, approval);
            self.emit(id, ReplEvent::ApprovalResolved { id: approval });
            return Ok(json!({"ok": true}));
        }
        let tab = self.state.tabs.get_mut(id).ok_or_else(stale)?;
        let effects = tab.core.handle(CoreInput::Cmd(ReplCommand::DecideApproval {
            id: approval,
            shown_hash: shown.map(str::to_string),
            decision,
        }));
        let accepted = effects
            .iter()
            .any(|e| matches!(e, Effect::ReplyApproval { .. }));
        self.run_effects(id, effects);
        if accepted {
            Ok(json!({"ok": true}))
        } else {
            Err((
                ERR_STALE_HASH,
                "the shown diff does not match the pending request; review it again".into(),
            ))
        }
    }
}

fn truncate_activity(raw: &str, max_chars: usize) -> String {
    let single = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (i, ch) in single.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

pub(super) fn normalize_activity_tool(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("MCP Tool ") {
        s = rest.trim();
    } else if let Some(rest) = s.strip_prefix("Run ").or_else(|| s.strip_prefix("run ")) {
        s = rest.trim();
    }
    for prefix in [
        "mcp__mini-harness__",
        "mcp__mini_harness__",
        "mcp_mini-harness_",
        "mcp_mini_harness_",
        "mini-harness/",
        "mini_harness/",
        "mini-harness:",
        "mini_harness:",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
            break;
        }
    }
    if let Some(inner) = s
        .strip_prefix("mcp(")
        .and_then(|rest| rest.strip_suffix(')'))
        && let Some((_, tool)) = inner.split_once('/')
    {
        s = tool.trim();
    }
    truncate_activity(if s.is_empty() { "tool" } else { s }, 56)
}

pub(super) fn summarize_plan_activity(plan_body: &str) -> Option<String> {
    let lines: Vec<&str> = plan_body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let active = lines
        .iter()
        .find(|l| l.starts_with("[in_progress]") || l.starts_with("[running]"))
        .or_else(|| lines.iter().find(|l| l.starts_with("[pending]")))
        .copied()
        .unwrap_or(lines[0]);
    let done = lines
        .iter()
        .filter(|l| l.starts_with("[completed]") || l.starts_with("[done]"))
        .count();
    let cleaned = active
        .trim_start_matches("[in_progress]")
        .trim_start_matches("[running]")
        .trim_start_matches("[pending]")
        .trim_start_matches("[completed]")
        .trim_start_matches("[done]")
        .trim();
    let summary = if lines.len() > 1 {
        format!("{done}/{} {}", lines.len(), truncate_activity(cleaned, 48))
    } else {
        truncate_activity(cleaned, 56)
    };
    (!summary.is_empty()).then_some(summary)
}
