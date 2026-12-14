use super::*;

impl UiActor {
    pub(super) fn notify_ui(&mut self, method: &str, params: Value) {
        if self.state.initialized {
            self.outbox.push_back(notification(method, params));
        }
    }

    pub(super) fn tab_notice(&mut self, tab: &str, level: NoticeLevel, text: impl Into<String>) {
        let text = text.into();
        self.notify_ui(
            "notify",
            json!({"tab": tab, "level": level, "message": text}),
        );
    }

    /// Appends transcript operations, merging into a patch that has not been written yet.
    pub(super) fn push_patch(&mut self, tab: &str, ops: &mut Vec<Value>) {
        let Some(state) = self.state.tabs.get_mut(tab) else {
            return;
        };
        if ops.is_empty() || !self.state.initialized {
            ops.clear();
            return;
        }
        state.rev += 1;
        if let Some(last) = self.outbox.back_mut()
            && last["method"] == "view/patch"
            && last["params"]["tab"] == tab
            && let Some(queued) = last["params"]["ops"].as_array_mut()
        {
            queued.append(ops);
            last["params"]["rev"] = json!(state.rev);
            return;
        }
        let params = json!({"tab": tab, "rev": state.rev, "ops": std::mem::take(ops)});
        self.outbox.push_back(notification("view/patch", params));
    }

    pub(super) fn emit_tab_status(&mut self, id: &str) {
        if let Some(tab) = self.state.tabs.get(id) {
            let status = with_quota(
                tab.status_json_with_settings(&self.state.settings_data),
                &self.state.quota_summary,
                self.state.quota_level,
            );
            let params = json!({"tab": id, "status": status});
            self.notify_ui("status/update", params);
        }
    }

    /// Emits status when the effective queue length changed (e.g. inbox auto-drain).
    pub(super) fn sync_queue_status(&mut self, id: &str) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let len = tab.effective_queue_len();
        if tab.last_queue_len == len {
            return;
        }
        tab.last_queue_len = len;
        self.emit_tab_status(id);
    }

    /// Forces a status update with the latest queue snapshot.
    pub(super) fn emit_queue_status(&mut self, id: &str) {
        if let Some(tab) = self.state.tabs.get_mut(id) {
            tab.last_queue_len = tab.effective_queue_len();
        }
        self.emit_tab_status(id);
    }

    /// Sends a tab's status, catalog and pending approvals.
    pub(super) fn announce_tab(&mut self, id: &str) {
        let Some(tab) = self.state.tabs.get(id) else {
            return;
        };
        let status = json!({"tab": id, "status": with_quota(
            tab.status_json_with_settings(&self.state.settings_data),
            &self.state.quota_summary,
            self.state.quota_level,
        )});
        let catalog = catalog_json(id, tab.core.catalog());
        let approvals: Vec<Value> = tab
            .approvals
            .values()
            .map(|a| approval_json(id, a))
            .collect();
        self.notify_ui("status/update", status);
        self.notify_ui("catalog/update", catalog);
        for approval in approvals {
            self.notify_ui("approval/requested", approval);
        }
        self.resend_design_asks(id);
    }

    pub(super) fn feed(&mut self, id: &str, input: CoreInput) {
        if let Some(tab) = self.state.tabs.get_mut(id) {
            let effects = tab.core.handle(input);
            self.run_effects(id, effects);
        }
    }

    /// Pushes changed session facts through the core.
    pub(super) fn sync_tab(&mut self, id: &str) {
        let Some(tab) = self.state.tabs.get(id) else {
            return;
        };
        let (status, catalog) = (tab.status_input(), tab.catalog_input());
        self.feed(id, CoreInput::Cmd(ReplCommand::UpdateCatalog(catalog)));
        self.feed(id, CoreInput::Cmd(ReplCommand::SetStatus(status)));
        self.state.dirty(Panel::Settings);
    }

    /// Carries out effects in order; inputs they produce are handled after the batch.
    pub(super) fn run_effects(&mut self, id: &str, effects: Vec<Effect>) {
        let mut queue: VecDeque<Effect> = effects.into();
        let mut ops = Vec::new();
        while let Some(effect) = queue.pop_front() {
            if let Effect::Emit(ReplEvent::Transcript(op)) = effect {
                let active_model = if let Some(tab) = self.state.tabs.get_mut(id) {
                    if op == TranscriptOp::Clear {
                        tab.local_blocks.clear();
                    }
                    record_event(tab, &ReplEvent::Transcript(op.clone()));
                    tab.active_model().map(str::to_string)
                } else {
                    None
                };
                ops.push(wire_op(op, active_model.as_deref()));
                continue;
            }
            self.push_patch(id, &mut ops);
            let follow_up = match effect {
                Effect::Emit(event) => {
                    self.emit(id, event);
                    None
                }
                Effect::SendPrompt(text) => self.send_tab_prompt(id, text),
                Effect::CancelTurn => self.cancel_tab_turn(id),
                Effect::ReplyApproval {
                    id: approval,
                    decision,
                } => {
                    self.reply_approval(id, approval, &decision);
                    None
                }
                Effect::RunSlash { name, args } => {
                    self.run_slash(id, &name, &args);
                    None
                }
                Effect::StartTimer { token, after_ms } => {
                    let inbound = self.inbound.clone();
                    let tab = id.to_string();
                    self.tasks.retain(|t| !t.is_finished());
                    self.tasks.push(tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(after_ms)).await;
                        let event = Event::Tab {
                            tab,
                            event: TabEvent::Timer(token),
                        };
                        let _ = inbound.send(Inbound::event(event)).await;
                    }));
                    None
                }
                // The agent session records its own turns; the UI keeps the input history.
                Effect::PersistHistory(_) => None,
            };
            if let Some(event) = follow_up
                && let Some(tab) = self.state.tabs.get_mut(id)
            {
                queue.extend(tab.core.handle(CoreInput::Session(event)));
            }
        }
        self.push_patch(id, &mut ops);
    }

    pub(super) fn emit(&mut self, id: &str, event: ReplEvent) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        if !matches!(event, ReplEvent::Transcript(_)) {
            record_event(tab, &event);
        }
        match event {
            // Batched by `run_effects`.
            ReplEvent::Transcript(_) => {}
            ReplEvent::Notice { level, text } => self.tab_notice(id, level, text),
            ReplEvent::Status(status) => {
                tab.status = status;
                let status_val = tab.status_json_with_settings(&self.state.settings_data);
                let params = json!({"tab": id, "status": status_val});
                self.notify_ui("status/update", params);
            }
            ReplEvent::Catalog(catalog) => {
                self.notify_ui("catalog/update", catalog_json(id, &catalog));
            }
            ReplEvent::HistoryAppend(entry) => {
                if tab.history.len() >= MAX_TAB_HISTORY {
                    tab.history.remove(0);
                }
                tab.history.push(entry.clone());
                self.notify_ui("history/append", json!({"tab": id, "entry": entry}));
            }
            ReplEvent::ApprovalRequested(view) => {
                if let Some(approval) = tab.approvals.get(&view.id) {
                    let params = approval_json(id, approval);
                    self.notify_ui("approval/requested", params);
                }
            }
            ReplEvent::ApprovalResolved { id: approval } => {
                self.state.dirty(Panel::Approvals);
                let wire = approval_wire_id(id, approval);
                self.notify_ui("approval/resolved", json!({"tab": id, "approval_id": wire}));
            }
            ReplEvent::Intent(intent) => self.emit_intent(id, intent),
        }
    }

    /// The Neovim runtime treats every `ui/intent` as a picker, so only pickers use it.
    pub(super) fn emit_intent(&mut self, id: &str, intent: UiIntent) {
        match intent {
            UiIntent::OpenPicker {
                pick_id,
                command,
                items,
            } => {
                let mut model_meta: Option<(
                    String,
                    Option<String>,
                    Option<String>,
                    Vec<String>,
                    Vec<String>,
                )> = None;
                if let Some(tab) = self.state.tabs.get_mut(id) {
                    tab.pick = Some(pick_id);
                    if command == "model" {
                        let reasoning_levels = if tab.info.reasoning_levels.is_empty() {
                            vec![
                                "default".to_string(),
                                "low".to_string(),
                                "medium".to_string(),
                                "high".to_string(),
                            ]
                        } else {
                            tab.info.reasoning_levels.clone()
                        };
                        model_meta = Some((
                            tab.info.backend.clone(),
                            tab.info.model.clone(),
                            tab.info.reasoning.clone(),
                            reasoning_levels,
                            tab.info.models.clone(),
                        ));
                    }
                }
                let groups = if model_meta.is_some() {
                    self.picker_groups(id)
                } else {
                    Vec::new()
                };
                let picker_items: Vec<Value> = if let Some((
                    ref tab_backend,
                    _,
                    _,
                    ref tab_reasoning,
                    ref tab_models,
                )) = model_meta
                {
                    let mut grouped = Vec::new();
                    for preset in [
                        BackendPreset::Agy,
                        BackendPreset::Claude,
                        BackendPreset::OpenCode,
                        BackendPreset::Codex,
                    ] {
                        let Some(p) = crate::backends::provider_for(preset) else {
                            continue;
                        };
                        let mut header = json!({
                            "header": true,
                            "label": p.display_name(),
                            "backend": p.id(),
                        });
                        if let Some(group) = groups.iter().find(|g| g.backend == p.id()) {
                            header["focusable"] = json!(group.focusable);
                            header["selected_account"] = json!(group.selected_account);
                            header["auto_target"] = json!(group.auto_target);
                            header["accounts"] = json!(group.accounts);
                        }
                        grouped.push(header);
                        if p.id() == tab_backend && !tab_models.is_empty() {
                            for model_id in tab_models {
                                let desc = items
                                    .iter()
                                    .find(|i| i.id == *model_id && !i.description.is_empty())
                                    .map(|i| i.description.as_str())
                                    .or_else(|| {
                                        p.default_models()
                                            .iter()
                                            .find(|m| m.id == model_id)
                                            .map(|m| m.description)
                                    })
                                    .unwrap_or("");
                                grouped.push(json!({
                                    "id": model_id,
                                    "value": model_id,
                                    "label": model_id,
                                    "description": desc,
                                    "backend": p.id(),
                                    "reasoning_levels": tab_reasoning,
                                }));
                            }
                        } else {
                            let default_levels = p.default_reasoning_levels();
                            if p.id() == "opencode"
                                && !p
                                    .default_models()
                                    .iter()
                                    .any(|m| m.id == "deepseek/deepseek-flash")
                            {
                                grouped.push(json!({
                                    "id": "deepseek/deepseek-flash",
                                    "value": "deepseek/deepseek-flash",
                                    "label": "deepseek/deepseek-flash",
                                    "description": "Fast DeepSeek Flash model",
                                    "backend": p.id(),
                                    "reasoning_levels": default_levels,
                                }));
                            }
                            for m in p.default_models() {
                                let levels = if m.reasoning_levels.is_empty() {
                                    default_levels
                                } else {
                                    m.reasoning_levels
                                };
                                grouped.push(json!({
                                    "id": m.id,
                                    "value": m.id,
                                    "label": m.id,
                                    "description": m.description,
                                    "backend": p.id(),
                                    "reasoning_levels": levels,
                                }));
                            }
                        }
                    }
                    grouped
                } else {
                    items
                        .iter()
                        .map(|i| json!({"id": i.id, "value": i.id, "label": i.id, "description": i.description}))
                        .collect()
                };
                let mut payload = json!({
                    "tab": id,
                    "intent": "open_picker",
                    "pick_id": pick_id,
                    "picker_id": pick_id,
                    "kind": command,
                    "command": command,
                    "title": command,
                    "items": picker_items,
                });
                if let Some((backend, current, current_reasoning, reasoning_levels, _)) = model_meta
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert("groups".into(), json!(groups));
                    obj.insert("backend".into(), json!(backend));
                    obj.insert("current".into(), json!(current));
                    obj.insert("current_reasoning".into(), json!(current_reasoning));
                    obj.insert("reasoning_levels".into(), json!(reasoning_levels));
                }
                self.notify_ui("ui/intent", payload);
            }
            UiIntent::Dismiss => {
                if let Some(pick) = self.state.tabs.get_mut(id).and_then(|t| t.pick.take()) {
                    self.notify_ui("ui/dismiss", json!({"tab": id, "picker_id": pick}));
                }
            }
            UiIntent::TogglePanel { panel } => self.push_panel(&panel),
            UiIntent::OpenDebug { args } => self.slash_debug(id, &args),
            UiIntent::OpenShellTerm { command } => self.slash_shell(id, command.as_deref()),
            UiIntent::OpenReplay { target } => self.slash_replay(id, target.as_deref()),
            UiIntent::OpenFile { path } => self.slash_read(id, &path),
            UiIntent::OpenDiff { path } => self.slash_diff(id, &path),
        }
    }

    pub(super) fn switch_tab_backend(
        &mut self,
        id: &str,
        preset: BackendPreset,
        model: Option<String>,
        reasoning: Option<String>,
        notice: String,
    ) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let Some(spec) = tab.spec.as_mut() else {
            self.tab_notice(
                id,
                NoticeLevel::Warn,
                "no agent session; restart `ui` without --no-connect",
            );
            return;
        };
        if preset == BackendPreset::Custom
            && spec
                .config
                .custom_cmd
                .as_deref()
                .is_none_or(|c| c.trim().is_empty())
        {
            self.tab_notice(
                id,
                NoticeLevel::Error,
                "cannot switch to `custom` backend without --cmd",
            );
            return;
        }
        spec.config.backend = preset;
        if preset != BackendPreset::Custom {
            spec.config.custom_cmd = None;
        }
        spec.config.model = model.clone();
        spec.config.reasoning = reasoning.clone();
        spec.remote_backend_override = Some(preset);

        tracing::info!(
            target: "mh::bridge",
            tab = %id,
            backend = %preset,
            model = model.as_deref().unwrap_or("default"),
            reasoning = reasoning.as_deref().unwrap_or("default"),
            "switching backend"
        );

        drop(tab.lock.take());
        tab.connecting = false;
        tab.done_tx = None;
        tab.generation += 1;
        tab.compacting = false;
        tab.pending_queue.clear();
        tab.inbox.clear();
        if let Some(spec) = tab.spec.as_mut() {
            spec.config.resume_session = None;
        }
        match tab.session.take() {
            Some(session) => {
                let busy = tab.status.busy;
                let tasks = std::mem::take(&mut tab.tasks);
                self.tasks
                    .push(tokio::spawn(close_session(session, tasks, busy)));
            }
            None => {
                for task in tab.tasks.drain(..) {
                    task.abort();
                }
            }
        }
        tab.info = SessionInfo {
            backend: preset.to_string(),
            model,
            reasoning,
            ..SessionInfo::default()
        };
        self.sync_tab(id);
        self.emit_queue_status(id);
        self.tab_notice(id, NoticeLevel::Info, notice);
        self.connect_tab(id);
    }

    pub(super) fn run_slash(&mut self, id: &str, name: &str, args: &str) {
        let allow_auto_all = self.cfg.allow_auto_all;
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        match name {
            "shell" => self.slash_shell(id, Some(args)),
            "backend" => {
                if args.trim().is_empty() {
                    self.tab_notice(
                        id,
                        NoticeLevel::Error,
                        "usage: /backend <agy|claude|opencode|codex>",
                    );
                    return;
                }
                let (preset, model) = match crate::session::parse_backend_switch_args(args) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        self.tab_notice(id, NoticeLevel::Error, format!("{err:#}"));
                        return;
                    }
                };
                self.switch_tab_backend(
                    id,
                    preset,
                    model,
                    None,
                    format!("switching backend to {preset}..."),
                );
            }
            "mode" => match PermissionMode::parse(args) {
                Some(PermissionMode::AutoAll) if !allow_auto_all => self.tab_notice(
                    id,
                    NoticeLevel::Error,
                    "auto-all is disabled; restart `ui` without --deny-auto-all to allow it",
                ),
                Some(mode) => {
                    tab.permission = mode;
                    self.sync_tab(id);
                    self.tab_notice(id, NoticeLevel::Info, format!("permission mode: {mode}"));
                }
                None => self.tab_notice(
                    id,
                    NoticeLevel::Error,
                    "usage: /mode <plan|auto-read|ask|auto-all>",
                ),
            },
            "net" => self.slash_net(id, args),
            "model" => {
                let (target_backend, model, reasoning) =
                    match parse_model_slash_args_with_backend(args) {
                        Ok(parsed) => parsed,
                        Err(msg) => {
                            self.tab_notice(id, NoticeLevel::Error, msg);
                            return;
                        }
                    };
                if let Some(ref backend_name) = target_backend {
                    let Ok(preset) = parse_backend_name(backend_name) else {
                        self.tab_notice(
                            id,
                            NoticeLevel::Error,
                            format!("unknown backend: {backend_name}"),
                        );
                        return;
                    };
                    let current_preset = parse_backend_name(&tab.info.backend).ok();
                    let same_backend = current_preset == Some(preset)
                        || tab.info.backend.eq_ignore_ascii_case(backend_name);
                    if !same_backend {
                        self.switch_tab_backend(
                            id,
                            preset,
                            Some(model.clone()),
                            reasoning,
                            format!("switching to {preset} ({model})..."),
                        );
                        return;
                    }
                }
                match tab.session.clone() {
                    Some(session) if tab.info.models.contains(&model) => {
                        let inbound = self.inbound.clone();
                        let tab_id = id.to_string();
                        let current_model = tab.info.model.clone();
                        tab.tasks.push(tokio::spawn(async move {
                            if current_model.as_deref() != Some(model.as_str())
                                && let Err(err) = session.set_model(&model).await
                            {
                                let _ = inbound
                                    .send(Inbound::event(Event::Tab {
                                        tab: tab_id,
                                        event: TabEvent::Info(Err(format!(
                                            "model switch failed: {err:#}"
                                        ))),
                                    }))
                                    .await;
                                return;
                            }
                            if let Some(level) = reasoning {
                                let (has_reasoning_cfg, after_model_reasoning) = {
                                    let models = session.models();
                                    let guard = models.read().await;
                                    (
                                        guard.reasoning_config_id.is_some(),
                                        guard.current_reasoning.clone(),
                                    )
                                };
                                let skip_default =
                                    level.eq_ignore_ascii_case("default") && !has_reasoning_cfg;
                                if !skip_default
                                    && after_model_reasoning.as_deref() != Some(level.as_str())
                                    && let Err(err) = session.set_reasoning(&level).await
                                {
                                    let info = session_info(&session).await;
                                    let _ = inbound
                                        .send(Inbound::event(Event::Tab {
                                            tab: tab_id.clone(),
                                            event: TabEvent::Info(Ok(info)),
                                        }))
                                        .await;
                                    let _ = inbound
                                        .send(Inbound::event(Event::Tab {
                                            tab: tab_id,
                                            event: TabEvent::Info(Err(format!(
                                                "reasoning switch failed: {err:#}"
                                            ))),
                                        }))
                                        .await;
                                    return;
                                }
                            }
                            let info = session_info(&session).await;
                            let _ = inbound
                                .send(Inbound::event(Event::Tab {
                                    tab: tab_id,
                                    event: TabEvent::Info(Ok(info)),
                                }))
                                .await;
                        }));
                    }
                    Some(_) => self.tab_notice(
                        id,
                        NoticeLevel::Error,
                        "that model is not advertised; run /model to pick one",
                    ),
                    None => self.tab_notice(
                        id,
                        NoticeLevel::Warn,
                        "session is not connected yet; send a prompt first",
                    ),
                }
            }
            "status" | "stats" => {
                let net = tab
                    .spec
                    .as_ref()
                    .or(self.cfg.session.as_ref())
                    .map_or(NetPolicy::Off, |s| s.guard.scope().net_policy());
                let mut lines = vec![format!(
                    "backend {} · model {} · mode {} · net {}",
                    tab.info.backend,
                    tab.info.model.as_deref().unwrap_or("default"),
                    tab.permission,
                    net
                )];
                if name == "stats" {
                    lines.extend(tab.info.usage.iter().cloned());
                }
                self.tab_notice(id, NoticeLevel::Info, lines.join("\n"));
            }
            "thoughts" => {
                let next = !tab.show_thoughts;
                let arg = if next { "on" } else { "off" };
                self.slash_settings(id, &format!("thoughts {arg}"));
            }
            "workers" | "fleet" => {
                if self.cfg.admin.is_some() {
                    self.refresh_admin_workers();
                } else {
                    self.refresh_workers();
                }
                self.push_panel("workers");
            }
            "settings" => self.slash_settings(id, args),
            "exit" | "quit" => {
                self.notify_ui("ui/quit", json!({"tab": id}));
            }
            "ls" => self.slash_ls(id, args),
            "read" => self.slash_read(id, args),
            "primer" => self.slash_primer(id, args),
            "skills" => self.slash_skills(id, args),
            "role" => self.slash_role(id, args),
            "compact" => self.slash_compact(id, args),
            "subagent" => self.slash_subagent(id, args),
            "record" => self.slash_record(id, args),
            "history" => self.slash_history(id, args),
            "session" => self.slash_session(id, args),
            other => self.tab_notice(id, NoticeLevel::Error, format!("unknown command: /{other}")),
        }
    }
}
