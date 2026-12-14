use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueTarget {
    Core(u64),
    Pending(usize),
    Inbox(u64),
}

impl UiActor {
    // ----- tab methods ------------------------------------------------------

    pub(super) fn require_tab(&self, params: &Value) -> Result<String, RpcError> {
        let id = req_str(params, "tab")?;
        if self.state.tabs.contains_key(id) {
            Ok(id.to_string())
        } else {
            Err(invalid_params(format!(
                "unknown tab `{id}`; open one with tab/open"
            )))
        }
    }

    pub(super) fn tab_method(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        if !TAB_METHODS.contains(&method) {
            return Err((ERR_METHOD_NOT_FOUND, format!("method not found: {method}")));
        }
        match method {
            "tab/open" => return self.tab_open(params),
            "panel/action" => return self.panel_action(params),
            m if m.starts_with("log/") => return self.log_method(m, params),
            m if m.starts_with("cast/") => return self.cast_method(m, params),
            m if m.starts_with("shell/") => return self.shell_method(m, params),
            m if m.starts_with("admin/") => return self.admin_method(m, params),
            "sessions/list" => return self.sessions_list(params),
            "sessions/preview" => return self.sessions_preview(params),
            "sessions/resume" => return self.sessions_resume(params),
            "settings/get" => return self.settings_get(),
            "settings/update" => return self.settings_update(params),
            // Requests are answered later by `handle_line`; this is the notification form.
            "accounts/usage" => {
                self.accounts_usage(params, None)?;
                return Ok(json!({"accepted": true}));
            }
            _ => {}
        }
        if method == "design/reply" {
            return self.design_reply(params);
        }
        let id = self.require_tab(params)?;
        match method {
            "design/start" => self.design_start(&id, params),
            "tab/close" => self.tab_close(&id),
            "tab/focus" => {
                self.state.active_tab = id;
                self.state.dirty(Panel::Settings);
                Ok(json!({"ok": true}))
            }
            "repl/submit" => {
                let text = req_str(params, "text")?;
                if text.trim().is_empty() {
                    return Err(invalid_params("prompt is empty"));
                }
                if text.len() > MAX_PROMPT_BYTES {
                    return Err(invalid_params("prompt exceeds 64 KiB; split it"));
                }
                let now = params.get("now").and_then(Value::as_bool).unwrap_or(false);
                if let Some(result) = self.orchestrator_submit(&id, text) {
                    return result;
                }
                if let Some(tab) = self.state.tabs.get_mut(&id) {
                    tab.slash_alias = text.split_whitespace().next().map(str::to_string);
                }
                let trimmed = text.trim();
                let is_command = trimmed.starts_with('/') || trimmed.starts_with('!');
                if !now && !is_command && self.intercept_tab_prompt(&id, text.to_string(), false) {
                    return Ok(json!({"accepted": true}));
                }
                let cmd = if now {
                    ReplCommand::SubmitNow(text.to_string())
                } else {
                    ReplCommand::Submit(text.to_string())
                };
                self.feed(&id, CoreInput::Cmd(cmd));
                Ok(json!({"accepted": true}))
            }
            "repl/steer" => {
                let text = req_str(params, "text")?;
                if text.trim().is_empty() {
                    return Err(invalid_params("prompt is empty"));
                }
                if text.len() > MAX_PROMPT_BYTES {
                    return Err(invalid_params("prompt exceeds 64 KiB; split it"));
                }
                if let Some(result) = self.orchestrator_submit(&id, text) {
                    return result;
                }
                if let Some(tab) = self.state.tabs.get_mut(&id) {
                    tab.slash_alias = text.split_whitespace().next().map(str::to_string);
                }
                let trimmed = text.trim();
                let is_command = trimmed.starts_with('/') || trimmed.starts_with('!');
                if !is_command && self.intercept_tab_prompt(&id, text.to_string(), true) {
                    return Ok(json!({"accepted": true}));
                }
                self.feed(&id, CoreInput::Cmd(ReplCommand::Submit(text.to_string())));
                Ok(json!({"accepted": true}))
            }
            "repl/queue_send_now" => {
                if self.is_main_tab(&id) {
                    return Err(invalid_params(
                        "queue controls are not supported on the main tab",
                    ));
                }
                match self.resolve_queue_target(&id, params)? {
                    QueueTarget::Core(qid) => {
                        self.feed(&id, CoreInput::Cmd(ReplCommand::SendQueuedNow(qid)));
                    }
                    QueueTarget::Pending(idx) => self.send_pending_now(&id, idx)?,
                    QueueTarget::Inbox(msg_id) => self.send_inbox_now(&id, msg_id)?,
                }
                Ok(json!({"ok": true}))
            }
            "repl/queue_drop" => {
                if self.is_main_tab(&id) {
                    return Err(invalid_params(
                        "queue controls are not supported on the main tab",
                    ));
                }
                match self.resolve_queue_target(&id, params)? {
                    QueueTarget::Core(qid) => {
                        self.feed(&id, CoreInput::Cmd(ReplCommand::DropQueued(qid)));
                    }
                    QueueTarget::Pending(idx) => {
                        if let Some(tab) = self.state.tabs.get_mut(&id)
                            && idx < tab.pending_queue.len()
                        {
                            let _ = tab.pending_queue.remove(idx);
                        }
                        self.emit_queue_status(&id);
                    }
                    QueueTarget::Inbox(msg_id) => {
                        if let Some(tab) = self.state.tabs.get(&id)
                            && let Some(inbox) = tab.session.as_ref().and_then(|s| s.inbox())
                        {
                            let _ = inbox.drop_by_id(msg_id);
                        }
                        self.emit_queue_status(&id);
                    }
                }
                Ok(json!({"ok": true}))
            }
            "repl/queue_clear" => {
                if self.is_main_tab(&id) {
                    return Err(invalid_params(
                        "queue controls are not supported on the main tab",
                    ));
                }
                let core_ids: Vec<u64> = self
                    .state
                    .tabs
                    .get(&id)
                    .map(|tab| {
                        tab.core
                            .snapshot()
                            .status
                            .queued_items
                            .into_iter()
                            .map(|q| q.id)
                            .collect()
                    })
                    .unwrap_or_default();
                let core_count = core_ids.len();
                for qid in core_ids {
                    self.feed(&id, CoreInput::Cmd(ReplCommand::DropQueued(qid)));
                }
                let other = if let Some(tab) = self.state.tabs.get_mut(&id) {
                    let pending = tab.pending_queue.len();
                    tab.pending_queue.clear();
                    let mut inbox = tab
                        .session
                        .as_ref()
                        .and_then(|s| s.inbox())
                        .map_or(0, |i| i.clear());
                    inbox += tab.inbox.clear();
                    pending + inbox
                } else {
                    0
                };
                self.emit_queue_status(&id);
                Ok(json!({"ok": true, "cleared": core_count + other}))
            }
            "repl/cancel" => {
                if self.is_main_tab(&id) {
                    self.main_cancel(&id);
                    return Ok(json!({"ok": true}));
                }
                let idle = self
                    .state
                    .tabs
                    .get(&id)
                    .is_some_and(|t| t.core.state() == CoreState::Idle);
                if idle {
                    if let Some(tab) = self.state.tabs.get_mut(&id) {
                        tab.pending_queue.clear();
                        tab.inbox.clear();
                        if let Some(session) = &tab.session
                            && let Some(inbox) = session.inbox()
                        {
                            inbox.clear();
                        }
                    }
                    self.emit_queue_status(&id);
                    return Ok(json!({"ok": true}));
                }
                self.feed(&id, CoreInput::Cmd(ReplCommand::Cancel));
                if let Some(tab) = self.state.tabs.get_mut(&id) {
                    tab.pending_queue.clear();
                    tab.inbox.clear();
                    if let Some(session) = &tab.session
                        && let Some(inbox) = session.inbox()
                    {
                        inbox.clear();
                    }
                }
                self.sync_queue_status(&id);
                Ok(json!({"ok": true}))
            }
            "repl/complete" => {
                let line = req_str(params, "line")?;
                let cursor = u64_param(params, &["cursor"])
                    .map_or(line.len(), |c| usize::try_from(c).unwrap_or(usize::MAX));
                let tab = &self.state.tabs[&id];
                let done = tab
                    .core
                    .completer()
                    .complete(line, cursor, tab.core.catalog());
                let items: Vec<Value> = done
                    .items
                    .iter()
                    .map(|i| json!({"word": i.insert, "description": i.description, "takes_arg": i.takes_arg}))
                    .collect();
                Ok(json!({"start": done.start, "end": done.end, "items": items,
                          "path_prefix": done.path_prefix}))
            }
            "approval/decide" => self.decide(&id, params),
            "ui/pick_result" => self.pick_result(&id, params),
            "view/resync" => {
                self.view_resync(&id);
                Ok(json!({"ok": true}))
            }
            // `TAB_METHODS` and this match list the same names.
            other => Err((ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))),
        }
    }

    pub(super) fn view_resync(&mut self, id: &str) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        tab.rev += 1;
        let mut snapshot = tab.core.snapshot();
        if let Some(main) = &tab.main {
            snapshot.blocks = main.reducer.blocks().to_vec();
        }
        let active_model = tab.active_model().map(str::to_string);
        let blocks: Vec<Value> = merged_blocks(&snapshot.blocks, &tab.local_blocks)
            .into_iter()
            .map(|b| {
                let mut item = json!({
                    "id": b.id,
                    "kind": b.kind,
                    "title": b.title,
                    "text": b.text,
                    "status": b.status,
                    "finished": b.status.is_some(),
                });
                if b.kind == BlockKind::Tool
                    && let Some(obj) = item.as_object_mut()
                {
                    obj.insert("prefenced".into(), json!(true));
                }
                if b.kind == BlockKind::Assistant
                    && let Some(model) = active_model.as_deref()
                    && let Some(obj) = item.as_object_mut()
                {
                    obj.insert("model".into(), json!(model));
                }
                item
            })
            .collect();
        let params = json!({
            "tab": id,
            "rev": tab.rev,
            "blocks": blocks,
            "history": tab.history,
            "catalog": catalog_json(id, &snapshot.catalog),
            "status": with_quota(
                tab.status_json_with_settings(&self.state.settings_data),
                &self.state.quota_summary,
                self.state.quota_level,
            ),
        });
        self.notify_ui("view/snapshot", params);
        self.announce_tab(id);
    }

    /// Resolves a queued item by stable `id`, or falls back to a 0-based `index`.
    fn resolve_queue_target(&self, tab_id: &str, params: &Value) -> Result<QueueTarget, RpcError> {
        if let Some(id) = u64_param(params, &["id", "item_id"]) {
            return Ok(Self::classify_queue_id(id));
        }
        if let Some(index) = u64_param(params, &["index"])
            && let Ok(idx) = usize::try_from(index)
            && let Some(tab) = self.state.tabs.get(tab_id)
        {
            let (_, items) = tab.effective_queue_json();
            if let Some(id) = items
                .get(idx)
                .and_then(|item| item.get("id"))
                .and_then(Value::as_u64)
            {
                return Ok(Self::classify_queue_id(id));
            }
        }
        Err(invalid_params("missing or unknown queued item `id`"))
    }

    fn classify_queue_id(id: u64) -> QueueTarget {
        if let Some(idx) = id
            .checked_sub(PENDING_QUEUE_ID_BASE)
            .and_then(|v| usize::try_from(v).ok())
        {
            return QueueTarget::Pending(idx);
        }
        if let Some(msg_id) = id.checked_sub(INBOX_QUEUE_ID_BASE) {
            return QueueTarget::Inbox(msg_id);
        }
        QueueTarget::Core(id)
    }

    fn send_pending_now(&mut self, id: &str, idx: usize) -> Result<(), RpcError> {
        let text = {
            let Some(tab) = self.state.tabs.get_mut(id) else {
                return Err(invalid_params("unknown tab"));
            };
            if idx >= tab.pending_queue.len() {
                return Err(invalid_params("queued item is no longer present"));
            }
            tab.pending_queue.remove(idx).unwrap_or_default()
        };
        let ready_idle = self.state.tabs.get(id).is_some_and(|tab| {
            tab.core.state() == CoreState::Idle
                && !tab.connecting
                && !tab.compacting
                && tab.session.is_some()
        });
        if ready_idle {
            self.feed(id, CoreInput::Cmd(ReplCommand::Submit(text)));
        } else if let Some(inbox) = self
            .state
            .tabs
            .get(id)
            .and_then(|tab| tab.session.as_ref())
            .and_then(|session| session.inbox())
        {
            let _ = inbox.push("user", InboxKind::Steer, text);
        } else if let Some(tab) = self.state.tabs.get_mut(id) {
            tab.pending_queue.push_front(text);
        }
        self.emit_queue_status(id);
        Ok(())
    }

    fn send_inbox_now(&mut self, id: &str, msg_id: u64) -> Result<(), RpcError> {
        let (msg, inbox) = {
            let Some(tab) = self.state.tabs.get(id) else {
                return Err(invalid_params("unknown tab"));
            };
            let Some(inbox) = tab.session.as_ref().and_then(|s| s.inbox()) else {
                return Err(invalid_params("session inbox is not available"));
            };
            let Some(msg) = inbox.drop_by_id(msg_id) else {
                return Err(invalid_params("queued item is no longer present"));
            };
            (msg, inbox)
        };
        let ready_idle = self.state.tabs.get(id).is_some_and(|tab| {
            tab.core.state() == CoreState::Idle
                && !tab.connecting
                && !tab.compacting
                && tab.session.is_some()
        });
        if ready_idle {
            self.feed(id, CoreInput::Cmd(ReplCommand::Submit(msg.text)));
        } else {
            let _ = inbox.push(msg.from, InboxKind::Steer, msg.text);
        }
        self.emit_queue_status(id);
        Ok(())
    }

    /// Builds the session settings of a new tab from `tab/open` parameters.
    pub(super) fn tab_spec(&self, params: &Value) -> Result<Option<SessionSpec>, RpcError> {
        let profile = opt_str(params, "profile")?;
        let server = opt_str(params, "server")?;
        let session = opt_str(params, "session")?;
        let cwd = opt_str(params, "cwd")?;
        if opt_str(params, "worker")?.is_some() {
            return Err((
                ERR_DENIED,
                "tabs cannot target a fleet worker yet; use open_shell on that worker".into(),
            ));
        }
        let Some(mut spec) = self.cfg.session.clone() else {
            if profile.or(server).or(session).or(cwd).is_some() {
                return Err((
                    ERR_DENIED,
                    "no agent session; restart `ui` without --no-connect".into(),
                ));
            }
            return Ok(None);
        };
        let normalize = crate::fleet::ctl::normalize_fleet_server_addr;
        match (profile, server) {
            (Some(_), Some(_)) => {
                return Err(invalid_params("give `profile` or `server`, not both"));
            }
            (Some(name), None) => {
                let store = load_profiles(&default_profiles_path())
                    .map_err(|e| invalid_params(format!("{e:#}")))?;
                let p = store.profiles.get(name).ok_or_else(|| {
                    invalid_params(format!(
                        "unknown profile `{name}`; add it with `fleet login`"
                    ))
                })?;
                spec.remote_addr = Some(normalize(&p.server));
                spec.remote_token = p.token.clone();
                let tls = TlsClientOptions {
                    enabled: p.tls,
                    ca_cert: p.ca_cert.clone(),
                    server_name: None,
                    insecure_skip_verify: p.tls_insecure,
                };
                spec.remote_tls = tls.is_enabled().then_some(tls);
            }
            (None, Some(server)) => {
                let addr = normalize(server);
                // The configured token belongs to the configured server only.
                if spec.remote_addr.as_ref() != Some(&addr) {
                    spec.remote_token = None;
                }
                spec.remote_addr = Some(addr);
            }
            (None, None) => {}
        }
        let root = match cwd {
            Some(cwd) => spec
                .guard
                .resolve_existing(cwd)
                .map_err(|e| invalid_params(format!("bad cwd: {e:#}")))?,
            None => spec.guard.root().to_path_buf(),
        };
        let is_remote = spec.remote_addr.is_some();
        let guard = fresh_tab_guard(
            &root,
            spec.config.allow_outside_workspace,
            self.cfg.session.as_ref(),
            is_remote,
        )
        .map_err(|e| invalid_params(format!("bad cwd: {e:#}")))?;
        spec.config.cwd = guard.root().to_path_buf();
        spec.guard = guard;
        spec.config.resume_session = session.map(str::to_string);
        Ok(Some(spec))
    }

    pub(super) fn tab_open(&mut self, params: &Value) -> Result<Value, RpcError> {
        if self.state.tabs.len() >= MAX_TABS {
            return Err((ERR_DENIED, "too many tabs; close one first".into()));
        }
        let spec = self.tab_spec(params)?;
        let profile = opt_str(params, "profile")?.map(str::to_string);
        let mut tab = TabState::new(spec, profile);
        if !tab.show_thoughts
            && let Some(thoughts) = self.state.settings_thoughts
        {
            tab.show_thoughts = thoughts;
        }
        if let Some(session) = opt_str(params, "session")? {
            let url = tab.server().unwrap_or("local");
            tab.lock = Some(
                SessionLock::try_acquire_as(url, session, "nvim")
                    .map_err(|e| (ERR_DENIED, e.to_string()))?,
            );
        }
        let id = format!("t{}", self.state.next_tab);
        self.state.next_tab += 1;
        let root = tab
            .spec
            .as_ref()
            .map(|s| s.guard.root().display().to_string());
        self.state.tabs.insert(id.clone(), tab);
        self.state.active_tab = id.clone();
        self.announce_tab(&id);
        self.connect_tab(&id);
        Ok(json!({"tab": id, "workspace_root": root}))
    }

    /// Cancels the turn, releases the lock and removes the tab.
    pub(super) fn tab_close(&mut self, id: &str) -> Result<Value, RpcError> {
        self.feed(id, CoreInput::Cmd(ReplCommand::Cancel));
        self.cancel_designs(id);
        if let Some(mut tab) = self.state.tabs.remove(id) {
            // Closing a view of the main agent neither cancels its turn nor answers for it.
            if tab.main.is_none() {
                for (_, a) in std::mem::take(&mut tab.approvals) {
                    let _ = a.pending.reply.send(PermissionDecision::Reject);
                }
            }
            drop(tab.lock.take());
            let recorder = tab.recorder.take();
            if let Some(recorder) = recorder {
                // The tab is gone, so a failure can only be logged.
                if let Err(err) = finish_recording(recorder) {
                    tracing::warn!(target: "mh::bridge", "recording not saved: {err:#}");
                }
            }
            match tab.session.take() {
                // The cancel queued above may be aborted, so `close_session` repeats it.
                Some(session) => {
                    let busy = tab.status.busy;
                    let tasks = std::mem::take(&mut tab.tasks);
                    self.tasks
                        .push(tokio::spawn(close_session(session, tasks, busy)));
                }
                None => tab.tasks.iter().for_each(JoinHandle::abort),
            }
        }
        self.state.casts.retain(|_, c| c.tab.as_deref() != Some(id));
        self.state.shells.retain(|_, s| s.tab != id);
        if self.state.active_tab == id {
            self.state.active_tab = self.state.tabs.keys().next().cloned().unwrap_or_default();
        }
        if self.log_tab.as_deref() == Some(id) {
            self.log_tab = Some(self.state.active_tab.clone());
        }
        self.state.dirty(Panel::Approvals);
        Ok(json!({"ok": true, "active": self.state.active_tab}))
    }

    pub(super) async fn shutdown_tabs(&mut self) {
        self.state.designs.clear();
        for (_, mut tab) in std::mem::take(&mut self.state.tabs) {
            if tab.main.is_none() {
                for (_, a) in std::mem::take(&mut tab.approvals) {
                    let _ = a.pending.reply.send(PermissionDecision::Reject);
                }
            }
            let tasks = std::mem::take(&mut tab.tasks);
            if let Some(recorder) = tab.recorder.take()
                && let Err(err) = finish_recording(recorder)
            {
                tracing::warn!(target: "mh::bridge", "recording not saved: {err:#}");
            }
            match tab.session.take() {
                Some(session) => close_session(session, tasks, tab.status.busy).await,
                None => tasks.iter().for_each(JoinHandle::abort),
            }
        }
    }

    // ----- logs -------------------------------------------------------------

    pub(super) fn push_log(&mut self, method: &str, mut params: Value) {
        if let Some(tab) = &self.log_tab
            && let Some(obj) = params.as_object_mut()
        {
            obj.insert("tab".into(), json!(tab));
        }
        self.notify_ui(method, params);
    }

    /// Logs are the lossy lane: while the writer is behind they stay in the forwarder.
    pub(super) fn flush_logs(&mut self) {
        if !self.state.initialized
            || !(self.state.native || self.log_tab.is_some())
            || self.outbox.len() >= OUTBOX_PATCH_LIMIT
        {
            return;
        }
        let Some(logs) = self.logs.as_mut() else {
            return;
        };
        logs.drain(Instant::now());
        for (method, params) in logs.take(Instant::now()) {
            self.push_log(method, params);
        }
    }

    pub(super) fn log_method(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let limit = u64_param(params, &["limit"])
            .and_then(|l| usize::try_from(l).ok())
            .unwrap_or(DEFAULT_LOG_SNAPSHOT);
        let Some(logs) = self.logs.as_mut() else {
            return Err((
                ERR_DENIED,
                "diagnostics are not installed in this process".into(),
            ));
        };
        let snapshot = match method {
            "log/subscribe" => {
                let mut filter = params.clone();
                if let Some(obj) = filter.as_object_mut() {
                    obj.retain(|k, v| {
                        matches!(k.as_str(), "min_level" | "targets" | "grep") && !v.is_null()
                    });
                }
                let subscription: LogSubscription = serde_json::from_value(filter)
                    .map_err(|e| invalid_params(format!("bad log filter: {e}")))?;
                logs.subscribe(subscription);
                self.log_tab = Some(
                    opt_str(params, "tab")?
                        .unwrap_or(&self.state.active_tab)
                        .to_string(),
                );
                Some(logs.snapshot(limit))
            }
            "log/resync" => Some(logs.snapshot(limit)),
            "log/unsubscribe" => {
                logs.unsubscribe();
                None
            }
            "log/clear" => {
                logs.clear();
                Some(logs.snapshot(limit))
            }
            "log/export" => {
                let path = PathBuf::from(req_str(params, "path")?);
                if !path.is_absolute() {
                    return Err(invalid_params("`path` must be absolute"));
                }
                let json = params.get("json").and_then(Value::as_bool) == Some(true);
                let written = logs.export(&path, json).map_err(|e| {
                    (
                        ERR_DENIED,
                        format!("cannot export (choose a new file name): {e}"),
                    )
                })?;
                return Ok(json!({"records": written, "path": path.display().to_string()}));
            }
            "log/get" => {
                let seq =
                    u64_param(params, &["seq"]).ok_or_else(|| invalid_params("missing `seq`"))?;
                let record = logs
                    .get(seq)
                    .ok_or_else(|| invalid_params("that record is no longer retained"))?;
                return Ok(json!({ "record": record.as_ref() }));
            }
            other => return Err((ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))),
        };
        if let Some(snapshot) = snapshot {
            self.push_log("log/snapshot", snapshot);
        }
        Ok(json!({"ok": true}))
    }

    // ----- sidebar panels ---------------------------------------------------

    pub(super) fn panel_lines(&self, panel: &str) -> Option<Vec<String>> {
        let rendered = |p| self.state.render(p).into_iter().map(|l| l.text).collect();
        Some(match panel {
            "workers" => {
                if self.cfg.admin.is_some() {
                    let mut lines = vec![
                        "# workers — a approve · x reject · R restart · S shutdown · U update · t shell · r refresh"
                            .to_string(),
                    ];
                    if let Some(err) = &self.state.admin_workers_error {
                        lines.push(format!("# {err}"));
                    }
                    match &self.state.admin_workers {
                        Some(workers) if !workers.is_empty() => {
                            for w in workers {
                                let pending = if !w.approved { " [pending]" } else { "" };
                                let draining = if w.draining { " draining" } else { "" };
                                lines.push(format!(
                                    "{}  {}{pending}{draining}  {}  {}/{}  tasks={}  [{}]",
                                    w.id,
                                    w.status,
                                    w.hostname,
                                    w.os,
                                    w.arch,
                                    w.active_tasks,
                                    w.tags.join(",")
                                ));
                            }
                        }
                        Some(_) => lines.push("# no workers registered".into()),
                        None if self.state.admin_workers_loading => lines.push("# loading…".into()),
                        None => lines.push("# press r to load workers".into()),
                    }
                    lines
                } else {
                    rendered(Panel::Workers)
                }
            }
            "settings" => {
                let tab = self.state.tabs.get(&self.state.active_tab)?;
                let or_default = |v: &Option<String>| v.clone().unwrap_or_else(|| "default".into());
                let mut lines = vec![
                    format!("backend:        {}", tab.info.backend),
                    format!("model:          {}", or_default(&tab.info.model)),
                    format!("reasoning:      {}", or_default(&tab.info.reasoning)),
                    format!("permission:     {}", tab.permission),
                    format!("show_thoughts:  {}", tab.show_thoughts),
                    format!("rtk_condense:   {}", self.state.settings_data.rtk_condense),
                    format!(
                        "native_compact: {}",
                        self.state.settings_data.native_compact
                    ),
                    String::new(),
                    "# usage".into(),
                ];
                lines.extend(tab.info.usage.iter().cloned());
                lines.extend([String::new(), "# settings.json".into()]);
                lines.extend(self.state.settings.iter().cloned());
                lines
            }
            "servers" => server_lines(),
            "recordings" => {
                let mut lines = vec!["# recordings — <CR> play · r refresh".to_string()];
                if let Some(err) = &self.state.admin_recordings_error {
                    lines.push(format!("# server: {err}"));
                }
                for rec in &self.state.admin_recordings {
                    let secs = rec.duration_ms as f64 / 1000.0;
                    lines.push(format!(
                        "[server] {}  worker={}  {secs:.1}s  {}B",
                        rec.id, rec.worker, rec.bytes
                    ));
                }
                let local = recording_lines();
                let has_local = local.iter().any(|l| !l.starts_with('#'));
                if has_local || self.state.admin_recordings.is_empty() {
                    lines.extend(local);
                }
                lines
            }
            "approvals" => {
                let mut lines = vec!["# approvals — y allow · n deny · r refresh".to_string()];
                if let Some(err) = &self.state.admin_approvals_error {
                    lines.push(format!("# server: {err}"));
                }
                for a in &self.state.admin_approvals {
                    lines.push(format!(
                        "[server] {}  worker={}  [{}]  {}",
                        a.approval_id,
                        a.worker_id,
                        a.kind.as_deref().unwrap_or("tool"),
                        a.title.replace(['\n', '\r'], " ")
                    ));
                }
                lines.extend(self.state.tabs.iter().flat_map(|(id, tab)| {
                    tab.approvals.values().map(move |a| {
                        format!(
                            "{}  [{}]  {}",
                            approval_wire_id(id, a.view.id),
                            a.view.tool,
                            a.view.summary.replace(['\n', '\r'], " ")
                        )
                    })
                }));
                lines.extend(
                    self.state
                        .approvals
                        .iter()
                        .map(|a| format!("{}  {}", a.id, a.title.replace(['\n', '\r'], " "))),
                );
                if lines.len() == 1 {
                    lines.push("# nothing pending".into());
                }
                lines
            }
            "tokens" => {
                let mut lines = vec![
                    "# tokens — c create · f freeze · u unfreeze · x revoke · R renew · r refresh"
                        .to_string(),
                ];
                if self.cfg.admin.is_none() {
                    lines.push("# admin disabled; start with --admin-url".into());
                } else {
                    if let Some(err) = &self.state.admin_tokens_error {
                        lines.push(format!("# {err}"));
                    }
                    if self.state.admin_tokens.is_empty() {
                        lines.push("# no tokens (press r to refresh)".into());
                    } else {
                        for t in &self.state.admin_tokens {
                            let lvl = t.admin_level.map(|l| format!("/{l}")).unwrap_or_default();
                            let exp = if t.expired {
                                "expired".to_string()
                            } else if let Some(ts) = t.expires_at {
                                let soon = if t.expiring_soon { " (soon)" } else { "" };
                                format!("exp={}{soon}", utc_time(ts))
                            } else {
                                "no-expiry".to_string()
                            };
                            // `effective_status` (expired/exhausted) is absent from old servers.
                            let status = if t.effective_status.is_empty() {
                                t.status.to_string()
                            } else {
                                t.effective_status.clone()
                            };
                            lines.push(format!(
                                "{}  {}  {}{lvl}  {status}  conns={}  {exp}",
                                t.id, t.name, t.role, t.active_connections
                            ));
                        }
                    }
                }
                lines
            }
            "connections" => {
                let mut lines = vec!["# connections — d disconnect · r refresh".to_string()];
                if self.cfg.admin.is_none() {
                    lines.push("# admin disabled; start with --admin-url".into());
                } else {
                    if let Some(err) = &self.state.admin_connections_error {
                        lines.push(format!("# {err}"));
                    }
                    if self.state.admin_connections.is_empty() {
                        lines.push("# no active connections (press r to refresh)".into());
                    } else {
                        for c in &self.state.admin_connections {
                            lines.push(format!(
                                "{}  {}  {}  {}  {}  token={}  {}s",
                                c.conn_id,
                                c.kind,
                                c.label,
                                c.peer,
                                c.status,
                                c.token_name,
                                c.connected_secs
                            ));
                        }
                    }
                }
                lines
            }
            "audit" => {
                let mut lines = vec!["# audit (read-only) — r refresh".to_string()];
                if self.cfg.admin.is_none() {
                    lines.push("# admin disabled; start with --admin-url".into());
                } else {
                    if let Some(err) = &self.state.admin_audit_error {
                        lines.push(format!("# {err}"));
                    }
                    if self.state.admin_audit.is_empty() {
                        lines.push("# no audit records (press r to refresh)".into());
                    } else {
                        for r in &self.state.admin_audit {
                            let target = r.target.as_deref().unwrap_or("-");
                            let err_part = r
                                .error
                                .as_deref()
                                .map(|e| format!("  err={}", e.replace(['\n', '\r'], " ")))
                                .unwrap_or_default();
                            lines.push(format!(
                                "#{}  [{}]  {}  target={target}{err_part}",
                                r.seq, r.outcome, r.action
                            ));
                        }
                    }
                }
                lines
            }
            "accounts" => {
                let mut lines = vec!["# accounts (read-only) — r refresh".to_string()];
                if self.cfg.admin.is_none() {
                    lines.push("# admin disabled; start with --admin-url".into());
                } else {
                    if let Some(err) = &self.state.admin_accounts_error {
                        lines.push(format!("# {err}"));
                    }
                    if !self.state.quota_summary.is_empty() {
                        lines.push(format!("quota: {}", self.state.quota_summary));
                    }
                    if self.state.admin_accounts.is_empty() {
                        lines.push("# no accounts (press r to refresh)".into());
                    }
                    for a in &self.state.admin_accounts {
                        let on = if a.enabled { "enabled" } else { "disabled" };
                        lines.push(format!(
                            "{}  {}  {on}  prio={}",
                            a.name, a.backend, a.priority
                        ));
                        for q in &a.quotas {
                            match (q.remaining_pct, q.detail.as_deref()) {
                                (Some(p), _) => lines.push(format!(
                                    "  {} {} {p:.0}%",
                                    q.label,
                                    harness_agent::accounts::format_quota_bar(p)
                                )),
                                (None, Some(d)) => lines.push(format!("  {} {d}", q.label)),
                                _ => {}
                            }
                        }
                    }
                    lines.push(
                        "# manage accounts with `mini_harness account …` (human only)".into(),
                    );
                }
                lines
            }
            "pairings" => {
                let mut lines = vec!["# pairings — a approve · d deny · r refresh".to_string()];
                if self.cfg.admin.is_none() {
                    lines.push("# admin disabled; start with --admin-url".into());
                } else {
                    if let Some(err) = &self.state.admin_pairings_error {
                        lines.push(format!("# {err}"));
                    }
                    if self.state.admin_pairings.is_empty() {
                        lines.push("# no pending pairings (press r to refresh)".into());
                    }
                    for p in &self.state.admin_pairings {
                        lines.push(format!(
                            "{}  {}  {}/{}  peer={}  code={}  fp={}",
                            p.id, p.hostname, p.os, p.arch, p.peer, p.pair_code_hint, p.fingerprint
                        ));
                    }
                }
                lines
            }
            "schedules" => {
                let mut lines = vec!["# schedules — x cancel · r refresh".to_string()];
                if self.cfg.admin.is_none() {
                    lines.push("# admin disabled; start with --admin-url".into());
                } else {
                    if let Some(err) = &self.state.admin_schedules_error {
                        lines.push(format!("# {err}"));
                    }
                    if self.state.admin_schedules.is_empty() {
                        lines.push("# no schedules (press r to refresh)".into());
                    }
                    for s in &self.state.admin_schedules {
                        let every = s
                            .interval_secs
                            .map_or_else(|| "once".to_string(), |i| format!("every {i}s"));
                        lines.push(format!(
                            "{}  {}  next={}  {every}  by={}  {}",
                            s.id,
                            s.label,
                            utc_time(s.next_fire_unix),
                            s.created_by,
                            s.prompt
                        ));
                    }
                }
                lines
            }
            "main_config" => {
                let mut lines = vec!["# main agent config — m mode · r refresh".to_string()];
                if self.cfg.admin.is_none() {
                    lines.push("# admin disabled; start with --admin-url".into());
                } else {
                    if let Some(err) = &self.state.admin_main_config_error {
                        lines.push(format!("# {err}"));
                    }
                    match &self.state.admin_main_config {
                        Some(c) => {
                            lines.push(format!("approval_mode:            {}", c.approval_mode));
                            lines.push(format!("backend:                  {}", c.backend));
                            lines.push(format!(
                                "model:                    {}",
                                c.model.as_deref().unwrap_or("default")
                            ));
                            lines.push(format!(
                                "compact_stale_ttl_secs:   stored={} effective={}",
                                c.compact_stale_ttl_secs.stored, c.compact_stale_ttl_secs.effective
                            ));
                            lines.push(format!(
                                "subagent_default_backend: {}",
                                c.subagent_default_backend
                            ));
                        }
                        None => lines.push("# not loaded (press r to refresh)".into()),
                    }
                }
                lines
            }
            "debug" => match &self.logs {
                Some(logs) => {
                    let stats = logs.stats();
                    vec![format!(
                        "errors {}  warnings {}  records {}",
                        stats["error"], stats["warn"], stats["total"]
                    )]
                }
                None => vec!["# diagnostics are not installed".into()],
            },
            _ => return None,
        })
    }

    /// Structured, display-only payload for the Volt dashboard. Built exclusively from the
    /// safe admin DTOs: no token, no `pair_code` (only its hint), no `native`.
    pub(super) fn panel_data(&self, panel: &str) -> Option<Value> {
        let s = &self.state;
        match panel {
            "accounts" => {
                let mut data = accounts_data(&s.admin_accounts);
                data["quota_summary"] = json!(s.quota_summary);
                data["quota_level"] = json!(s.quota_level);
                data["error"] = json!(s.admin_accounts_error);
                Some(data)
            }
            "pairings" => Some(json!({
                "pairings": s.admin_pairings,
                "error": s.admin_pairings_error,
            })),
            "schedules" => Some(json!({
                "schedules": s.admin_schedules,
                "error": s.admin_schedules_error,
            })),
            "main_config" => Some(json!({
                "config": s.admin_main_config,
                "error": s.admin_main_config_error,
            })),
            _ => None,
        }
    }

    pub(super) fn push_panel(&mut self, panel: &str) {
        if let Some(lines) = self.panel_lines(panel) {
            let tab = self.state.active_tab.clone();
            let mut params = json!({"tab": tab, "panel": panel, "lines": lines});
            if let Some(data) = self.panel_data(panel) {
                params["data"] = data;
            }
            self.notify_ui("panel/update", params);
        }
    }

    pub(super) fn panel_action(&mut self, params: &Value) -> Result<Value, RpcError> {
        let panel = req_str(params, "panel")?;
        match panel {
            "workers" => {
                if self.cfg.admin.is_some() {
                    self.refresh_admin_workers();
                } else {
                    self.refresh_workers();
                }
            }
            "approvals" if self.cfg.admin.is_some() => self.refresh_admin_approvals(),
            "recordings" if self.cfg.admin.is_some() => self.refresh_admin_recordings(),
            "tokens" if self.cfg.admin.is_some() => self.refresh_admin_tokens(),
            "connections" if self.cfg.admin.is_some() => self.refresh_admin_connections(),
            "audit" if self.cfg.admin.is_some() => self.refresh_admin_audit(100, None, None),
            "accounts" if self.cfg.admin.is_some() => self.refresh_admin_accounts(false),
            "pairings" if self.cfg.admin.is_some() => self.refresh_admin_pairings(),
            "schedules" if self.cfg.admin.is_some() => self.refresh_admin_schedules(),
            "main_config" if self.cfg.admin.is_some() => self.refresh_admin_main_config(),
            "settings" => self.refresh_settings(),
            _ => {}
        }
        let lines = self.panel_lines(panel).ok_or_else(|| {
            invalid_params(format!(
                "unknown panel `{panel}`; use workers, servers, approvals, recordings, debug, settings, tokens, connections, audit, accounts, pairings, schedules or main_config"
            ))
        })?;
        let tab = opt_str(params, "tab")?.map_or_else(|| self.state.active_tab.clone(), Into::into);
        let mut update = json!({"tab": tab, "panel": panel, "lines": lines});
        if let Some(data) = self.panel_data(panel) {
            update["data"] = data;
        }
        self.notify_ui("panel/update", update);
        Ok(json!({"panel": panel, "lines": lines}))
    }
}
