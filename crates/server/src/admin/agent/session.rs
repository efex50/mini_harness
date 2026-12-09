use harness_core::error::sanitize_for_boundary;

use super::*;

const MAX_ERROR_BYTES: usize = 1024;
const STDERR_TAIL_LINES: usize = 20;
const STDERR_LINE_MAX_BYTES: usize = 512;

impl AdminAgent {
    /// Creates a new `AdminAgent` backed by `admin` and `cfg`.
    pub fn new(admin: AdminCore, cfg: AdminAgentConfig) -> Arc<Self> {
        let (events_tx, _) = broadcast::channel(EVENT_BROADCAST_CAPACITY);
        let (admin_events_tx, _) = broadcast::channel(EVENT_BROADCAST_CAPACITY);
        let default_backend = cfg.default_backend;
        if cfg.autoapprove && cfg.policy.seed_autoapprove_setting {
            admin
                .fleet
                .settings
                .seed(|s| s.admin_agent_autoapprove = true);
        }
        Arc::new(Self {
            admin,
            cfg,
            internal_ctl_token: Mutex::new(None),
            events_buf: Mutex::new(VecDeque::with_capacity(EVENT_RING_CAPACITY)),
            next_event_id: AtomicU64::new(1),
            events_tx,
            admin_events_tx,
            pending_approvals: Mutex::new(HashMap::new()),
            active_principal: Mutex::new(None),
            next_approval_id: AtomicU64::new(1),
            session: tokio::sync::Mutex::new(None),
            status_state: Mutex::new(StatusState {
                backend: default_backend,
                models: SessionModels::default(),
            }),
            busy: AtomicBool::new(false),
            active_turn_abort: Mutex::new(None),
            turn_generation: AtomicU64::new(0),
            current_turn: AtomicU64::new(0),
            turn_started_at_ms: AtomicU64::new(0),
            main_hub: OnceLock::new(),
            attachments: Mutex::new(Vec::new()),
            recovery: Mutex::new(RecoveryBreaker::default()),
            session_epoch: AtomicU64::new(0),
            cancel_requested: AtomicBool::new(false),
        })
    }

    pub(crate) fn set_main_hub(&self, hub: Weak<MainAgentHub>) {
        let _ = self.main_hub.set(hub);
    }

    pub(super) fn main_hub(&self) -> Option<Arc<MainAgentHub>> {
        self.main_hub.get().and_then(Weak::upgrade)
    }

    pub(crate) fn set_attachments(&self, blocks: Vec<Value>) {
        *lock_or_recover(&self.attachments, "attachments") = blocks;
    }

    /// Prompt capabilities of the live session, starting one if needed.
    pub(crate) async fn prompt_capabilities(self: &Arc<Self>) -> Result<Value> {
        let backend = lock_or_recover(&self.status_state, "status_state").backend;
        let mut guard = self.session.lock().await;
        if guard.is_none() {
            *guard = Some(self.spawn_session(backend).await?);
        }
        Ok(guard
            .as_ref()
            .map(|s| s.prompt_capabilities.clone())
            .unwrap_or(Value::Null))
    }

    /// Creates a Telegram-isolated `AdminAgent` with secret creation disabled,
    /// `seed_autoapprove_setting: false`, `autoapprove: false`, and `ask_human` enabled.
    pub fn new_for_telegram(admin: AdminCore, mut cfg: AdminAgentConfig) -> Arc<Self> {
        cfg.autoapprove = false;
        cfg.policy = AdminToolPolicy::telegram();
        Self::new(admin, cfg)
    }

    /// Number of active subscribers on the privileged `admin_events_tx` secret stream.
    pub fn admin_events_receiver_count(&self) -> usize {
        self.admin_events_tx.receiver_count()
    }

    pub(super) fn emit(&self, payload: Value) {
        let mut buf = lock_or_recover(&self.events_buf, "events_buf");
        let id = self.next_event_id.fetch_add(1, Ordering::Relaxed);
        let ev = AdminAgentEvent {
            id,
            ts_ms: now_ms(),
            turn: self.current_turn.load(Ordering::SeqCst),
            payload,
        };
        push_ring_event(&mut buf, ev.clone());
        let _ = self.events_tx.send(ev.clone());
        let _ = self.admin_events_tx.send(ev);
    }

    pub(super) fn emit_secret(&self, full: Value, redacted: Value) -> bool {
        if !self.cfg.policy.allow_token_create {
            return false;
        }
        let mut buf = lock_or_recover(&self.events_buf, "events_buf");
        let id = self.next_event_id.fetch_add(1, Ordering::Relaxed);
        let ts_ms = now_ms();
        let turn = self.current_turn.load(Ordering::SeqCst);
        let full_ev = AdminAgentEvent {
            id,
            ts_ms,
            turn,
            payload: full,
        };
        let redacted_ev = AdminAgentEvent {
            id,
            ts_ms,
            turn,
            payload: redacted,
        };
        push_ring_event(&mut buf, redacted_ev.clone());
        let _ = self.events_tx.send(redacted_ev);
        self.admin_events_tx.send(full_ev).is_ok()
    }

    /// Subscribes to the live SSE event stream for `level`, returning buffered events after `last_event_id`.
    ///
    /// Only `AdminLevel::Admin` receives plaintext `token_secret` events; `Viewer` and
    /// `Operator` receive redacted events.
    pub fn subscribe_for(
        &self,
        level: AdminLevel,
        last_event_id: Option<u64>,
    ) -> (Vec<AdminAgentEvent>, broadcast::Receiver<AdminAgentEvent>) {
        let buf = lock_or_recover(&self.events_buf, "events_buf");
        let rx = if level == AdminLevel::Admin {
            self.admin_events_tx.subscribe()
        } else {
            self.events_tx.subscribe()
        };
        let replay = match last_event_id {
            Some(since) => buf.iter().filter(|ev| ev.id > since).cloned().collect(),
            None => buf.iter().cloned().collect(),
        };
        (replay, rx)
    }

    /// Subscribes to the live SSE event stream (fail-safe `Viewer` stream), returning buffered
    /// events after `last_event_id`.
    pub fn subscribe(
        &self,
        last_event_id: Option<u64>,
    ) -> (Vec<AdminAgentEvent>, broadcast::Receiver<AdminAgentEvent>) {
        self.subscribe_for(AdminLevel::Viewer, last_event_id)
    }

    /// Returns a point-in-time status snapshot for the admin UI.
    pub fn status(&self) -> AdminAgentStatus {
        let busy = self.busy.load(Ordering::SeqCst);
        let snap = lock_or_recover(&self.status_state, "status_state");
        let pending = self
            .pending_approvals
            .lock()
            .expect("pending_approvals lock poisoned");
        let mut pending_views: Vec<PendingApprovalView> =
            pending.values().map(|entry| entry.view.clone()).collect();
        pending_views.sort_by(|a, b| a.req_id.cmp(&b.req_id));
        let started = self.turn_started_at_ms.load(Ordering::SeqCst);
        let turn_started_at_ms = if busy && started > 0 {
            Some(started)
        } else {
            None
        };
        AdminAgentStatus {
            busy,
            backend: snap.backend.to_string(),
            model: snap.models.current_model.clone(),
            reasoning: snap.models.current_reasoning.clone(),
            available_models: snap.models.available.clone(),
            available_reasoning: snap.models.available_reasoning.clone(),
            has_live_config: snap.models.has_config_options,
            pending_approvals: pending_views,
            turn_started_at_ms,
        }
    }

    /// Starts a background prompt turn on the Server Main Agent.
    pub async fn prompt(
        self: &Arc<Self>,
        text: impl Into<String>,
        backend: Option<BackendPreset>,
        model: Option<String>,
        reasoning: Option<String>,
        principal: AdminPrincipal,
    ) -> Result<()> {
        let text = text.into();
        if text.trim().is_empty() {
            bail!("prompt cannot be empty");
        }

        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            bail!("Admin agent is already running a turn");
        }
        *self
            .active_principal
            .lock()
            .expect("active_principal lock poisoned") = Some(principal);
        self.cancel_requested.store(false, Ordering::SeqCst);

        let requested_backend =
            backend.unwrap_or_else(|| lock_or_recover(&self.status_state, "status_state").backend);

        let active_backend = {
            let guard = self.session.lock().await;
            guard.as_ref().map(|s| s.backend)
        };
        if let Some(cur) = active_backend
            && cur != requested_backend
            && let Err(err) = self.reset_inner(false).await
        {
            self.busy.store(false, Ordering::SeqCst);
            return Err(err);
        }

        let turn_gen = self.turn_generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.current_turn.store(turn_gen, Ordering::SeqCst);
        self.turn_started_at_ms.store(now_ms(), Ordering::SeqCst);
        self.emit(json!({ "kind": "user", "text": text }));
        self.emit(json!({ "kind": "turn_start", "backend": requested_backend.to_string() }));
        let agent = Arc::clone(self);
        let handle = tokio::spawn(async move {
            agent
                .run_turn(turn_gen, text, requested_backend, model, reasoning)
                .await;
        });
        *lock_or_recover(&self.active_turn_abort, "active_turn_abort") =
            Some(handle.abort_handle());

        Ok(())
    }

    /// Requests cancellation of the currently active ACP turn and rejects pending approvals.
    pub async fn cancel(&self) -> Result<bool> {
        self.cancel_requested.store(true, Ordering::SeqCst);
        self.reject_all_pending_approvals(true);

        let target = {
            let guard = self.session.lock().await;
            guard
                .as_ref()
                .map(|s| (s.rpc.clone(), s.session_id.clone()))
        };
        let Some((rpc, session_id)) = target else {
            // A turn between two recovery attempts has no session but is still cancelled.
            return Ok(self.busy.load(Ordering::SeqCst));
        };

        let _ = rpc
            .notify("session/cancel", json!({ "sessionId": session_id }))
            .await;
        Ok(true)
    }

    /// Terminates any active ACP session, aborts any running turn, clears history, and emits `reset`.
    pub async fn reset(&self) -> Result<()> {
        self.reset_inner(true).await
    }

    /// Drops the idle ACP session so the next turn opens a fresh one. Unlike
    /// [`AdminAgent::reset`] it keeps the event buffer and emits nothing. No-op while busy.
    pub(crate) async fn recycle_session(&self) -> bool {
        let old = {
            let mut guard = self.session.lock().await;
            if self.busy.load(Ordering::SeqCst) {
                return false;
            }
            guard.take()
        };
        match old {
            Some(session) => {
                session.shutdown().await;
                true
            }
            None => false,
        }
    }

    pub(super) async fn reset_inner(&self, clear_busy: bool) -> Result<()> {
        self.turn_generation.fetch_add(1, Ordering::SeqCst);

        if let Some(abort_handle) =
            lock_or_recover(&self.active_turn_abort, "active_turn_abort").take()
        {
            abort_handle.abort();
        }

        self.session_epoch.fetch_add(1, Ordering::SeqCst);
        self.reject_all_pending_approvals(false);
        lock_or_recover(&self.attachments, "attachments").clear();

        let old_session = {
            let mut guard = self.session.lock().await;
            guard.take()
        };
        if let Some(sess) = old_session {
            sess.shutdown().await;
        }

        {
            let mut st = lock_or_recover(&self.status_state, "status_state");
            st.backend = self.cfg.default_backend;
            st.models = SessionModels::default();
        }

        {
            let mut buf = lock_or_recover(&self.events_buf, "events_buf");
            buf.clear();
        }

        self.turn_started_at_ms.store(0, Ordering::SeqCst);
        if clear_busy {
            self.busy.store(false, Ordering::SeqCst);
        }

        self.emit(json!({ "kind": "reset" }));
        Ok(())
    }

    pub(super) async fn run_turn(
        self: &Arc<Self>,
        turn_gen: u64,
        text: String,
        backend: BackendPreset,
        model: Option<String>,
        reasoning: Option<String>,
    ) {
        // Taken up front: every attempt replays them and none can leak into a later turn.
        let attachments = std::mem::take(&mut *lock_or_recover(&self.attachments, "attachments"));
        let input = TurnInput {
            backend,
            text: &text,
            model: model.as_deref(),
            reasoning: reasoning.as_deref(),
            attachments: &attachments,
        };
        let result = self.run_with_recovery(turn_gen, input).await;

        if self.turn_generation.load(Ordering::SeqCst) != turn_gen {
            return;
        }

        *lock_or_recover(&self.active_turn_abort, "active_turn_abort") = None;
        self.turn_started_at_ms.store(0, Ordering::SeqCst);
        self.busy.store(false, Ordering::SeqCst);

        match result {
            Ok(stop_reason) => {
                self.emit(json!({
                    "kind": "turn_done",
                    "ok": true,
                    "stop_reason": stop_reason,
                }));
            }
            Err(err) => {
                self.emit(json!({
                    "kind": "turn_done",
                    "ok": false,
                    "error": sanitize_for_boundary(&format!("{err:#}"), MAX_ERROR_BYTES),
                }));
            }
        }
    }

    /// One attempt. `note` precedes the request when it is replayed on a new session.
    pub(super) async fn run_turn_inner(
        self: &Arc<Self>,
        input: &TurnInput<'_>,
        note: Option<&str>,
        was_first: &mut bool,
    ) -> Result<String> {
        let TurnInput {
            backend,
            text,
            model: requested_model,
            reasoning: requested_reasoning,
            attachments,
        } = *input;
        let (rpc, session_id, is_first_turn) = self.ensure_session(backend).await?;
        *was_first = is_first_turn;

        if let Some(model) = requested_model.map(str::trim).filter(|s| !s.is_empty())
            && let Err(err) = self.apply_model(&rpc, &session_id, backend, model).await
        {
            self.emit(json!({
                "kind": "error",
                "text": sanitize_for_boundary(
                    &format!("Could not select model `{model}`: {err:#}"),
                    MAX_ERROR_BYTES,
                ),
            }));
        }

        if let Some(level) = requested_reasoning.map(str::trim).filter(|s| !s.is_empty())
            && let Err(err) = self.apply_reasoning(&rpc, &session_id, level).await
        {
            self.emit(json!({
                "kind": "error",
                "text": sanitize_for_boundary(
                    &format!("Could not select reasoning `{level}`: {err:#}"),
                    MAX_ERROR_BYTES,
                ),
            }));
        }

        let note = note.unwrap_or_default();
        let prompt_text = if is_first_turn {
            match self.main_hub() {
                Some(hub) => format!("{}{note}{text}", hub.preamble()),
                None => format!("{ADMIN_SYSTEM_DIRECTIVE}{note}{text}"),
            }
        } else {
            format!("{note}{text}")
        };

        let mut params = crate::acp::types::prompt_params(&session_id, &prompt_text);
        if let Some(blocks) = params.get_mut("prompt").and_then(Value::as_array_mut) {
            blocks.extend(attachments.iter().cloned());
        }
        // A cancel that arrived while the session was starting had nothing to notify.
        if self.cancel_requested.load(Ordering::SeqCst) {
            if is_first_turn {
                self.restore_first_turn().await;
            }
            return Ok("cancelled".to_string());
        }
        let res = rpc.request("session/prompt", params).await?;

        Ok(res
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string())
    }

    pub(super) async fn ensure_session(
        self: &Arc<Self>,
        backend: BackendPreset,
    ) -> Result<(RpcClient, String, bool)> {
        let mut guard = self.session.lock().await;
        if let Some(ref existing) = *guard {
            let is_first = existing.first_turn.swap(false, Ordering::SeqCst);
            return Ok((existing.rpc.clone(), existing.session_id.clone(), is_first));
        }

        let created = self.spawn_session(backend).await?;
        let is_first = created.first_turn.swap(false, Ordering::SeqCst);
        let rpc = created.rpc.clone();
        let session_id = created.session_id.clone();
        *guard = Some(created);
        Ok((rpc, session_id, is_first))
    }

    pub(super) async fn spawn_session(
        self: &Arc<Self>,
        backend: BackendPreset,
    ) -> Result<ActiveAdminSession> {
        let admin_dir = std::env::temp_dir().join("mini_harness_admin");
        std::fs::create_dir_all(&admin_dir).with_context(|| {
            format!(
                "failed to create neutral admin directory {}",
                admin_dir.display()
            )
        })?;

        let custom_cmd = if backend == BackendPreset::Custom || backend == self.cfg.default_backend
        {
            self.cfg.custom_cmd.as_deref()
        } else {
            None
        };
        let (program, args) = resolve_backend_command(backend, custom_cmd)?;

        let bridge_secret = random_hex_secure(24)?;
        let (bridge_addr, bridge_task) = self.spawn_admin_mcp_bridge(bridge_secret.clone()).await?;

        let mut cmd = Command::new(&program);
        cmd.args(&args)
            .current_dir(&admin_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env(ADMIN_BRIDGE_SECRET_ENV, &bridge_secret)
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                bridge_task.abort();
                return Err(err)
                    .with_context(|| format!("failed to spawn admin ACP agent `{program}`"));
            }
        };

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("failed to open admin ACP child stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("failed to open admin ACP child stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("failed to open admin ACP child stderr"))?;

        let stderr_tail = Arc::new(Mutex::new(VecDeque::<String>::with_capacity(
            STDERR_TAIL_LINES,
        )));
        let stderr_tail_clone = Arc::clone(&stderr_tail);
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let line = truncate_utf8_bytes(&line, STDERR_LINE_MAX_BYTES).to_string();
                let mut tail = lock_or_recover(&stderr_tail_clone, "admin ACP stderr");
                if tail.len() >= STDERR_TAIL_LINES {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
        });

        let (rpc, req_rx, notif_rx) = RpcClient::spawn(stdout, stdin);
        let mut tasks = self.spawn_acp_dispatcher(req_rx, notif_rx);
        tasks.push(bridge_task);
        tasks.push(stderr_task);

        let timeout_dur = startup_timeout(&program);
        let init_res = match tokio::time::timeout(
            timeout_dur,
            rpc.request("initialize", initialize_params_for(false)),
        )
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(err)) => {
                cleanup_failed_spawn(&mut child, tasks).await;
                return Err(anyhow!(
                    "admin ACP initialize failed for `{program}`: {err:#}"
                ));
            }
            Err(_) => {
                cleanup_failed_spawn(&mut child, tasks).await;
                return Err(anyhow!(
                    "admin ACP initialize timed out after {}s for `{program}`",
                    timeout_dur.as_secs()
                ));
            }
        };
        let prompt_capabilities = init_res
            .pointer("/agentCapabilities/promptCapabilities")
            .cloned()
            .unwrap_or(Value::Null);

        let exe =
            std::env::current_exe().context("failed to resolve current mini_harness executable")?;
        let exe_str = exe.to_string_lossy().into_owned();
        let mut mcp_args = vec![
            "admin-mcp".to_string(),
            "--connect".to_string(),
            bridge_addr,
        ];
        if !self.cfg.policy.allow_token_create {
            mcp_args.push("--telegram-safe".to_string());
        }
        if self.cfg.policy.enable_ask_human {
            mcp_args.push("--with-ask-human".to_string());
        }
        let mut mcp_env = vec![json!({
            "name": ADMIN_BRIDGE_SECRET_ENV,
            "value": bridge_secret,
        })];
        if self.cfg.policy.main_tools {
            mcp_env.push(json!({ "name": ADMIN_MCP_PROFILE_ENV, "value": "main" }));
        } else if self.admin.telegram_hub().is_some() {
            mcp_env.push(json!({ "name": ADMIN_MCP_TELEGRAM_ENV, "value": "1" }));
        }
        let mut mcp_server = mcp_server_stdio(ADMIN_MCP_SERVER_NAME, &exe_str, mcp_args);
        if let Some(obj) = mcp_server.as_object_mut() {
            obj.insert("env".to_string(), Value::Array(mcp_env));
        }

        let cwd_str = admin_dir.to_string_lossy().into_owned();
        let sess_res = match tokio::time::timeout(
            timeout_dur,
            rpc.request(
                "session/new",
                new_session_params_with_meta(
                    &cwd_str,
                    vec![mcp_server],
                    Some(strict_session_meta()),
                ),
            ),
        )
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(err)) => {
                cleanup_failed_spawn(&mut child, tasks).await;
                return Err(anyhow!(
                    "admin ACP session/new failed for `{program}`: {err:#}"
                ));
            }
            Err(_) => {
                cleanup_failed_spawn(&mut child, tasks).await;
                return Err(anyhow!(
                    "admin ACP session/new timed out after {}s for `{program}`",
                    timeout_dur.as_secs()
                ));
            }
        };

        let session_id = match sess_res.get("sessionId").and_then(Value::as_str) {
            Some(sid) if !sid.is_empty() => sid.to_string(),
            _ => {
                cleanup_failed_spawn(&mut child, tasks).await;
                bail!("admin ACP session/new response missing sessionId");
            }
        };

        let mut parsed_models = parse_session_models(&sess_res);
        if backend != BackendPreset::Custom {
            parsed_models.available =
                crate::backends::merge_models(parsed_models.available, backend);
        }
        {
            let mut st = lock_or_recover(&self.status_state, "status_state");
            st.backend = backend;
            st.models = parsed_models;
        }
        self.emit(json!({
            "kind": "config_updated",
            "status": self.status(),
        }));

        let conn_id = self.admin.fleet.next_conn_id();
        let (kill_tx, mut kill_rx) = watch::channel(false);
        let conn_guard = self.admin.registry.register(ConnEntry {
            conn_id,
            kind: ConnKind::AdminAgent,
            peer: "127.0.0.1:0".parse().expect("valid loopback addr"),
            token_id: "internal:admin-agent".to_string(),
            token_name: "Admin Agent".to_string(),
            connected_at: Instant::now(),
            kill: kill_tx,
        });

        let agent_for_kick = Arc::clone(self);
        let kick_task = tokio::spawn(async move {
            while kill_rx.changed().await.is_ok() {
                if *kill_rx.borrow() {
                    let _ = agent_for_kick.reset().await;
                    break;
                }
            }
        });
        tasks.push(kick_task);

        Ok(ActiveAdminSession {
            rpc,
            session_id,
            backend,
            first_turn: AtomicBool::new(true),
            child: Some(child),
            tasks,
            _conn_guard: conn_guard,
            prompt_capabilities,
            stderr_tail,
        })
    }
}
