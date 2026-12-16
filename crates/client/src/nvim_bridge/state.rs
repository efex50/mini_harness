use super::*;
use crate::backends::{find_backend, primary_backends};

const QUEUE_PREVIEW_CHARS: usize = 160;

/// Single-line display preview for a queued prompt.
pub(super) fn queue_preview(text: &str) -> String {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (i, ch) in single.chars().enumerate() {
        if i >= QUEUE_PREVIEW_CHARS {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Formats one or more queued prompts as a single merged prompt (`[queued i/n from=user]`).
pub(super) fn format_queued_prompts(items: &[String]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let messages: Vec<InboxMessage> = items
        .iter()
        .enumerate()
        .map(|(idx, text)| InboxMessage {
            id: idx as u64 + 1,
            from: "user".to_string(),
            kind: InboxKind::Queued,
            text: text.clone(),
            ts: 0,
            untrusted_data: false,
        })
        .collect();
    format_merged_prompt(&messages)
}

/// Human-readable label of the account & quota pool consumed by the current prompt
/// (e.g. `"efe-gemini · Gemini"`, `"efe-gemini · Claude/GPT"`, `"efe · Claude"`, `"DeepSeek"`).
pub(super) fn quota_source_label(
    backend: Option<&str>,
    model: Option<&str>,
    account_active: Option<&str>,
    account_override: Option<&str>,
) -> Option<String> {
    let backend = backend.unwrap_or_default();
    let preset = find_backend(backend)
        .filter(|provider| provider.id().eq_ignore_ascii_case(backend))
        .map(|provider| provider.preset());
    let model_l = model.unwrap_or_default().to_ascii_lowercase();
    let pool = match preset {
        Some(BackendPreset::Agy) => {
            if model_l.contains("claude")
                || model_l.contains("opus")
                || model_l.contains("sonnet")
                || model_l.contains("haiku")
                || model_l.contains("gpt")
            {
                "Claude/GPT"
            } else {
                "Gemini"
            }
        }
        Some(BackendPreset::Claude | BackendPreset::ClaudeAdapter) => "Claude",
        Some(BackendPreset::OpenCode) => {
            if model_l.contains("deepseek") {
                "DeepSeek"
            } else {
                "OpenCode"
            }
        }
        Some(BackendPreset::Gemini) => "Gemini",
        _ => return account_active.or(account_override).map(str::to_string),
    };
    let who = account_active
        .filter(|s| !s.is_empty())
        .or_else(|| account_override.filter(|s| !s.is_empty()));
    Some(match who {
        Some(acc) => format!("{acc}·{pool}"),
        None => pool.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_source_labels_use_canonical_ids_and_preserve_fallback() {
        for (backend, model, expected) in [
            ("AGY", "SONNET", "current·Claude/GPT"),
            ("agy", "gemini", "current·Gemini"),
            ("gemini", "sonnet", "current·Gemini"),
            ("Claude-Adapter", "sonnet", "current·Claude"),
            ("OpenCode", "DeepSeek", "current·DeepSeek"),
            ("opencode", "other", "current·OpenCode"),
            ("antigravity", "sonnet", "current"),
            ("claude-agent-acp", "sonnet", "current"),
            (" agy ", "sonnet", "current"),
            ("codex", "gpt", "current"),
        ] {
            let label = quota_source_label(Some(backend), Some(model), Some("current"), None);
            assert_eq!(label.as_deref(), Some(expected), "{backend}");
        }
        assert_eq!(quota_source_label(Some("codex"), None, None, None), None);
    }
}

impl TabState {
    pub(super) fn new(spec: Option<SessionSpec>, profile: Option<String>) -> Self {
        let config = spec.as_ref().map(|s| &s.config);
        let mut tab = Self {
            core: ReplCore::new(),
            lock: None,
            session: None,
            status: StatusSnapshot::default(),
            rev: 0,
            profile,
            permission: config.map_or(PermissionMode::AutoRead, |c| c.permission),
            show_thoughts: config.is_some_and(|c| c.show_thoughts),
            info: SessionInfo {
                backend: config.map(|c| c.backend.to_string()).unwrap_or_default(),
                model: config.and_then(|c| c.model.clone()),
                reasoning: config.and_then(|c| c.reasoning.clone()),
                ..SessionInfo::default()
            },
            connecting: false,
            turn: 0,
            turn_started_at: None,
            pending_queue: VecDeque::new(),
            inbox: Arc::new(AgentInbox::with_defaults()),
            last_queue_len: 0,
            done_tx: None,
            tasks: Vec::new(),
            approvals: BTreeMap::new(),
            next_approval: 0,
            pick: None,
            account_override: HashMap::new(),
            history: Vec::new(),
            slash_alias: None,
            session_pick: None,
            local_blocks: Vec::new(),
            next_local: 0,
            generation: 0,
            compacting: false,
            recorder: None,
            main: None,
            activity_tool: None,
            activity_plan: None,
            last_activity_emit: None,
            spec,
        };
        // Nobody is listening yet; the effects are re-derived from the core on demand.
        let status = tab.status_input();
        tab.core
            .handle(CoreInput::Cmd(ReplCommand::SetStatus(status.clone())));
        tab.status = status;
        let catalog = tab.catalog_input();
        tab.core
            .handle(CoreInput::Cmd(ReplCommand::UpdateCatalog(catalog)));
        tab
    }

    pub(super) fn status_input(&self) -> StatusSnapshot {
        StatusSnapshot {
            backend: self.info.backend.clone(),
            model: self.info.model.clone(),
            reasoning: self.info.reasoning.clone(),
            mode: Some(self.permission),
            session_id: (!self.info.session_id.is_empty()).then(|| self.info.session_id.clone()),
            busy: self.status.busy,
            queued: self.status.queued,
            queued_items: self.status.queued_items.clone(),
        }
    }

    pub(super) fn catalog_input(&self) -> Catalog {
        let items = |values: &[&str]| -> Vec<CatalogItem> {
            values.iter().map(|v| CatalogItem::new(*v, "")).collect()
        };
        let owned = |values: &[String]| -> Vec<CatalogItem> {
            values
                .iter()
                .map(|v| CatalogItem::new(v.clone(), ""))
                .collect()
        };
        let backends = primary_backends()
            .into_iter()
            .map(|p| CatalogItem::new(p.id(), p.display_name()))
            .collect();
        let models = if self.info.models.is_empty() {
            crate::backends::provider_for(
                parse_backend_name(&self.info.backend).unwrap_or(BackendPreset::Agy),
            )
            .map(|p| {
                p.default_models()
                    .iter()
                    .map(|m| CatalogItem::new(m.id, m.description))
                    .collect()
            })
            .unwrap_or_default()
        } else {
            owned(&self.info.models)
        };
        Catalog {
            backends,
            models,
            reasoning: owned(&self.info.reasoning_levels),
            modes: items(&["auto-read", "plan", "ask", "auto-all"]),
            ..Catalog::default()
        }
    }

    pub(super) fn server(&self) -> Option<&str> {
        self.spec.as_ref().and_then(|s| s.remote_addr.as_deref())
    }

    pub(super) fn status_json_with_settings(&self, settings: &HarnessSettings) -> Value {
        let s = &self.status;
        // `null` for backends without accounts.
        let account = accounts::account_family(&self.info.backend).map(|family| {
            self.account_override
                .get(family.label())
                .map_or("auto", accounts::AccountChoice::label)
        });
        let account_active = self.session.as_ref().and_then(|s| s.account());
        let quota_source = quota_source_label(
            Some(s.backend.as_str()),
            s.model.as_deref(),
            account_active.as_deref(),
            account,
        );
        let (queued, queued_items) = self.effective_queue_json();
        json!({
            "account": account,
            "account_active": account_active,
            "quota_source": quota_source,
            "backend": s.backend,
            "model": s.model,
            "reasoning": s.reasoning,
            "mode": s.mode.map(|m| m.to_string()),
            "net_policy": self.spec.as_ref().map(|spec| spec.guard.scope().net_policy().as_str()),
            "session_id": s.session_id,
            "busy": s.busy,
            "connecting": self.connecting,
            "queued": queued,
            "queued_items": queued_items,
            "server": self.server(),
            "profile": self.profile,
            "show_thoughts": self.show_thoughts,
            "thoughts": self.show_thoughts,
            "rtk": settings.rtk_condense,
            "rtk_condensing": settings.rtk_condense,
            "compact_native": settings.native_compact,
            "native_compact": settings.native_compact,
            "settings": {
                "show_thoughts": self.show_thoughts,
                "thoughts": self.show_thoughts,
                "rtk": settings.rtk_condense,
                "rtk_condensing": settings.rtk_condense,
                "compact_native": settings.native_compact,
                "native_compact": settings.native_compact,
            },
        })
    }

    /// Pending prompts in every queue source (core, bridge pending, session inbox).
    pub(super) fn effective_queue_json(&self) -> (usize, Vec<Value>) {
        let mut count = self.status.queued;
        let mut items: Vec<Value> = self
            .status
            .queued_items
            .iter()
            .map(|q| json!({"id": q.id, "text": q.text}))
            .collect();
        for (idx, text) in self.pending_queue.iter().enumerate() {
            items.push(json!({
                "id": PENDING_QUEUE_ID_BASE + idx as u64,
                "text": queue_preview(text),
            }));
            count += 1;
        }
        if let Some(inbox) = self.session.as_ref().and_then(|s| s.inbox()) {
            let pending = inbox.peek();
            for msg in &pending {
                items.push(json!({
                    "id": INBOX_QUEUE_ID_BASE + msg.id,
                    "text": queue_preview(&msg.text),
                }));
            }
            count += pending.len();
        }
        (count, items)
    }

    pub(super) fn effective_queue_len(&self) -> usize {
        self.status.queued
            + self.pending_queue.len()
            + self
                .session
                .as_ref()
                .and_then(|s| s.inbox())
                .map_or(0, |i| i.len())
    }

    pub(super) fn pending_queue_push(&mut self, text: String) -> Result<usize, String> {
        if self.pending_queue.len() >= MAX_PENDING_QUEUE {
            return Err(format!(
                "queue is full ({MAX_PENDING_QUEUE}); wait for the turn to end or clear it with :MhQueueClear"
            ));
        }
        self.pending_queue.push_back(text);
        Ok(self.pending_queue.len())
    }

    pub(super) fn take_pending_front(&mut self) -> Option<String> {
        self.pending_queue.pop_front()
    }

    pub(super) fn drain_pending_prompts(&mut self) -> Vec<String> {
        self.pending_queue.drain(..).collect()
    }

    pub(super) fn active_model(&self) -> Option<&str> {
        self.status
            .model
            .as_deref()
            .filter(|m| !m.trim().is_empty())
            .or_else(|| self.info.model.as_deref().filter(|m| !m.trim().is_empty()))
    }
}

impl AppState {
    pub(super) fn new(cfg: &BridgeConfig) -> Self {
        let settings_path = cfg
            .settings_path
            .clone()
            .unwrap_or_else(default_settings_path);
        let (settings_data, settings_thoughts, settings_lines) =
            load_settings_with_ui(&settings_path);
        if settings_data.rtk_condense {
            crate::tools::shell::set_rtk_enabled(true);
        }
        let spec = cfg.session.as_ref().map(|s| &s.config);
        let first_session = cfg.session.clone().map(|mut spec| {
            let is_remote = spec.remote_addr.is_some();
            if let Ok(guard) = fresh_tab_guard(
                spec.guard.root(),
                spec.config.allow_outside_workspace,
                Some(&spec),
                is_remote,
            ) {
                spec.guard = guard;
            }
            spec
        });
        let mut first = match &cfg.main {
            Some(_) => {
                let mut tab = TabState::new(None, None);
                tab.info.backend = "main".into();
                tab.status = tab.status_input();
                tab.main = Some(orchestrator::MainTab::default());
                tab
            }
            None => TabState::new(first_session, None),
        };
        if !first.show_thoughts
            && let Some(thoughts) = settings_thoughts
        {
            first.show_thoughts = thoughts;
        }
        Self {
            tabs: BTreeMap::from([(DEFAULT_TAB.to_string(), first)]),
            designs: BTreeMap::new(),
            active_tab: DEFAULT_TAB.to_string(),
            next_tab: 2,
            native: false,
            initialized: false,
            session: None,
            connecting: false,
            busy: false,
            queued_prompt: None,
            backend: spec.map(|c| c.backend.to_string()).unwrap_or_default(),
            model: spec.and_then(|c| c.model.clone()),
            reasoning: spec.and_then(|c| c.reasoning.clone()),
            permission: spec.map_or(PermissionMode::AutoRead, |c| c.permission),
            available_models: Vec::new(),
            usage: Vec::new(),
            chat: Vec::new(),
            workers: None,
            workers_error: None,
            workers_loading: false,
            admin_workers: None,
            admin_workers_error: None,
            admin_workers_loading: false,
            admin_approvals: Vec::new(),
            admin_approvals_error: None,
            admin_recordings: Vec::new(),
            admin_recordings_error: None,
            admin_tokens: Vec::new(),
            admin_tokens_error: None,
            admin_connections: Vec::new(),
            admin_connections_error: None,
            admin_audit: Vec::new(),
            admin_audit_error: None,
            admin_accounts: Vec::new(),
            admin_accounts_error: None,
            admin_accounts_loading: false,
            admin_pairings: Vec::new(),
            admin_pairings_error: None,
            admin_main_config: None,
            admin_main_config_error: None,
            admin_schedules: Vec::new(),
            admin_schedules_error: None,
            quota_summary: String::new(),
            quota_level: "ok",
            approvals: Vec::new(),
            settings: settings_lines,
            settings_data,
            settings_thoughts,
            logs: VecDeque::new(),
            panels: Panel::ALL
                .into_iter()
                .map(|p| (p, PanelState::default()))
                .collect(),
            casts: HashMap::new(),
            shells: HashMap::new(),
            next_media: 0,
        }
    }

    pub(super) fn dirty(&mut self, panel: Panel) {
        if let Some(p) = self.panels.get_mut(&panel) {
            p.dirty = true;
        }
    }

    pub(super) fn log(&mut self, msg: impl AsRef<str>) {
        for line in msg.as_ref().lines() {
            if self.logs.len() >= MAX_LOG_LINES {
                self.logs.pop_front();
            }
            self.logs.push_back(line.to_string());
        }
        self.dirty(Panel::Logs);
    }

    pub(super) fn push_chat(&mut self, kind: ChatKind, id: &str, text: &str, status: &str) {
        if self.chat.len() >= MAX_CHAT_ENTRIES {
            self.chat.drain(..MAX_CHAT_ENTRIES / 4);
        }
        self.chat.push(ChatEntry {
            kind,
            id: id.to_string(),
            text: text.to_string(),
            status: status.to_string(),
        });
        self.dirty(Panel::Chat);
    }

    pub(super) fn append_stream(&mut self, kind: ChatKind, chunk: &str) {
        match self.chat.last_mut() {
            Some(last) if last.kind == kind => {
                last.text.push_str(chunk);
                self.dirty(Panel::Chat);
            }
            _ => self.push_chat(kind, "", chunk, ""),
        }
    }

    pub(super) fn update_tool(&mut self, id: &str, title: Option<String>, status: Option<String>) {
        if let Some(entry) = self
            .chat
            .iter_mut()
            .rev()
            .find(|e| e.kind == ChatKind::Tool && e.id == id)
        {
            if let Some(title) = title {
                entry.text = title;
            }
            if let Some(status) = status {
                entry.status = status;
            }
            self.dirty(Panel::Chat);
        }
    }

    pub(super) fn render(&self, panel: Panel) -> Vec<RenderLine> {
        let mut out = Vec::new();
        let mut line = |text: &str, hl: Option<&'static str>| {
            // `nvim_buf_set_lines` rejects embedded newlines.
            for part in text.split('\n') {
                out.push(RenderLine {
                    text: part.trim_end_matches('\r').replace('\r', " "),
                    hl,
                });
            }
        };
        match panel {
            Panel::Chat => {
                for e in &self.chat {
                    match e.kind {
                        ChatKind::User => {
                            line("● You", Some("MhUser"));
                            line(&e.text, None);
                            line("", None);
                        }
                        ChatKind::Assistant => {
                            line("● Assistant", Some("MhAssistant"));
                            line(&e.text, None);
                            line("", None);
                        }
                        ChatKind::Thought => line(&e.text, Some("MhDim")),
                        ChatKind::Tool => {
                            line(&format!("⚙ {} ({})", e.text, e.status), Some("MhTool"));
                        }
                        ChatKind::Info => line(&e.text, Some("MhDim")),
                        ChatKind::Error => line(&e.text, Some("MhErr")),
                    }
                }
                if self.busy {
                    line("… working", Some("MhDim"));
                }
            }
            Panel::Workers => {
                line(
                    "# workers — t shell · d drain · p pause · r resume · R restart",
                    Some("MhDim"),
                );
                if let Some(err) = &self.workers_error {
                    line(&format!("# {err}"), Some("MhErr"));
                }
                match &self.workers {
                    Some(snap) => {
                        line(
                            &format!("# ACP slots {}/{}", snap.acp_active, snap.acp_max),
                            Some("MhDim"),
                        );
                        for w in &snap.workers {
                            let hl = if w.draining { "MhWarn" } else { "MhOk" };
                            let draining = if w.draining { " draining" } else { "" };
                            line(
                                &format!(
                                    "{}  {}{draining}  {}  {}/{}  tasks={}  [{}]",
                                    w.id,
                                    w.status,
                                    w.hostname,
                                    w.os,
                                    w.arch,
                                    w.active_tasks,
                                    w.tags.join(",")
                                ),
                                Some(hl),
                            );
                        }
                        if snap.workers.is_empty() {
                            line("# no workers connected", Some("MhDim"));
                        }
                    }
                    None if self.workers_loading => line("# loading…", Some("MhDim")),
                    None => {}
                }
            }
            Panel::Approvals => {
                line("# approvals — <CR> opens the diff", Some("MhDim"));
                for a in &self.approvals {
                    let left = a
                        .expires
                        .saturating_duration_since(Instant::now())
                        .as_secs();
                    line(
                        &format!(
                            "{}  {}  [{}]  expires in {}m",
                            a.id,
                            a.title.replace('\n', " "),
                            a.kind.as_deref().unwrap_or("tool"),
                            left.div_ceil(60)
                        ),
                        Some("MhWarn"),
                    );
                }
                if self.approvals.is_empty() {
                    line("# nothing pending", Some("MhDim"));
                }
            }
            Panel::Settings => {
                let or_default = |v: &Option<String>| v.clone().unwrap_or_else(|| "default".into());
                line(&format!("backend:    {}", self.backend), None);
                line(&format!("model:      {}", or_default(&self.model)), None);
                line(
                    &format!("reasoning:  {}", or_default(&self.reasoning)),
                    None,
                );
                line(&format!("permission: {}", self.permission), None);
                line("", None);
                line("# available models", Some("MhDim"));
                for m in &self.available_models {
                    line(m, None);
                }
                line("", None);
                line("# usage", Some("MhDim"));
                for u in &self.usage {
                    line(u, None);
                }
                line("", None);
                line("# settings.json", Some("MhDim"));
                for s in &self.settings {
                    line(s, None);
                }
            }
            Panel::Logs => {
                for l in &self.logs {
                    line(l, None);
                }
            }
        }
        out
    }

    /// Builds the next `view/patch` for `panel`, or `None` when nothing changed.
    pub(super) fn patch(&mut self, panel: Panel) -> Option<Value> {
        let lines = self.render(panel);
        let state = self.panels.get_mut(&panel)?;
        let full = std::mem::take(&mut state.full) || state.rev == 0;
        state.dirty = false;
        let start = if full {
            0
        } else {
            let common = lines
                .iter()
                .zip(&state.sent)
                .take_while(|(a, b)| a == b)
                .count();
            if common == lines.len() && common == state.sent.len() {
                return None;
            }
            // An empty buffer still holds one blank line, so rewrite from the top.
            if state.sent.is_empty() { 0 } else { common }
        };
        state.rev += 1;
        let marks: Vec<Value> = lines
            .iter()
            .enumerate()
            .skip(start)
            .filter_map(|(i, l)| {
                let hl = l.hl?;
                (!l.text.is_empty()).then(|| {
                    json!({"line": i, "col": 0, "end_line": i, "end_col": l.text.len(), "hl": hl})
                })
            })
            .collect();
        let texts: Vec<&str> = lines[start..].iter().map(|l| l.text.as_str()).collect();
        let params = json!({
            "panel": panel.name(),
            "rev": state.rev,
            "start": start,
            "end": -1,
            "lines": texts,
            // `clear` applies from `start` to the end of the buffer.
            "extmarks": {"clear": true, "marks": marks},
        });
        state.sent = lines;
        Some(notification("view/patch", params))
    }
}

/// Adds the bridge-computed quota digest to a status object. Lua prints `quota_summary`
/// verbatim; it neither parses nor fetches anything.
pub(super) fn with_quota(mut status: Value, summary: &str, level: &str) -> Value {
    if let Some(obj) = status.as_object_mut() {
        obj.insert("quota_summary".into(), json!(summary));
        obj.insert("quota_level".into(), json!(level));
    }
    status
}

pub(super) fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

pub(super) fn error_response(id: Value, (code, message): RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}
