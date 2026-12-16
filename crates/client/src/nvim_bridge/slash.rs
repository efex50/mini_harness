use super::*;

impl UiActor {
    /// Adds a finished block to a tab's transcript outside any agent turn.
    pub(super) fn push_block(&mut self, id: &str, kind: BlockKind, text: &str) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        if let Some(main) = tab.main.as_mut() {
            let ops = main.reducer.push_complete(kind, None, text);
            self.main_patch(id, ops);
            return;
        }
        let block_id = BlockId(LOCAL_ID_BASE + tab.next_local);
        tab.next_local += 1;
        let anchor = tab.core.snapshot().blocks.last().map(|b| b.id.0);
        let block = TranscriptBlock {
            id: block_id,
            kind,
            title: None,
            text: text.to_string(),
            status: Some(FinishStatus::Complete),
        };
        let ops = [
            TranscriptOp::Append {
                block: TranscriptBlock {
                    status: None,
                    ..block.clone()
                },
            },
            TranscriptOp::Finish {
                id: block_id,
                status: FinishStatus::Complete,
            },
        ];
        for op in &ops {
            record_event(tab, &ReplEvent::Transcript(op.clone()));
        }
        if tab.local_blocks.len() >= MAX_LOCAL_BLOCKS {
            tab.local_blocks.remove(0);
        }
        let active_model = tab.active_model().map(str::to_string);
        tab.local_blocks.push((anchor, block));
        let mut wire: Vec<Value> = ops
            .into_iter()
            .map(|op| wire_op(op, active_model.as_deref()))
            .collect();
        self.push_patch(id, &mut wire);
    }

    pub(super) fn history_store(&self) -> HistoryStore {
        self.cfg
            .history_dir
            .clone()
            .map_or_else(HistoryStore::default_store, HistoryStore::new)
    }

    /// The tab's workspace, or a notice saying how to get one.
    pub(super) fn require_workspace(&mut self, id: &str) -> Option<WorkspaceGuard> {
        let guard = self.workspace_guard(id).cloned();
        if guard.is_none() {
            self.tab_notice(
                id,
                NoticeLevel::Error,
                "no workspace; restart `ui` without --no-connect",
            );
        }
        guard
    }

    pub(super) fn show_result(
        &mut self,
        id: &str,
        label: &str,
        lang: &str,
        result: anyhow::Result<String>,
    ) {
        match result {
            Ok(text) => {
                let body = format!("{label}\n{}", fenced(lang, &text));
                self.push_block(id, BlockKind::System, &body);
            }
            Err(err) => self.tab_notice(id, NoticeLevel::Error, format!("{label}: {err:#}")),
        }
    }

    pub(super) fn slash_ls(&mut self, id: &str, args: &str) {
        let Some(guard) = self.require_workspace(id) else {
            return;
        };
        let path = (!args.trim().is_empty()).then(|| args.trim().to_string());
        let label = format!("/ls {}", path.as_deref().unwrap_or("."));
        let result = run_ls(
            &guard,
            LsArgs {
                path,
                ..Default::default()
            },
        );
        self.show_result(id, &label, "", result);
    }

    /// `/read <path> [offset] [limit]`.
    pub(super) fn slash_read(&mut self, id: &str, args: &str) {
        let mut words = args.split_whitespace();
        let Some(path) = words.next() else {
            self.tab_notice(
                id,
                NoticeLevel::Warn,
                "usage: /read <path> [offset] [limit]",
            );
            return;
        };
        let mut numbers = [None, None];
        for (slot, word) in numbers.iter_mut().zip(words) {
            let Ok(n) = word.parse::<usize>() else {
                self.tab_notice(
                    id,
                    NoticeLevel::Error,
                    format!("/read: not a number: {word}"),
                );
                return;
            };
            *slot = Some(n);
        }
        let Some(guard) = self.require_workspace(id) else {
            return;
        };
        let result = run_read(
            &guard,
            ReadArgs {
                path: path.to_string(),
                offset: numbers[0],
                limit: numbers[1],
                ..Default::default()
            },
        );
        // The numbered listing is not source code, so it gets no language.
        self.show_result(id, &format!("/read {path}"), "", result);
    }

    pub(super) fn slash_diff(&mut self, id: &str, path: &str) {
        let Some(guard) = self.require_workspace(id) else {
            return;
        };
        let resolved = match guard.resolve_existing(path) {
            Ok(resolved) => resolved,
            Err(err) => {
                self.tab_notice(id, NoticeLevel::Error, format!("/diff: {err:#}"));
                return;
            }
        };
        let label = format!("/diff {path}");
        let inbound = self.inbound.clone();
        let tab = id.to_string();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            // Repository configuration must not be able to run programs from here.
            let output = tokio::process::Command::new("git")
                .args(["-c", "core.fsmonitor=false", "-C"])
                .arg(guard.root())
                .args(["diff", "--no-color", "--no-ext-diff", "--no-textconv", "--"])
                .arg(resolved)
                .kill_on_drop(true)
                .output()
                .await;
            let result = match output {
                Ok(o) if o.status.success() && o.stdout.is_empty() => {
                    Ok("(no unstaged changes)".to_string())
                }
                Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
                Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                Err(err) => Err(format!("cannot run git: {err}")),
            };
            let event = TabEvent::Output {
                label,
                lang: "diff",
                result,
            };
            let _ = inbound
                .send(Inbound::event(Event::Tab { tab, event }))
                .await;
        }));
    }

    pub(super) fn slash_primer(&mut self, id: &str, args: &str) {
        let Some(guard) = self.require_workspace(id) else {
            return;
        };
        let result = harness_agent::primer::command(guard.root(), args);
        let label = format!("/primer {}", args.trim());
        self.show_result(id, label.trim_end(), "markdown", result);
    }

    pub(super) fn slash_skills(&mut self, id: &str, args: &str) {
        let Some(guard) = self.require_workspace(id) else {
            return;
        };
        let is_remote = self.state.tabs.get(id).and_then(TabState::server).is_some();
        let settings_path = self.settings_path();
        let trimmed = args.trim();
        let label = if trimmed.is_empty() {
            "/skills".to_string()
        } else {
            format!("/skills {trimmed}")
        };
        let result =
            crate::skills_cmd::run_skills_command(guard.root(), &settings_path, trimmed, is_remote);
        self.show_result(id, &label, "markdown", result);
    }

    pub(super) fn slash_net(&mut self, id: &str, args: &str) {
        let trimmed = args.trim();
        let Some(guard) = self.require_workspace(id) else {
            return;
        };
        let is_remote = self.state.tabs.get(id).and_then(TabState::server).is_some();
        if trimmed.is_empty() {
            let current = guard.scope().net_policy();
            let note = if is_remote {
                format!(
                    "net policy (local guard; remote server controls project EscapePolicy): {current}"
                )
            } else {
                format!("net policy: {current}")
            };
            self.tab_notice(id, NoticeLevel::Info, note);
            return;
        }
        if is_remote {
            self.tab_notice(
                id,
                NoticeLevel::Error,
                "remote session network policy is governed by the server EscapePolicy; use /projects net <id> <off|ask|on>",
            );
            return;
        }
        match trimmed.parse::<NetPolicy>() {
            Ok(policy) => {
                guard.scope().set_net_policy(policy);
                self.emit_tab_status(id);
                self.tab_notice(id, NoticeLevel::Info, format!("net policy: {policy}"));
            }
            Err(_) => {
                self.tab_notice(id, NoticeLevel::Error, "usage: /net [off|ask|on]");
            }
        }
    }

    pub(super) fn slash_role(&mut self, id: &str, args: &str) {
        let path = self.settings_path();
        let (mut settings, show_thoughts, _) = load_settings_with_ui(&path);
        if args.trim().is_empty() {
            let lines = if cfg!(test) {
                let loaded = crate::settings::load_role_candidates_from(None, &settings);
                crate::settings::format_roles_setting_with_loaded(&settings, &loaded)
            } else {
                format_roles_setting(&settings)
            };
            self.show_result(id, "/role", "", Ok(lines.join("\n")));
            return;
        }
        if crate::settings::is_role_candidate_list_subcommand(args) {
            let rc_path = if cfg!(test) {
                path.with_file_name(harness_core::paths::ROLE_CANDIDATES_FILE)
            } else {
                crate::settings::default_role_candidates_path()
            };
            match crate::settings::apply_role_candidates_file_command(&rc_path, &settings, args) {
                Ok((msg, true)) => {
                    self.apply_saved_settings(
                        id,
                        settings,
                        show_thoughts,
                        &format!("{msg} (saved to {})", rc_path.display()),
                    );
                }
                Ok((msg, false)) => self.show_result(id, "/role", args, Ok(msg)),
                Err(err) => self.tab_notice(id, NoticeLevel::Error, format!("{err:#}")),
            }
            return;
        }
        let applied = apply_role_command(&mut settings, args)
            .and_then(|msg| save_settings_with_ui(&path, &settings, show_thoughts).map(|()| msg));
        match applied {
            Ok(msg) => {
                self.apply_saved_settings(
                    id,
                    settings,
                    show_thoughts,
                    &format!("{msg} (saved to {})", path.display()),
                );
            }
            Err(err) => self.tab_notice(id, NoticeLevel::Error, format!("{err:#}")),
        }
    }

    pub(super) fn apply_saved_settings(
        &mut self,
        id: &str,
        settings: HarnessSettings,
        show_thoughts: Option<bool>,
        summary: &str,
    ) {
        crate::tools::shell::set_rtk_enabled(settings.rtk_condense);
        self.state.settings = format_settings_lines(&settings, show_thoughts);
        self.state.settings_data = settings;
        self.state.settings_thoughts = show_thoughts;
        if let Some(thoughts) = show_thoughts {
            for tab in self.state.tabs.values_mut() {
                tab.show_thoughts = thoughts;
            }
            if let Some(spec) = self.cfg.session.as_mut() {
                spec.config.show_thoughts = thoughts;
            }
        }
        self.state.dirty(Panel::Settings);
        self.emit_tab_status(id);
        self.push_panel("settings");
        self.push_block(id, BlockKind::System, summary);
        self.tab_notice(id, NoticeLevel::Info, summary.to_string());
    }

    pub(super) fn slash_settings(&mut self, id: &str, args: &str) {
        let trimmed = args.trim();
        let path = self.settings_path();
        let (mut settings, mut show_thoughts, lines) = load_settings_with_ui(&path);
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("show") {
            self.state.settings_data = settings;
            self.state.settings_thoughts = show_thoughts;
            self.state.settings = lines;
            self.state.dirty(Panel::Settings);
            self.emit_tab_status(id);
            self.push_panel("settings");
            return;
        }

        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let subcmd = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("").trim();

        let parse_toggle = |raw: &str| -> Result<bool, String> {
            match raw.trim().to_ascii_lowercase().as_str() {
                "on" | "true" | "yes" | "1" => Ok(true),
                "off" | "false" | "no" | "0" => Ok(false),
                other => Err(format!("expected on|off, got `{other}`")),
            }
        };

        let result: anyhow::Result<String> = if subcmd.eq_ignore_ascii_case("rtk") {
            match parse_toggle(rest) {
                Ok(enabled) => {
                    settings.rtk_condense = enabled;
                    Ok(format!("rtk_condense = {enabled}"))
                }
                Err(_) => Err(anyhow::anyhow!("Usage: /settings rtk on|off")),
            }
        } else if subcmd.eq_ignore_ascii_case("thoughts") {
            match parse_toggle(rest) {
                Ok(enabled) => {
                    show_thoughts = Some(enabled);
                    Ok(format!("show_thoughts = {enabled}"))
                }
                Err(_) => Err(anyhow::anyhow!("Usage: /settings thoughts on|off")),
            }
        } else if subcmd.eq_ignore_ascii_case("compact") {
            apply_compact_setting(&mut settings, rest)
        } else if subcmd.eq_ignore_ascii_case("compact-model") {
            if rest.is_empty() {
                Err(anyhow::anyhow!(
                    "Usage: /settings compact-model <backend/model|model|default>"
                ))
            } else {
                let (backend, model) = parse_model_spec(rest);
                settings.compact_backend = backend;
                settings.compact_model = model;
                Ok(format!(
                    "compact_model = {}",
                    format_compact_model_setting(&settings)
                ))
            }
        } else if subcmd.eq_ignore_ascii_case("compact-reasoning") {
            if rest.is_empty() {
                Err(anyhow::anyhow!(
                    "Usage: /settings compact-reasoning <level|default>"
                ))
            } else {
                settings.compact_reasoning = if matches!(
                    rest.to_ascii_lowercase().as_str(),
                    "default" | "none" | "clear" | "reset"
                ) {
                    None
                } else {
                    Some(rest.to_string())
                };
                Ok(format!(
                    "compact_reasoning = {}",
                    settings.compact_reasoning.as_deref().unwrap_or("default")
                ))
            }
        } else if subcmd.eq_ignore_ascii_case("advisor-model") {
            if rest.is_empty() {
                Err(anyhow::anyhow!(
                    "Usage: /settings advisor-model <backend/model|model|default>"
                ))
            } else {
                let (backend, model) = parse_model_spec(rest);
                settings.advisor_backend = backend;
                settings.advisor_model = model;
                Ok(format!(
                    "advisor_model = {}",
                    format_advisor_model_setting(&settings)
                ))
            }
        } else if subcmd.eq_ignore_ascii_case("role") {
            if crate::settings::is_role_candidate_list_subcommand(rest) {
                let rc_path = if cfg!(test) {
                    path.with_file_name(harness_core::paths::ROLE_CANDIDATES_FILE)
                } else {
                    crate::settings::default_role_candidates_path()
                };
                match crate::settings::apply_role_candidates_file_command(&rc_path, &settings, rest)
                {
                    Ok((msg, true)) => {
                        let summary = format!("[role] {msg} (saved to {})", rc_path.display());
                        self.apply_saved_settings(id, settings, show_thoughts, &summary);
                    }
                    Ok((msg, false)) => self.show_result(id, "/settings role", rest, Ok(msg)),
                    Err(err) => self.tab_notice(id, NoticeLevel::Error, format!("{err:#}")),
                }
                return;
            }
            apply_role_command(&mut settings, rest)
        } else if subcmd.eq_ignore_ascii_case("subagent") {
            apply_subagent_setting(&mut settings, rest)
        } else if subcmd.eq_ignore_ascii_case("replay") {
            apply_replay_setting(&mut settings, rest)
        } else if subcmd.eq_ignore_ascii_case("account-strategy")
            || subcmd.eq_ignore_ascii_case("account_strategy")
        {
            if rest.is_empty() {
                Err(anyhow::anyhow!(
                    "Usage: /settings account-strategy <{}|default>",
                    crate::settings::ACCOUNT_STRATEGIES.join("|")
                ))
            } else {
                crate::settings::apply_account_strategy_setting(&mut settings, rest)
            }
        } else if subcmd.eq_ignore_ascii_case("reset") && rest.is_empty() {
            settings = HarnessSettings::default();
            show_thoughts = Some(false);
            Ok("settings reset to defaults".to_string())
        } else {
            Err(anyhow::anyhow!(
                "Usage: /settings [show | account-strategy <name> | rtk on|off | thoughts on|off | compact native on|off | compact stale-ttl <secs|default> | compact-model <spec> | compact-reasoning <level> | advisor-model <spec> | role ... | subagent ... | replay ... | reset]"
            ))
        };

        match result
            .and_then(|msg| save_settings_with_ui(&path, &settings, show_thoughts).map(|()| msg))
        {
            Ok(msg) => {
                let summary = format!("[settings] {msg} (saved to {})", path.display());
                self.apply_saved_settings(id, settings, show_thoughts, &summary);
            }
            Err(err) => self.tab_notice(id, NoticeLevel::Error, format!("{err:#}")),
        }
    }

    pub(super) fn slash_debug(&mut self, id: &str, args: &str) {
        if args.trim().is_empty() {
            self.push_panel("debug");
            self.tab_notice(id, NoticeLevel::Info, "press <Space>5 for the debug panel");
            return;
        }
        let result = DebugCommand::parse(args).and_then(|command| {
            if matches!(command, DebugCommand::Console(_)) {
                bail!("the Neovim UI has no console; use /debug tail or the debug panel");
            }
            let (Some(store), Some(capture)) = (self.cfg.logs.clone(), self.cfg.capture.clone())
            else {
                bail!("diagnostics are not installed in this process");
            };
            let diag = Diag { store, capture };
            command.execute(&diag, &mut ConsoleThreshold::Off, 0)
        });
        self.show_result(id, &format!("/debug {}", args.trim()), "", result);
    }

    pub(super) fn slash_record(&mut self, id: &str, args: &str) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let start = match args.trim() {
            "" => tab.recorder.is_none(),
            "on" | "start" => true,
            "off" | "stop" => false,
            _ => {
                self.tab_notice(id, NoticeLevel::Warn, "usage: /record [start|stop]");
                return;
            }
        };
        if !start {
            let (level, message) = match tab.recorder.take().map(finish_recording) {
                Some(Ok((log, cast))) => (
                    NoticeLevel::Info,
                    format!("recording saved: {} and {}", log.display(), cast.display()),
                ),
                Some(Err(err)) => (NoticeLevel::Error, format!("recording failed: {err:#}")),
                None => (NoticeLevel::Warn, "not recording".to_string()),
            };
            self.tab_notice(id, level, message);
            return;
        }
        if let Some(rec) = &tab.recorder {
            let message = format!("already recording to {}", rec.path.display());
            self.tab_notice(id, NoticeLevel::Warn, message);
            return;
        }
        let serial = self.next_media_serial();
        let created = self
            .cfg
            .data_dir
            .as_ref()
            .context("HOME is not set; cannot record")
            .and_then(|data| {
                let dir = data.join("recordings");
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
                builder
                    .create(&dir)
                    .with_context(|| format!("cannot create {}", dir.display()))?;
                let path = dir.join(format!(
                    "chat-{}-{}-{serial}.mhrec.jsonl",
                    now_secs(),
                    std::process::id()
                ));
                let recorder = EventRecorder::create(&path)?;
                Ok(TabRecorder { recorder, path })
            });
        match created {
            Ok(rec) => {
                let message = format!("recording to {}", rec.path.display());
                if let Some(tab) = self.state.tabs.get_mut(id) {
                    tab.recorder = Some(rec);
                }
                self.tab_notice(id, NoticeLevel::Info, message);
            }
            Err(err) => self.tab_notice(id, NoticeLevel::Error, format!("{err:#}")),
        }
    }

    pub(super) fn slash_subagent(&mut self, id: &str, args: &str) {
        let parsed = match parse_subagent_slash(args) {
            Ok(parsed) => parsed,
            Err(usage) => {
                self.tab_notice(id, NoticeLevel::Warn, usage);
                return;
            }
        };
        let Some(guard) = self.require_workspace(id) else {
            return;
        };
        let label = format!(
            "[subagent:{}] {}",
            parsed.backend.as_deref().unwrap_or("default"),
            compact_preview(&parsed.prompt, 60)
        );
        self.tab_notice(id, NoticeLevel::Info, format!("{label} running..."));
        let inbound = self.inbound.clone();
        let tab = id.to_string();
        // The subagent's permission prompts and scope requests are answered in this tab.
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(pump_tab_events(
            tab.clone(),
            events_rx,
            done_rx,
            guard.clone(),
            self.inbound.clone(),
        )));
        let escalation = local_escalation_context(events_tx);
        self.tasks.push(tokio::spawn(async move {
            // Keeps the pump alive while the subagent runs.
            let _done = done_tx;
            let result = with_escalation_context(Some(escalation), run_subagent(&guard, parsed))
                .await
                .map_err(|e| format!("{e:#}"));
            let event = TabEvent::Output {
                label,
                lang: "",
                result,
            };
            let _ = inbound
                .send(Inbound::event(Event::Tab { tab, event }))
                .await;
        }));
    }

    pub(super) fn slash_compact(&mut self, id: &str, args: &str) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let (Some(session), Some(spec)) = (tab.session.clone(), tab.spec.clone()) else {
            self.tab_notice(
                id,
                NoticeLevel::Warn,
                "nothing to compact; the session is not connected",
            );
            return;
        };
        if tab.compacting {
            self.tab_notice(id, NoticeLevel::Warn, "already compacting");
            return;
        }
        tab.compacting = true;
        let generation = tab.generation;
        let focus = (!args.trim().is_empty()).then(|| args.trim().to_string());
        let turns: Vec<(String, String)> = tab
            .core
            .snapshot()
            .blocks
            .into_iter()
            .filter_map(|b| match b.kind {
                BlockKind::User => Some(("user".to_string(), b.text)),
                BlockKind::Assistant => Some(("assistant".to_string(), b.text)),
                _ => None,
            })
            .collect();
        // A summarizing compact opens a new session, which needs its own event pump.
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = mpsc::unbounded_channel();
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
        config.resume_session = None;
        config.account = accounts::resolve_account(&tab.account_override, config.backend);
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
        let guard = spec.guard;
        let inbox = Arc::clone(&tab.inbox);
        let inbound = self.inbound.clone();
        let tab_id = id.to_string();
        let settings_path = self.settings_path();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            let settings = load_settings_from(&settings_path);
            let focus = focus.as_deref();
            let native = try_native_compact(&session, &settings, focus).await;
            let result = if matches!(native, Some(Ok(()))) {
                Ok(None)
            } else {
                if let Some(Err(err)) = native {
                    tracing::warn!(
                        target: "mh::bridge",
                        "native compact failed, using summarizer: {err:#}"
                    );
                }
                let compact = compact_active_session(&session, &switcher, &guard, &turns, focus);
                let compact = crate::tools::with_inbox(Some(inbox), compact);
                match with_escalation_context(Some(escalation), compact).await {
                    Ok(done) => {
                        let info = session_info(&done.new_session).await;
                        Ok(Some(Box::new(Compacted {
                            session: Arc::new(done.new_session),
                            info,
                            turn_count: done.turn_count,
                            summarizer: done.summarizer_label,
                            summary: done.summary,
                        })))
                    }
                    Err(err) => Err(format!("{err:#}")),
                }
            };
            // The actor must be the last owner so it can shut the old session down.
            drop(session);
            let event = TabEvent::Compacted {
                generation,
                result,
                done_tx,
            };
            let _ = inbound
                .send(Inbound::event(Event::Tab { tab: tab_id, event }))
                .await;
        }));
        self.tab_notice(id, NoticeLevel::Info, "compacting...");
    }

    pub(super) fn finish_compact(
        &mut self,
        id: &str,
        generation: u64,
        result: Result<Option<Box<Compacted>>, String>,
        done_tx: mpsc::UnboundedSender<(u64, Result<String, String>)>,
    ) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        if tab.generation != generation {
            if let Ok(Some(stale)) = result {
                self.tasks.push(tokio::spawn(close_session(
                    stale.session,
                    Vec::new(),
                    false,
                )));
            }
            return;
        }
        tab.compacting = false;
        match result {
            Ok(None) => {
                let message = format!(
                    "compacted natively; session {} continues",
                    tab.info.session_id
                );
                self.tab_notice(id, NoticeLevel::Info, message);
            }
            Ok(Some(done)) => {
                let url = tab.server().unwrap_or("local").to_string();
                let lock = SessionLock::try_acquire_as(&url, &done.info.session_id, "nvim");
                let warning = lock.as_ref().err().map(ToString::to_string);
                tab.lock = lock.ok();
                tab.done_tx = Some(done_tx);
                tab.generation += 1;
                let message = format!(
                    "compacted {} turns via {} -> new session {}",
                    done.turn_count, done.summarizer, done.info.session_id
                );
                tab.info = done.info;
                if let Some(old) = tab.session.replace(done.session) {
                    self.tasks
                        .push(tokio::spawn(close_session(old, Vec::new(), false)));
                }
                self.sync_tab(id);
                let summary = format!("{message}\n\n{}", done.summary.trim());
                self.push_block(id, BlockKind::System, &summary);
                self.tab_notice(id, NoticeLevel::Info, message);
                if let Some(warning) = warning {
                    self.tab_notice(id, NoticeLevel::Warn, warning);
                }
            }
            Err(err) => self.tab_notice(id, NoticeLevel::Error, format!("compact failed: {err}")),
        }
        self.start_pending_front(id);
        self.sync_queue_status(id);
    }

    /// Why the tab's session cannot be replaced right now, if it cannot.
    pub(super) fn check_replaceable(&self, id: &str) -> Result<(), String> {
        let tab = self.state.tabs.get(id).ok_or("unknown tab")?;
        if tab.spec.is_none() {
            return Err("no agent session; restart `ui` without --no-connect".into());
        }
        if tab.core.state() != CoreState::Idle {
            return Err("a turn is running; wait for it or cancel it first".into());
        }
        if tab.connecting {
            return Err("still connecting; try again in a moment".into());
        }
        Ok(())
    }

    /// Releases the tab's session and connects a new one, resuming `resume` under `lock`.
    pub(super) fn replace_session(
        &mut self,
        id: &str,
        resume: Option<String>,
        lock: Option<SessionLock>,
    ) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        tab.generation += 1;
        tab.compacting = false;
        tab.pending_queue.clear();
        tab.inbox.clear();
        tab.done_tx = None;
        tab.lock = lock;
        match tab.session.take() {
            Some(session) => {
                let tasks = std::mem::take(&mut tab.tasks);
                self.tasks
                    .push(tokio::spawn(close_session(session, tasks, false)));
            }
            None => tab.tasks.drain(..).for_each(|t| t.abort()),
        }
        if let Some(spec) = tab.spec.as_mut() {
            spec.config.resume_session = resume;
            if let Ok(preset) = parse_backend_name(&tab.info.backend) {
                spec.config.backend = preset;
            }
            spec.config.model = tab.info.model.clone();
            spec.config.reasoning = tab.info.reasoning.clone();
        }
        tab.info = SessionInfo {
            backend: std::mem::take(&mut tab.info.backend),
            model: tab.info.model.take(),
            reasoning: tab.info.reasoning.take(),
            ..SessionInfo::default()
        };
        self.feed(id, CoreInput::Cmd(ReplCommand::Clear));
        self.sync_tab(id);
        self.emit_queue_status(id);
        self.connect_tab(id);
    }

    pub(super) fn resume_in_tab(&mut self, id: &str, target: &str) -> Result<(), String> {
        self.check_replaceable(id)?;
        let session_id =
            resolve_session_target(&self.history_store(), target).map_err(|e| format!("{e:#}"))?;
        let tab = &self.state.tabs[id];
        if tab.info.session_id == session_id {
            return Err(format!("session {session_id} is already open in this tab"));
        }
        let url = tab.server().unwrap_or("local");
        let lock = SessionLock::try_acquire_as(url, &session_id, "nvim")
            .map_err(|e| format!("cannot resume {session_id}: {e}"))?;
        self.replace_session(id, Some(session_id.clone()), Some(lock));
        self.tab_notice(id, NoticeLevel::Info, format!("resuming {session_id}..."));
        Ok(())
    }

    /// Shows the restored conversation once a resumed session is connected.
    pub(super) fn replay_resumed(&mut self, id: &str, mode: &str) {
        let Some(session) = self.state.tabs.get(id).and_then(|t| t.session.clone()) else {
            return;
        };
        let turns: Vec<(BlockKind, &str)> = session
            .restored_entries()
            .iter()
            .filter_map(|entry| match entry {
                HistoryEntry::Turn { role, text, .. } if !text.trim().is_empty() => {
                    let kind = match role.as_str() {
                        "user" => BlockKind::User,
                        "assistant" => BlockKind::Assistant,
                        _ => BlockKind::System,
                    };
                    Some((kind, text.as_str()))
                }
                _ => None,
            })
            .collect();
        let skipped = turns.len().saturating_sub(MAX_REPLAY_TURNS);
        if skipped > 0 {
            let note = format!("... ({skipped} earlier turns omitted)");
            self.push_block(id, BlockKind::System, &note);
        }
        for (kind, text) in &turns[skipped..] {
            self.push_block(id, *kind, &repl_core::reducer::strip_controls(text));
        }
        let how = if mode == "native session/load" {
            "natively (session/load)"
        } else {
            "via context seed (sent with your next prompt)"
        };
        let message = format!("resumed session {} {how}", session.session_id());
        self.tab_notice(id, NoticeLevel::Info, message);
    }

    pub(super) fn open_session_picker(&mut self, id: &str, limit: usize) {
        let sessions = match self.history_store().list_sessions(None, limit) {
            Ok(sessions) => sessions,
            Err(err) => {
                self.tab_notice(id, NoticeLevel::Error, format!("{err:#}"));
                return;
            }
        };
        if sessions.is_empty() {
            self.tab_notice(id, NoticeLevel::Info, "no saved sessions found");
            return;
        }
        let serial = self.next_media_serial();
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let pick_id = LOCAL_ID_BASE + serial;
        tab.pick = Some(pick_id);
        tab.session_pick = Some(pick_id);
        let url = tab.server().unwrap_or("local").to_string();
        let now = now_secs();
        let items: Vec<Value> = sessions
            .iter()
            .map(|s| {
                let mut item = session_json(s, &url, now);
                item["value"] = item["id"].clone();
                item["description"] = item["detail"].clone();
                item
            })
            .collect();
        let payload = json!({
            "tab": id,
            "intent": "open_picker",
            "pick_id": pick_id,
            "picker_id": pick_id,
            "kind": "session",
            "command": "session",
            "title": "session",
            "items": items,
        });
        self.notify_ui("ui/intent", payload);
    }

    pub(super) fn slash_history(&mut self, id: &str, args: &str) {
        let limit = match args.trim() {
            "" => Some(DEFAULT_SESSION_LIMIT),
            raw => raw.parse::<usize>().ok().filter(|n| *n > 0),
        };
        match limit {
            Some(limit) => self.open_session_picker(id, limit.min(MAX_SESSION_LIMIT)),
            None => self.tab_notice(id, NoticeLevel::Warn, "usage: /history [limit]"),
        }
    }

    /// `/session`, `/sessions` and `/resume`.
    pub(super) fn slash_session(&mut self, id: &str, args: &str) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let alias = tab.slash_alias.take().unwrap_or_default();
        let args = args.trim();
        let mut words = args.split_whitespace();
        let first = words.next().unwrap_or("");
        if first.eq_ignore_ascii_case("list") {
            let rest = words.next().unwrap_or("");
            self.slash_history(id, rest);
        } else if first.eq_ignore_ascii_case("new") {
            match self.check_replaceable(id) {
                Ok(()) => {
                    self.replace_session(id, None, None);
                    self.tab_notice(id, NoticeLevel::Info, "starting a new session...");
                }
                Err(err) => self.tab_notice(id, NoticeLevel::Warn, err),
            }
        } else if !args.is_empty() {
            if let Err(err) = self.resume_in_tab(id, args) {
                self.tab_notice(id, NoticeLevel::Error, err);
            }
        } else if alias == "/resume" {
            self.resume_latest(id);
        } else if alias == "/sessions" {
            self.open_session_picker(id, DEFAULT_SESSION_LIMIT);
        } else {
            self.show_session_info(id);
        }
    }

    pub(super) fn resume_latest(&mut self, id: &str) {
        if let Err(err) = self.check_replaceable(id) {
            self.tab_notice(id, NoticeLevel::Warn, err);
            return;
        }
        let tab = &self.state.tabs[id];
        let current = tab.info.session_id.clone();
        let url = tab.server().unwrap_or("local").to_string();
        let latest = self
            .history_store()
            .list_sessions(None, MAX_SESSION_LIMIT)
            .map(|all| {
                all.into_iter().find(|s| {
                    s.session_id != current
                        && s.turn_count > 0
                        && !session_locked(&url, &s.session_id)
                })
            });
        let outcome = match latest {
            Ok(Some(s)) => self.resume_in_tab(id, &s.session_id),
            Ok(None) => Err("no unlocked saved session to resume".into()),
            Err(err) => Err(format!("{err:#}")),
        };
        if let Err(err) = outcome {
            self.tab_notice(id, NoticeLevel::Warn, err);
        }
    }

    pub(super) fn show_session_info(&mut self, id: &str) {
        let Some(tab) = self.state.tabs.get(id) else {
            return;
        };
        let session_id = tab.info.session_id.as_str();
        let path = if session_id.is_empty() {
            "-".to_string()
        } else {
            self.history_store()
                .session_path(session_id)
                .display()
                .to_string()
        };
        let text = format!(
            "session:  {}\nbackend:  {}\nmodel:    {}\nmode:     {}\nhistory:  {path}",
            if session_id.is_empty() {
                "not connected"
            } else {
                session_id
            },
            tab.info.backend,
            tab.info.model.as_deref().unwrap_or("default"),
            tab.permission,
        );
        self.show_result(id, "/session", "", Ok(text));
    }

    // ----- session RPCs -----------------------------------------------------

    pub(super) fn sessions_list(&mut self, params: &Value) -> Result<Value, RpcError> {
        let tab = match opt_str(params, "tab")? {
            Some(_) => self.require_tab(params)?,
            None => self.state.active_tab.clone(),
        };
        let url = self
            .state
            .tabs
            .get(&tab)
            .and_then(TabState::server)
            .unwrap_or("local");
        let limit = u64_param(params, &["limit"])
            .and_then(|l| usize::try_from(l).ok())
            .unwrap_or(DEFAULT_SESSION_LIMIT)
            .min(MAX_SESSION_LIMIT);
        let now = now_secs();
        let sessions: Vec<Value> = self
            .history_store()
            .list_sessions(None, limit)
            .map_err(|e| (ERR_DENIED, format!("{e:#}")))?
            .iter()
            .map(|s| session_json(s, url, now))
            .collect();
        Ok(json!({ "sessions": sessions }))
    }

    pub(super) fn sessions_preview(&mut self, params: &Value) -> Result<Value, RpcError> {
        let store = self.history_store();
        let id = store
            .resolve_session_id(req_str(params, "id")?)
            .map_err(|e| invalid_params(format!("{e:#}")))?;
        let entries = store
            .load_entries(&id)
            .map_err(|e| (ERR_DENIED, format!("{e:#}")))?;
        let mut lines = vec![format!("session  {id}")];
        let mut updated = 0;
        let mut turns = Vec::new();
        for entry in &entries {
            match entry {
                HistoryEntry::Meta {
                    backend,
                    cwd,
                    model,
                    created_at_secs,
                    ..
                } => {
                    updated = updated.max(*created_at_secs);
                    lines.push(format!("created  {}", utc_time(*created_at_secs)));
                    lines.push(format!("cwd      {cwd}"));
                    lines.push(format!(
                        "backend  {backend}/{}",
                        model.as_deref().unwrap_or("default")
                    ));
                }
                HistoryEntry::Turn {
                    role,
                    text,
                    ts_secs,
                    ..
                } => {
                    updated = updated.max(*ts_secs);
                    turns.push((role, text));
                }
                _ => {}
            }
        }
        lines.push(format!("updated  {}", utc_time(updated)));
        lines.push(String::new());
        let start = turns.len().saturating_sub(6);
        if start > 0 {
            lines.push(format!("... ({start} earlier turns omitted)"));
        }
        for (role, text) in &turns[start..] {
            let text = repl_core::reducer::strip_controls(text);
            lines.push(format!("{role}: {}", compact_preview(&text, 160)));
        }
        Ok(json!({"id": id, "lines": lines}))
    }

    pub(super) fn sessions_resume(&mut self, params: &Value) -> Result<Value, RpcError> {
        let target = req_str(params, "id")?;
        let session = resolve_session_target(&self.history_store(), target)
            .map_err(|e| invalid_params(format!("{e:#}")))?;
        if params.get("new_tab").and_then(Value::as_bool) == Some(true) {
            if self.cfg.session.is_none() {
                return Err((
                    ERR_DENIED,
                    "no agent session; restart `ui` without --no-connect".into(),
                ));
            }
            return self.tab_open(&json!({ "session": session }));
        }
        let tab = self.require_tab(params)?;
        self.resume_in_tab(&tab, &session)
            .map_err(|e| (ERR_DENIED, e))?;
        Ok(json!({"tab": tab}))
    }
}
