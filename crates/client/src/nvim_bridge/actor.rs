use super::*;

impl UiActor {
    pub(super) fn new(cfg: BridgeConfig, inbound: mpsc::Sender<Inbound>) -> anyhow::Result<Self> {
        let (shell_tx, shell_rx) = mpsc::channel(CHANNEL_CAPACITY);
        Ok(Self {
            shell_tx,
            shell_rx,
            state: AppState::new(&cfg),
            logs: cfg.logs.clone().map(LogForwarder::new),
            log_tab: None,
            cfg,
            inbound,
            outbox: VecDeque::new(),
            session_token: random_hex_secure(16)?,
            tasks: Vec::new(),
        })
    }

    pub(super) fn toast(&mut self, level: &str, msg: impl Into<String>) {
        let msg = redact_secrets(&msg.into());
        self.state.log(format!("[{level}] {msg}"));
        if self.state.initialized && self.outbox.len() < OUTBOX_TOAST_LIMIT {
            self.outbox.push_back(notification(
                "view/toast",
                json!({"level": level, "msg": msg, "timeout_ms": 3000}),
            ));
        }
    }

    pub(super) fn send_open_diff(&mut self, index: usize) {
        let Some(a) = self.state.approvals.get(index) else {
            return;
        };
        let method = if self.state.native {
            "approval/requested"
        } else {
            "view/open_diff"
        };
        let msg = notification(
            method,
            json!({
                "approval_id": a.id,
                "path": a.diff.path,
                "filetype": a.diff.filetype,
                "old": a.diff.old,
                "new": a.diff.new,
            }),
        );
        self.outbox.push_back(msg);
    }

    pub(super) fn handle(&mut self, msg: Inbound) {
        match msg {
            Inbound::Line(line) => self.handle_line(&line),
            Inbound::Oversized => self.outbox.push_back(error_response(
                Value::Null,
                (
                    ERR_INVALID_REQUEST,
                    format!("line exceeds {MAX_LINE_BYTES} bytes; send a smaller request"),
                ),
            )),
            Inbound::Event(event) => self.handle_event(*event),
            Inbound::Eof => {}
        }
    }

    pub(super) fn handle_line(&mut self, line: &[u8]) {
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let value: Value = match serde_json::from_slice(line) {
            Ok(v) => v,
            Err(err) => {
                self.outbox.push_back(error_response(
                    Value::Null,
                    (ERR_PARSE, format!("parse error: {err}")),
                ));
                return;
            }
        };
        let id = value.get("id").cloned();
        let valid_id = id
            .as_ref()
            .is_none_or(|i| i.is_string() || i.is_number() || i.is_null());
        let method = value.get("method").and_then(Value::as_str);
        let (Some("2.0"), Some(method), true) = (
            value.get("jsonrpc").and_then(Value::as_str),
            method,
            valid_id,
        ) else {
            self.outbox.push_back(error_response(
                Value::Null,
                (ERR_INVALID_REQUEST, "not a JSON-RPC 2.0 request".into()),
            ));
            return;
        };
        let params = value.get("params").cloned().unwrap_or_else(|| json!({}));
        // Answered once the background refresh has finished.
        if method == "accounts/usage"
            && self.state.initialized
            && let Some(request) = id.clone()
        {
            if let Err(err) = self.accounts_usage(&params, Some(request.clone())) {
                self.outbox.push_back(error_response(request, err));
            }
            return;
        }
        let mark = self.outbox.len();
        let result = match method {
            "ui/init" => self.ui_init(&params),
            known if TAB_METHODS.contains(&known) && !self.state.initialized => {
                Err((ERR_INVALID_REQUEST, "call ui/init first".into()))
            }
            "ui/action" => parse_action(params).and_then(|a| self.action(a)),
            other => self.tab_method(other, &params),
        };
        // JSON-RPC notifications get no response.
        let Some(id) = id else {
            if let Err((_, msg)) = result {
                self.state.log(format!("notification failed: {msg}"));
            }
            return;
        };
        let response = match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(err) => error_response(id, err),
        };
        // The response must precede any notification the request produced.
        let pos = match method {
            "ui/init" => 0,
            // The client must learn the new id before notifications that carry it.
            "tab/open" | "cast/open" | "shell/open" | "sessions/resume" => {
                mark.min(self.outbox.len())
            }
            _ => self.outbox.len(),
        };
        self.outbox.insert(pos, response);
    }

    pub(super) fn ui_init(&mut self, params: &Value) -> Result<Value, RpcError> {
        if params.get("protocol").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
            return Err(invalid_params(format!(
                "unsupported protocol; this bridge speaks {PROTOCOL_VERSION} (restart `ui` so the runtime matches the binary)"
            )));
        }
        self.state.initialized = true;
        self.state.native = params.get("nvim_version").is_some() || params.get("panels").is_some();
        // Drop notifications queued for a previous view; everything is resent.
        self.outbox
            .retain(|m| m.get("method").is_none_or(|v| v == "view/toast"));
        for p in self.state.panels.values_mut() {
            p.full = true;
            p.dirty = true;
        }
        for i in 0..self.state.approvals.len() {
            self.send_open_diff(i);
        }
        if self.state.native {
            let ids: Vec<String> = self.state.tabs.keys().cloned().collect();
            for id in &ids {
                self.announce_tab(id);
            }
            for panel in [
                "servers",
                "recordings",
                "debug",
                "tokens",
                "connections",
                "audit",
            ] {
                self.push_panel(panel);
            }
            if self.cfg.admin.is_some() {
                self.refresh_admin_workers();
                self.refresh_admin_approvals();
                self.refresh_admin_recordings();
                self.refresh_admin_accounts(false);
            }
            let active = self.state.active_tab.clone();
            self.connect_tab(&active);
        } else {
            self.connect_session();
        }
        let panels: serde_json::Map<String, Value> = Panel::ALL
            .into_iter()
            .map(|p| {
                let rev = self.state.panels.get(&p).map_or(0, |s| s.rev);
                (p.name().to_string(), json!({ "rev": rev }))
            })
            .collect();
        Ok(json!({
            "protocol": PROTOCOL_VERSION,
            "session_token": self.session_token,
            "session_id": UI_SESSION_ID,
            "harness_bin": self.cfg.harness_bin,
            "panels": panels,
            "tab": self.state.active_tab,
            "workspace_root": self.cfg.session.as_ref().map(|s| s.guard.root().display().to_string()),
            "admin_enabled": self.cfg.admin.is_some(),
        }))
    }

    pub(super) fn check_session_id(session_id: &str) -> Result<(), RpcError> {
        if session_id == UI_SESSION_ID {
            Ok(())
        } else {
            Err(invalid_params(format!(
                "unknown session_id; use `{UI_SESSION_ID}` from ui/init"
            )))
        }
    }

    pub(super) fn action(&mut self, action: UiAction) -> Result<Value, RpcError> {
        match action {
            UiAction::SendPrompt { session_id, text } => {
                Self::check_session_id(&session_id)?;
                self.send_prompt(text)
            }
            UiAction::Cancel { session_id } => {
                Self::check_session_id(&session_id)?;
                self.state.queued_prompt = None;
                self.reject_all_approvals();
                if let Some(session) = self.state.session.clone() {
                    tokio::spawn(async move {
                        let _ = session.cancel().await;
                    });
                }
                Ok(json!({"ok": true}))
            }
            UiAction::Approve { approval_id, scope } => {
                let approval = self.take_approval(&approval_id)?;
                let decision = approve_decision(&approval.pending, scope);
                self.resolve_approval(approval, decision, "approved");
                Ok(json!({"ok": true}))
            }
            UiAction::Reject {
                approval_id,
                reason,
            } => {
                if reason.as_ref().is_some_and(|r| r.len() > MAX_REASON_BYTES) {
                    return Err(invalid_params("reason exceeds 1 KiB; shorten it"));
                }
                let approval = self.take_approval(&approval_id)?;
                let verb = match reason {
                    Some(r) => format!("rejected ({r})"),
                    None => "rejected".to_string(),
                };
                self.resolve_approval(approval, PermissionDecision::Reject, &verb);
                Ok(json!({"ok": true}))
            }
            UiAction::SwitchModel { session_id, model } => {
                Self::check_session_id(&session_id)?;
                self.switch_model(model)
            }
            UiAction::SwitchMode { session_id, mode } => {
                Self::check_session_id(&session_id)?;
                self.switch_mode(&mode)
            }
            UiAction::WorkerControl { worker_id, op } => {
                self.known_worker(&worker_id)?;
                // The fleet ctl protocol has no worker-control method; only the admin
                // API can send `worker/control`.
                Err((
                    ERR_DENIED,
                    format!(
                        "{op:?} is not available over the fleet ctl channel; use the Admin API worker-control operation (start the server with --admin-listen)"
                    ),
                ))
            }
            UiAction::OpenShell { worker_id } => self.open_shell(&worker_id),
            UiAction::TogglePanel { panel } => {
                if panel != "term" && Panel::parse(&panel).is_none() {
                    return Err(invalid_params(format!("unknown panel `{panel}`")));
                }
                Ok(json!({ "panel": panel }))
            }
            UiAction::Refresh { panel } => {
                let panels = match panel.as_deref() {
                    None => Panel::ALL.to_vec(),
                    Some(name) => vec![
                        Panel::parse(name)
                            .ok_or_else(|| invalid_params(format!("unknown panel `{name}`")))?,
                    ],
                };
                for p in panels {
                    if let Some(state) = self.state.panels.get_mut(&p) {
                        state.full = true;
                        state.dirty = true;
                    }
                    match p {
                        Panel::Workers => self.refresh_workers(),
                        Panel::Settings => self.refresh_settings(),
                        _ => {}
                    }
                }
                Ok(json!({"ok": true}))
            }
        }
    }

    // ----- ACP session ------------------------------------------------------

    pub(super) fn connect_session(&mut self) {
        let Some(spec) = self.cfg.session.clone() else {
            return;
        };
        if self.state.connecting || self.state.session.is_some() {
            return;
        }
        self.state.connecting = true;
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        self.tasks.push(tokio::spawn(pump_events(
            events_rx,
            spec.guard.clone(),
            self.inbound.clone(),
        )));
        let mut config = spec.config.clone();
        config.permission = self.state.permission;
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
        self.tasks.push(tokio::spawn(async move {
            let connect = switcher.connect_initial(&spec.guard);
            let event = match with_escalation_context(Some(escalation), connect).await {
                Ok(session) => Event::SessionReady(Arc::new(session)),
                Err(err) => Event::SessionFailed(redact_secrets(&format!("{err:#}"))),
            };
            let _ = inbound.send(Inbound::event(event)).await;
        }));
    }

    pub(super) fn send_prompt(&mut self, text: String) -> Result<Value, RpcError> {
        if text.trim().is_empty() {
            return Err(invalid_params("prompt is empty"));
        }
        if text.len() > MAX_PROMPT_BYTES {
            return Err(invalid_params("prompt exceeds 64 KiB; split it"));
        }
        if self.cfg.session.is_none() {
            return Err((
                ERR_DENIED,
                "no agent session; restart `ui` without --no-connect".into(),
            ));
        }
        if self.state.busy || self.state.queued_prompt.is_some() {
            return Err((
                ERR_INVALID_REQUEST,
                "a turn is already running; wait for it or cancel first".into(),
            ));
        }
        self.state.push_chat(ChatKind::User, "", &text, "");
        match self.state.session.clone() {
            Some(session) => {
                self.start_turn(session, text);
                Ok(json!({"accepted": true}))
            }
            None => {
                self.state.queued_prompt = Some(text);
                self.connect_session();
                Ok(json!({"accepted": true, "queued": true}))
            }
        }
    }

    pub(super) fn start_queued_prompt(&mut self) {
        if let Some(session) = self.state.session.clone()
            && let Some(text) = self.state.queued_prompt.take()
        {
            self.start_turn(session, text);
        }
    }

    pub(super) fn start_turn(&mut self, session: Arc<AcpSession>, text: String) {
        self.state.busy = true;
        self.state.dirty(Panel::Chat);
        let inbound = self.inbound.clone();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            let res = session
                .prompt(&text)
                .await
                .map_err(|e| redact_secrets(&format!("{e:#}")));
            let _ = inbound.send(Inbound::event(Event::PromptDone(res))).await;
        }));
    }

    /// Pushes the UI's permission mode into the session. It runs before the next message is
    /// handled, so a switch (also one made while connecting) precedes any later prompt.
    pub(super) async fn apply_permission(&self) {
        if let Some(session) = &self.state.session {
            let mode = session.permission_mode();
            if *mode.read().await != self.state.permission {
                *mode.write().await = self.state.permission;
            }
        }
    }

    pub(super) async fn sync_session_info(&mut self) {
        let Some(session) = self.state.session.clone() else {
            return;
        };
        let models = session.models();
        let models = models.read().await;
        self.state.backend = session.backend().to_string();
        self.state.model = models.current_model.clone();
        self.state.reasoning = models.current_reasoning.clone();
        self.state.available_models = models.available.iter().map(|m| m.id.clone()).collect();
        self.state.usage = session.usage_stats().report_lines();
        self.state.dirty(Panel::Settings);
    }

    pub(super) fn switch_model(&mut self, model: String) -> Result<Value, RpcError> {
        if !self.state.available_models.contains(&model) {
            return Err(invalid_params(format!(
                "model `{model}` is not advertised; pick one listed in the settings panel"
            )));
        }
        let Some(session) = self.state.session.clone() else {
            return Err((
                ERR_INVALID_REQUEST,
                "session is not connected yet; retry shortly".into(),
            ));
        };
        let inbound = self.inbound.clone();
        tokio::spawn(async move {
            let res = session
                .set_model(&model)
                .await
                .map_err(|e| redact_secrets(&format!("{e:#}")));
            let _ = inbound
                .send(Inbound::event(Event::ModelSwitched(res)))
                .await;
        });
        Ok(json!({"accepted": true}))
    }

    pub(super) fn switch_mode(&mut self, raw: &str) -> Result<Value, RpcError> {
        let mode = PermissionMode::parse(raw)
            .ok_or_else(|| invalid_params("mode must be plan, auto-read, ask or auto-all"))?;
        if mode == PermissionMode::AutoAll && !self.cfg.allow_auto_all {
            return Err((
                ERR_DENIED,
                "auto-all is disabled; restart `ui` without --deny-auto-all to allow it".into(),
            ));
        }
        self.state.permission = mode;
        self.state.dirty(Panel::Settings);
        self.toast("info", format!("permission mode: {mode}"));
        Ok(json!({"mode": mode.to_string()}))
    }

    // ----- approvals --------------------------------------------------------

    pub(super) fn add_approval(&mut self, pending: PendingPermission, diff: DiffData) {
        if self.state.approvals.len() >= MAX_APPROVALS {
            let _ = pending.reply.send(PermissionDecision::Reject);
            self.toast("error", "approval queue full; request rejected");
            return;
        }
        let id = match random_hex_secure(16) {
            Ok(hex) => format!("ap_{hex}"),
            Err(err) => {
                let _ = pending.reply.send(PermissionDecision::Reject);
                self.toast(
                    "error",
                    redact_secrets(&format!("cannot create approval id: {err}")),
                );
                return;
            }
        };
        let tool_call_id = pending
            .input
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.state.log(format!(
            "approval {id} requested for session {UI_SESSION_ID} tool call `{tool_call_id}`"
        ));
        self.state.approvals.push(Approval {
            id,
            tool_call_id,
            title: pending.title.clone(),
            kind: pending.kind.clone(),
            diff,
            pending,
            expires: Instant::now() + self.cfg.approval_ttl,
        });
        self.state.dirty(Panel::Approvals);
        if self.state.initialized {
            self.send_open_diff(self.state.approvals.len() - 1);
        }
    }

    /// Removes a live approval; ids are one-shot.
    pub(super) fn take_approval(&mut self, id: &str) -> Result<Approval, RpcError> {
        self.expire_approvals();
        let pos = self
            .state
            .approvals
            .iter()
            .position(|a| a.id == id)
            .ok_or_else(|| {
                (
                    ERR_STALE_APPROVAL,
                    "unknown or expired approval_id; refresh the approvals panel".to_string(),
                )
            })?;
        self.state.dirty(Panel::Approvals);
        Ok(self.state.approvals.remove(pos))
    }

    pub(super) fn resolve_approval(
        &mut self,
        approval: Approval,
        decision: PermissionDecision,
        verb: &str,
    ) {
        let delivered = approval.pending.reply.send(decision).is_ok();
        self.state.log(format!(
            "approval {} `{}` (tool call `{}`): {verb}",
            approval.id, approval.title, approval.tool_call_id
        ));
        if !delivered {
            self.toast("warn", "the agent no longer waits for this approval");
        }
    }

    pub(super) fn reject_all_approvals(&mut self) {
        for a in std::mem::take(&mut self.state.approvals) {
            self.resolve_approval(a, PermissionDecision::Reject, "rejected");
        }
        self.state.dirty(Panel::Approvals);
    }

    pub(super) fn expire_approvals(&mut self) {
        let now = Instant::now();
        while let Some(pos) = self.state.approvals.iter().position(|a| a.expires <= now) {
            let a = self.state.approvals.remove(pos);
            self.state.dirty(Panel::Approvals);
            self.toast("warn", format!("approval for `{}` expired", a.title));
            self.resolve_approval(a, PermissionDecision::Reject, "expired");
        }
    }

    // ----- fleet ------------------------------------------------------------

    pub(super) fn refresh_workers(&mut self) {
        let Some(target) = self.cfg.fleet.clone() else {
            self.state.workers_error =
                Some("fleet disabled; set --fleet-server or MINI_HARNESS_SERVER".into());
            self.state.dirty(Panel::Workers);
            return;
        };
        if self.state.workers_loading {
            return;
        }
        self.state.workers_loading = true;
        let inbound = self.inbound.clone();
        tokio::spawn(async move {
            let res =
                match tokio::time::timeout(FLEET_TIMEOUT, fetch_fleet_list(&target, None)).await {
                    Ok(Ok(snap)) => Ok(snap),
                    Ok(Err(err)) => Err(redact_secrets(&format!("{err:#}"))),
                    Err(_) => Err("timed out".to_string()),
                };
            let _ = inbound.send(Inbound::event(Event::Workers(res))).await;
        });
    }

    pub(super) fn known_worker(&self, worker_id: &str) -> Result<(), RpcError> {
        validate_worker_id(worker_id).map_err(|e| invalid_params(e.to_string()))?;
        let known = self
            .state
            .workers
            .as_ref()
            .is_some_and(|s| s.workers.iter().any(|w| w.id == worker_id));
        if known {
            Ok(())
        } else {
            Err(invalid_params(format!(
                "worker `{worker_id}` is not in the inventory; refresh the workers panel"
            )))
        }
    }

    /// Authorization is enforced by the fleet server on every command the shell runs.
    pub(super) fn open_shell(&mut self, worker_id: &str) -> Result<Value, RpcError> {
        self.known_worker(worker_id)?;
        let Some(target) = &self.cfg.fleet else {
            return Err((ERR_DENIED, "fleet disabled; set --fleet-server".into()));
        };
        // The token is inherited through the environment, never placed on argv.
        let cmd = vec![
            self.cfg.harness_bin.clone(),
            "nvim-bridge".to_string(),
            "--shell".to_string(),
            worker_id.to_string(),
            "--fleet-server".to_string(),
            target.server.clone(),
        ];
        self.outbox.push_back(notification(
            "view/open_term",
            json!({"cmd": cmd, "cwd": null, "title": worker_id}),
        ));
        Ok(json!({"ok": true}))
    }

    pub(super) fn settings_path(&self) -> PathBuf {
        self.cfg
            .settings_path
            .clone()
            .unwrap_or_else(default_settings_path)
    }

    pub(super) fn refresh_settings(&mut self) {
        let inbound = self.inbound.clone();
        let path = self.settings_path();
        tokio::spawn(async move {
            let (data, show_thoughts, lines) =
                tokio::task::spawn_blocking(move || load_settings_with_ui(&path))
                    .await
                    .unwrap_or_else(|_| (HarnessSettings::default(), None, Vec::new()));
            let _ = inbound
                .send(Inbound::event(Event::Settings {
                    data: Box::new(data),
                    show_thoughts,
                    lines,
                }))
                .await;
        });
    }

    // ----- background events ------------------------------------------------

    pub(super) fn handle_event(&mut self, event: Event) {
        match event {
            Event::SessionReady(session) => {
                self.state.connecting = false;
                self.state.session = Some(session.clone());
                self.toast("info", format!("connected to {}", session.agent_name()));
            }
            Event::SessionFailed(err) => {
                self.state.connecting = false;
                self.state.queued_prompt = None;
                let msg = redact_secrets(&format!(
                    "agent connection failed: {err} (send a prompt to retry)"
                ));
                self.state.push_chat(ChatKind::Error, "", &msg, "");
                self.toast("error", msg);
            }
            Event::Harness(ev) => self.handle_harness_event(ev),
            Event::Permission { pending, diff } => self.add_approval(pending, diff),
            Event::PromptDone(res) => {
                self.state.busy = false;
                self.state.dirty(Panel::Chat);
                match res {
                    Ok(reason) if reason != "end_turn" => {
                        self.state.push_chat(
                            ChatKind::Info,
                            "",
                            &format!("[stopped: {reason}]"),
                            "",
                        );
                    }
                    Ok(_) => {}
                    Err(err) => {
                        self.state.push_chat(ChatKind::Error, "", &err, "");
                        self.toast("error", err);
                    }
                }
            }
            Event::ModelSwitched(Ok(model)) => self.toast("info", format!("model: {model}")),
            Event::ModelSwitched(Err(err)) => {
                self.toast(
                    "error",
                    redact_secrets(&format!("model switch failed: {err}")),
                );
            }
            Event::Workers(res) => {
                self.state.workers_loading = false;
                self.state.dirty(Panel::Workers);
                match res {
                    Ok(snap) => {
                        self.state.workers = Some(snap);
                        self.state.workers_error = None;
                    }
                    Err(err) => {
                        let msg = redact_secrets(&format!(
                            "fleet unavailable: {err} (check --fleet-server and MINI_HARNESS_CTL_TOKEN)"
                        ));
                        self.state.log(&msg);
                        self.state.workers = None;
                        self.state.workers_error = Some(msg.replace('\n', " "));
                    }
                }
            }
            Event::Settings {
                data,
                show_thoughts,
                lines,
            } => {
                crate::tools::shell::set_rtk_enabled(data.rtk_condense);
                self.state.settings_data = *data;
                self.state.settings_thoughts = show_thoughts;
                self.state.settings = lines;
                self.state.dirty(Panel::Settings);
                if self.state.native {
                    let active = self.state.active_tab.clone();
                    self.emit_tab_status(&active);
                }
            }
            Event::AdminWorkers(res) => {
                self.state.admin_workers_loading = false;
                match res {
                    Ok(workers) => {
                        let summary: Vec<Value> = workers
                            .iter()
                            .map(|w| {
                                json!({
                                    "id": w.id,
                                    "status": if !w.approved { "pending" } else if w.draining { "draining" } else { w.status.as_str() },
                                    "online": w.online,
                                    "approved": w.approved,
                                    "draining": w.draining,
                                    "tags": w.tags,
                                    "load": w.active_tasks,
                                    "active_tasks": w.active_tasks,
                                    "hostname": w.hostname,
                                })
                            })
                            .collect();
                        self.state.admin_workers = Some(workers);
                        self.state.admin_workers_error = None;
                        if self.state.native {
                            self.push_panel("workers");
                            let active = self.state.active_tab.clone();
                            self.notify_ui(
                                "status/update",
                                json!({"tab": active, "workers": summary}),
                            );
                        } else {
                            self.state.dirty(Panel::Workers);
                        }
                    }
                    Err(err) => {
                        self.state.admin_workers_error = Some(err.replace('\n', " "));
                        self.state.log(format!("admin workers error: {err}"));
                        if self.state.native {
                            self.push_panel("workers");
                        } else {
                            self.state.dirty(Panel::Workers);
                        }
                    }
                }
            }
            Event::AdminApprovals(res) => {
                match res {
                    Ok(approvals) => {
                        self.state.admin_approvals = approvals;
                        self.state.admin_approvals_error = None;
                    }
                    Err(err) => {
                        self.state.admin_approvals_error = Some(err.replace('\n', " "));
                    }
                }
                if self.state.native {
                    self.push_panel("approvals");
                } else {
                    self.state.dirty(Panel::Approvals);
                }
            }
            Event::AdminRecordings(res) => {
                match res {
                    Ok(recs) => {
                        self.state.admin_recordings = recs;
                        self.state.admin_recordings_error = None;
                    }
                    Err(err) => {
                        self.state.admin_recordings_error = Some(err.replace('\n', " "));
                    }
                }
                if self.state.native {
                    self.push_panel("recordings");
                }
            }
            Event::AdminTokens(res) => {
                match res {
                    Ok(tokens) => {
                        self.state.admin_tokens = tokens;
                        self.state.admin_tokens_error = None;
                    }
                    Err(err) => {
                        self.state.admin_tokens_error = Some(err.replace('\n', " "));
                    }
                }
                if self.state.native {
                    self.push_panel("tokens");
                }
            }
            Event::AdminConnections(res) => {
                match res {
                    Ok(conns) => {
                        self.state.admin_connections = conns;
                        self.state.admin_connections_error = None;
                    }
                    Err(err) => {
                        self.state.admin_connections_error = Some(err.replace('\n', " "));
                    }
                }
                if self.state.native {
                    self.push_panel("connections");
                }
            }
            Event::AdminAudit(res) => {
                match res {
                    Ok(records) => {
                        self.state.admin_audit = records;
                        self.state.admin_audit_error = None;
                    }
                    Err(err) => {
                        self.state.admin_audit_error = Some(err.replace('\n', " "));
                    }
                }
                if self.state.native {
                    self.push_panel("audit");
                }
            }
            Event::AdminAccounts(res) => {
                self.state.admin_accounts_loading = false;
                match res {
                    Ok(rows) => {
                        let (summary, level) = compute_quota_summary(&rows);
                        self.state.admin_accounts = rows;
                        self.state.admin_accounts_error = None;
                        self.state.quota_summary = summary;
                        self.state.quota_level = level;
                    }
                    Err(err) => {
                        // Keep the last good digest; only the panel shows the error.
                        self.state.admin_accounts_error = Some(err.replace('\n', " "));
                    }
                }
                if self.state.native {
                    self.push_panel("accounts");
                    let active = self.state.active_tab.clone();
                    self.emit_tab_status(&active);
                }
            }
            Event::AdminPairings(res) => {
                match res {
                    Ok(rows) => {
                        self.state.admin_pairings = rows;
                        self.state.admin_pairings_error = None;
                    }
                    Err(err) => {
                        self.state.admin_pairings_error = Some(err.replace('\n', " "));
                    }
                }
                if self.state.native {
                    self.push_panel("pairings");
                }
            }
            Event::AdminMainConfig(res) => {
                match res {
                    Ok(cfg) => {
                        self.state.admin_main_config = Some(cfg);
                        self.state.admin_main_config_error = None;
                    }
                    Err(err) => {
                        self.state.admin_main_config_error = Some(err.replace('\n', " "));
                    }
                }
                if self.state.native {
                    self.push_panel("main_config");
                }
            }
            Event::AdminSchedules(res) => {
                match res {
                    Ok(rows) => {
                        self.state.admin_schedules = rows;
                        self.state.admin_schedules_error = None;
                    }
                    Err(err) => {
                        self.state.admin_schedules_error = Some(err.replace('\n', " "));
                    }
                }
                if self.state.native {
                    self.push_panel("schedules");
                }
            }
            Event::AdminActionDone {
                tab,
                label,
                refresh_panel,
                result,
                token_created,
            } => {
                match result {
                    Ok(msg) => {
                        self.tab_notice(&tab, NoticeLevel::Info, format!("{label}: {msg}"));
                        if let Some((id, name, role, secret)) = token_created {
                            // Never log plaintext token; deliver once to Lua's ephemeral float.
                            self.notify_ui(
                                "admin/token_created",
                                json!({
                                    "tab": tab,
                                    "id": id,
                                    "name": name,
                                    "role": role,
                                    "secret": secret,
                                }),
                            );
                        }
                        if let Some(panel) = refresh_panel {
                            self.refresh_admin_panel(panel);
                        }
                    }
                    Err(err) => {
                        self.tab_notice(
                            &tab,
                            NoticeLevel::Error,
                            redact_secrets(&format!("{label} failed: {err}")),
                        );
                    }
                }
            }
            Event::ProvisionClaimed { tab, id, result } => match result {
                Ok(claim) => self.notify_ui(
                    "admin/provision_claimed",
                    json!({
                        "tab": tab,
                        "id": id,
                        "command": claim.command,
                        "expires_at": claim.expires_at,
                    }),
                ),
                Err(err) => self.tab_notice(
                    &tab,
                    NoticeLevel::Error,
                    redact_secrets(&format!("provision {id} claim failed: {err}")),
                ),
            },
            Event::AdminRecordingFetched { tab, id, result } => match result {
                Ok(bytes) => match self.write_cached_cast(&id, &bytes) {
                    Ok(path) => {
                        if let Err((_, msg)) = self.cast_open(&json!({
                            "path": path.to_string_lossy(),
                            "tab": tab,
                        })) {
                            self.tab_notice(&tab, NoticeLevel::Error, msg);
                        }
                    }
                    Err(err) => {
                        self.tab_notice(
                            &tab,
                            NoticeLevel::Error,
                            redact_secrets(&format!("failed to cache recording `{id}`: {err:#}")),
                        );
                    }
                },
                Err(err) => {
                    self.tab_notice(
                        &tab,
                        NoticeLevel::Error,
                        redact_secrets(&format!("failed to fetch recording `{id}`: {err}")),
                    );
                }
            },
            Event::Tab { tab, event } => self.handle_tab_event(&tab, event),
            Event::AccountsUsage { request, accounts } => {
                if let Some(id) = request {
                    self.outbox
                        .push_back(json!({"jsonrpc": "2.0", "id": id, "result": accounts}));
                }
            }
        }
    }

    pub(super) fn handle_harness_event(&mut self, ev: HarnessEvent) {
        match ev {
            HarnessEvent::AgentChunk(c) => self.state.append_stream(ChatKind::Assistant, &c),
            HarnessEvent::ThoughtChunk(c) => {
                if self
                    .cfg
                    .session
                    .as_ref()
                    .is_some_and(|s| s.config.show_thoughts)
                {
                    self.state.append_stream(ChatKind::Thought, &c);
                }
            }
            HarnessEvent::ToolCall { id, title, status } => {
                self.state.push_chat(ChatKind::Tool, &id, &title, &status);
            }
            HarnessEvent::ToolUpdate {
                id, title, status, ..
            } => self.state.update_tool(&id, title, status),
            HarnessEvent::BlockedBuiltinTool { title } => {
                self.state.log(format!("blocked built-in tool: {title}"));
            }
            HarnessEvent::HarnessToolExecuted {
                name,
                summary,
                is_error,
            } => {
                let mark = if is_error { "err" } else { "ok" };
                self.state.log(format!("[{mark}] {name}: {summary}"));
            }
            // The event pump turns these into `Event::Permission`.
            HarnessEvent::PermissionPrompt(pending) => {
                let diff = DiffData {
                    path: pending.title.clone(),
                    new: pending.summary.clone(),
                    ..DiffData::default()
                };
                self.add_approval(pending, diff);
            }
            HarnessEvent::Status(s) => self.state.log(s),
            HarnessEvent::Error(e) => self.toast("error", e),
        }
    }

    // ----- main loop --------------------------------------------------------

    pub(super) fn flush_panels(&mut self) {
        if !self.state.initialized {
            return;
        }
        if self.state.native {
            for panel in [Panel::Workers, Panel::Approvals, Panel::Settings] {
                if self.outbox.len() < OUTBOX_PATCH_LIMIT
                    && let Some(state) = self.state.panels.get_mut(&panel)
                    && std::mem::take(&mut state.dirty)
                {
                    self.push_panel(panel.name());
                }
            }
            return;
        }
        for panel in Panel::ALL {
            // While the writer is behind, panels stay dirty and coalesce.
            if self.outbox.len() >= OUTBOX_PATCH_LIMIT {
                break;
            }
            if self.state.panels.get(&panel).is_some_and(|p| p.dirty)
                && let Some(patch) = self.state.patch(panel)
            {
                self.outbox.push_back(patch);
            }
        }
    }

    pub(super) async fn run(
        mut self,
        mut rx: mpsc::Receiver<Inbound>,
        out: mpsc::Sender<Value>,
    ) -> ExitReason {
        if self.cfg.fleet.is_some() {
            self.refresh_workers();
        }
        self.refresh_settings();

        let mut flush = tokio::time::interval(FLUSH_INTERVAL);
        flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut fleet_tick = tokio::time::interval(FLEET_REFRESH_INTERVAL);
        fleet_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // First quota poll happens at init; afterwards every 120 s, admin connected only.
        let mut quota_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + QUOTA_POLL_INTERVAL,
            QUOTA_POLL_INTERVAL,
        );
        quota_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut cast_tick = tokio::time::interval(CAST_TICK_INTERVAL);
        cast_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let reason = loop {
            tokio::select! {
                permit = out.reserve(), if !self.outbox.is_empty() => {
                    let Ok(permit) = permit else { break ExitReason::WriterClosed };
                    if let Some(msg) = self.outbox.pop_front() {
                        permit.send(msg);
                    }
                }
                () = out.closed() => break ExitReason::WriterClosed,
                msg = rx.recv() => match msg {
                    None | Some(Inbound::Eof) => break ExitReason::Eof,
                    Some(msg) => {
                        let session_event = matches!(
                            &msg,
                            Inbound::Event(e) if matches!(
                                **e,
                                Event::SessionReady(_) | Event::PromptDone(_) | Event::ModelSwitched(_)
                            )
                        );
                        self.handle(msg);
                        self.apply_permission().await;
                        self.apply_tab_permissions().await;
                        self.start_queued_prompt();
                        if session_event {
                            self.sync_session_info().await;
                        }
                    }
                },
                _ = flush.tick() => {
                    self.expire_approvals();
                    self.expire_tab_approvals();
                    self.flush_panels();
                    self.flush_logs();
                }
                () = next_log(&mut self.logs) => {}
                Some(msg) = self.shell_rx.recv(), if self.outbox.len() < OUTBOX_PATCH_LIMIT => {
                    self.handle_shell(msg);
                }
                _ = cast_tick.tick(), if self.outbox.len() < OUTBOX_PATCH_LIMIT
                    && self.state.casts.values().any(|c| c.player.is_playing()) =>
                {
                    self.tick_casts(Instant::now());
                }
                _ = quota_tick.tick(), if self.cfg.admin.is_some() && self.state.initialized => {
                    self.refresh_admin_accounts(false);
                }
                _ = fleet_tick.tick() => {
                    // Only poll a fleet server that has answered before.
                    if self.state.workers.is_some() {
                        self.refresh_workers();
                    }
                    if self.state.admin_workers.is_some() {
                        self.refresh_admin_workers();
                    }
                }
            }
        };

        self.shutdown().await;
        if reason == ExitReason::Eof {
            while let Some(msg) = self.outbox.pop_front() {
                if tokio::time::timeout(SHUTDOWN_TIMEOUT, out.send(msg))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
        reason
    }

    pub(super) async fn shutdown(&mut self) {
        self.reject_all_approvals();
        self.state.casts.clear();
        self.state.shells.clear();
        self.shutdown_tabs().await;
        if let Some(session) = &self.state.session
            && self.state.busy
        {
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, session.cancel()).await;
        }
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
        if let Some(session) = self.state.session.take()
            && let Some(mut session) = Arc::into_inner(session)
        {
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, session.shutdown()).await;
        }
    }
}

pub(super) fn parse_action(mut params: Value) -> Result<UiAction, RpcError> {
    if let Some(obj) = params.as_object_mut() {
        obj.entry("args").or_insert_with(|| json!({}));
    }
    serde_json::from_value(params).map_err(|e| invalid_params(format!("bad ui/action params: {e}")))
}

pub(super) fn approve_decision(
    pending: &PendingPermission,
    scope: ApproveScope,
) -> PermissionDecision {
    let find = |kind: &str| {
        pending
            .options
            .iter()
            .find(|o| o.kind == kind)
            .map(|o| o.option_id.clone())
    };
    let once = find("allow_once");
    match scope {
        ApproveScope::Once => once.map_or(
            // Never widen a one-time approval into a standing grant.
            PermissionDecision::Reject,
            PermissionDecision::SelectOption,
        ),
        ApproveScope::Session => find("allow_always")
            .or(once)
            .map_or(PermissionDecision::Reject, PermissionDecision::AllowAlways),
    }
}
