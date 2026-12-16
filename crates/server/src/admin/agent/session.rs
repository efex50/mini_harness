use harness_agent::accounts::{self, AccountBackend, AccountLease, AccountStore, LaunchPlan};
use harness_core::error::sanitize_for_boundary;

use super::*;

const MAX_ERROR_BYTES: usize = 1024;
const STDERR_TAIL_LINES: usize = 20;
const STDERR_LINE_MAX_BYTES: usize = 512;

/// Clears `suppress_replay` on every exit path (normal return, error, or cancellation).
struct ReplaySuppressGuard<'a>(&'a AtomicBool);

impl<'a> ReplaySuppressGuard<'a> {
    fn activate(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for ReplaySuppressGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn plain_launch_plan(program: String, args: Vec<String>) -> LaunchPlan {
    LaunchPlan {
        label_program: program.clone(),
        label_args: args.clone(),
        program,
        args,
        env_set: Vec::new(),
        env_remove: Vec::new(),
    }
}

/// Resolves an isolated account launch plan for `backend`, honoring `settings.account_strategy`,
/// optional explicit `requested_account`, and `model_hint` (for per-group `agy` quota routing).
async fn prepare_account_launch(
    backend: BackendPreset,
    requested_account: Option<&str>,
    model_hint: Option<&str>,
    program: String,
    args: Vec<String>,
) -> Result<(LaunchPlan, Option<String>, Option<AccountLease>)> {
    if cfg!(test) {
        return Ok((
            plain_launch_plan(program, args),
            requested_account.map(str::to_string),
            None,
        ));
    }
    let Some(family) = AccountBackend::from_preset(backend) else {
        return Ok((plain_launch_plan(program, args), None, None));
    };
    let Ok(store) = AccountStore::open_default() else {
        return Ok((plain_launch_plan(program, args), None, None));
    };
    let strategy = crate::settings::load_settings().account_strategy;
    if strategy.uses_quota_refresh() && requested_account.is_none() {
        accounts::refresh_quota_cache(&store, family, family.quota_max_age()).await;
    }
    let selection = accounts::select(
        &store,
        backend,
        requested_account,
        model_hint,
        strategy,
        &[],
    )?;
    let plan = accounts::launch_plan(&store, selection.account.as_ref(), program, args).await?;
    let account_name = selection.account.map(|a| a.name);
    Ok((plan, account_name, selection.lease))
}

/// Records a quota cooldown for `account_name` when `detail` looks like a quota/rate-limit error.
pub(super) fn note_account_quota_failure(account_name: Option<&str>, detail: &str) {
    if cfg!(test) || !accounts::is_quota_error(detail) {
        return;
    }
    if let (Some(name), Ok(store)) = (account_name, AccountStore::open_default()) {
        accounts::note_failure(&store, name, detail);
    }
}

/// Attempts `session/load` when `persisted_session_id` is given and `init_res` advertises
/// `loadSession`, falling back cleanly to `session/new` otherwise. Returns
/// `(response_value, session_id, resumed)`.
pub(super) async fn try_load_or_new_session(
    rpc: &RpcClient,
    init_res: &Value,
    label_program: &str,
    cwd_str: &str,
    mcp_server: Value,
    timeout_dur: Duration,
    persisted_session_id: Option<&str>,
    suppress_replay: &AtomicBool,
) -> Result<(Value, String, bool)> {
    if let Some(saved_id) = persisted_session_id.filter(|s| !s.is_empty())
        && agent_supports_load_session(init_res)
    {
        let _guard = ReplaySuppressGuard::activate(suppress_replay);
        let load_attempt = tokio::time::timeout(
            timeout_dur,
            rpc.request(
                "session/load",
                load_session_params_with_meta(
                    saved_id,
                    cwd_str,
                    vec![mcp_server.clone()],
                    Some(strict_session_meta()),
                ),
            ),
        )
        .await;
        match load_attempt {
            Ok(Ok(load_res)) => {
                // Allow any in-flight historical replay notifications to drain while suppressed.
                tokio::task::yield_now().await;
                tokio::time::sleep(Duration::from_millis(25)).await;
                let session_id = load_res
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(saved_id)
                    .to_string();
                return Ok((load_res, session_id, true));
            }
            Ok(Err(err)) => {
                eprintln!(
                    "[admin-agent] session/load failed for `{label_program}` ({err:#}); falling back to session/new"
                );
            }
            Err(_) => {
                eprintln!(
                    "[admin-agent] session/load timed out after {}s for `{label_program}`; falling back to session/new",
                    timeout_dur.as_secs()
                );
            }
        }
    }

    let sess_res = match tokio::time::timeout(
        timeout_dur,
        rpc.request(
            "session/new",
            new_session_params_with_meta(cwd_str, vec![mcp_server], Some(strict_session_meta())),
        ),
    )
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(err)) => {
            return Err(anyhow!(
                "admin ACP session/new failed for `{label_program}`: {err:#}"
            ));
        }
        Err(_) => {
            return Err(anyhow!(
                "admin ACP session/new timed out after {}s for `{label_program}`",
                timeout_dur.as_secs()
            ));
        }
    };

    let session_id = match sess_res.get("sessionId").and_then(Value::as_str) {
        Some(sid) if !sid.is_empty() => sid.to_string(),
        _ => bail!("admin ACP session/new response missing sessionId"),
    };
    Ok((sess_res, session_id, false))
}

impl AdminAgent {
    /// Creates a new `AdminAgent` backed by `admin` and `cfg` with a fresh default inbox.
    pub fn new(admin: AdminCore, cfg: AdminAgentConfig) -> Arc<Self> {
        Self::new_with_inbox(
            admin,
            cfg,
            Arc::new(harness_core::inbox::AgentInbox::with_defaults()),
        )
    }

    /// Creates a new `AdminAgent` sharing an explicit `inbox` (used by `MainAgentHub` for
    /// persistent queued/steer inbox delivery).
    pub fn new_with_inbox(
        admin: AdminCore,
        cfg: AdminAgentConfig,
        inbox: Arc<harness_core::inbox::AgentInbox>,
    ) -> Arc<Self> {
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
            suppress_replay: AtomicBool::new(false),
            inbox,
        })
    }

    /// Shared inbox of this agent session (used for queued follow-ups and mid-turn steer).
    pub fn inbox(&self) -> Arc<harness_core::inbox::AgentInbox> {
        Arc::clone(&self.inbox)
    }

    #[cfg(test)]
    pub(crate) fn set_busy_for_test(&self, busy: bool) {
        self.busy.store(busy, Ordering::SeqCst);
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
            *guard = Some(self.spawn_session(backend, None, None).await?);
        }
        Ok(guard
            .as_ref()
            .map(|s| s.prompt_capabilities.clone())
            .unwrap_or(Value::Null))
    }

    /// Creates a Telegram-isolated `AdminAgent`,
    /// `seed_autoapprove_setting: false`, `autoapprove: false`, and `ask_human` enabled.
    pub fn new_for_telegram(admin: AdminCore, mut cfg: AdminAgentConfig) -> Arc<Self> {
        cfg.autoapprove = false;
        cfg.policy = AdminToolPolicy::telegram();
        Self::new(admin, cfg)
    }

    /// Number of active subscribers on the privileged `admin_events_tx` stream (Admin-level).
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

    #[cfg(test)]
    pub(crate) fn emit_for_test(&self, payload: Value) {
        self.emit(payload)
    }

    /// Subscribes to the live SSE event stream for `level`, returning buffered events after `last_event_id`.
    ///
    /// Only `AdminLevel::Admin` subscribes to the privileged stream; `Viewer` and `Operator`
    /// receive the redacted stream. No agent action emits plaintext secrets any more.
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
        self.prompt_with_account(text, backend, None, model, reasoning, principal)
            .await
    }

    /// Starts a background prompt turn with an optional pinned `account` (from `role_candidates.json`).
    pub async fn prompt_with_account(
        self: &Arc<Self>,
        text: impl Into<String>,
        backend: Option<BackendPreset>,
        account: Option<String>,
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
        // The principal is published only after any session switch below: `reset_inner` clears
        // provenance, so setting it first would leave the admitted turn without a principal.
        self.cancel_requested.store(false, Ordering::SeqCst);

        let requested_backend =
            backend.unwrap_or_else(|| lock_or_recover(&self.status_state, "status_state").backend);

        let active_target = {
            let guard = self.session.lock().await;
            guard.as_ref().map(|s| (s.backend, s.account_name.clone()))
        };
        let needs_session_switch = active_target.is_some_and(|(cur_backend, cur_account)| {
            cur_backend != requested_backend
                || account
                    .as_deref()
                    .is_some_and(|req| cur_account.as_deref() != Some(req))
        });
        if needs_session_switch {
            // The reset below wipes pending attachments; they belong to this prompt.
            let carried = std::mem::take(&mut *lock_or_recover(&self.attachments, "attachments"));
            let reset = self.reset_inner(false).await;
            *lock_or_recover(&self.attachments, "attachments") = carried;
            if let Err(err) = reset {
                *self
                    .active_principal
                    .lock()
                    .expect("active_principal lock poisoned") = None;
                self.busy.store(false, Ordering::SeqCst);
                return Err(err);
            }
        }

        let turn_gen = self.turn_generation.fetch_add(1, Ordering::SeqCst) + 1;
        *self
            .active_principal
            .lock()
            .expect("active_principal lock poisoned") = Some(principal);
        self.current_turn.store(turn_gen, Ordering::SeqCst);
        self.turn_started_at_ms.store(now_ms(), Ordering::SeqCst);
        self.emit(json!({ "kind": "user", "text": text }));
        self.emit(json!({ "kind": "turn_start", "backend": requested_backend.to_string() }));
        let agent = Arc::clone(self);
        let handle = tokio::spawn(async move {
            agent
                .run_turn(turn_gen, text, requested_backend, account, model, reasoning)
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
            let old = guard.take();
            if old.is_some() {
                // The dropped session's MCP bridge may still be connected; its captured epoch
                // must no longer match.
                self.session_epoch.fetch_add(1, Ordering::SeqCst);
            }
            old
        };
        if let Some(hub) = self.main_hub() {
            hub.clear_persisted_acp_session();
        }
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
        *self
            .active_principal
            .lock()
            .expect("active_principal lock poisoned") = None;
        self.reject_all_pending_approvals(false);
        lock_or_recover(&self.attachments, "attachments").clear();

        let old_session = {
            let mut guard = self.session.lock().await;
            guard.take()
        };
        if let Some(hub) = self.main_hub() {
            hub.clear_persisted_acp_session();
        }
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
        account: Option<String>,
        model: Option<String>,
        reasoning: Option<String>,
    ) {
        struct TurnFinalizeGuard<'a> {
            agent: &'a AdminAgent,
            turn_gen: u64,
            completed: bool,
        }

        impl Drop for TurnFinalizeGuard<'_> {
            fn drop(&mut self) {
                if !self.completed
                    && self.agent.turn_generation.load(Ordering::SeqCst) == self.turn_gen
                {
                    *self
                        .agent
                        .active_principal
                        .lock()
                        .expect("active_principal lock poisoned") = None;
                    *lock_or_recover(&self.agent.active_turn_abort, "active_turn_abort") = None;
                    self.agent.turn_started_at_ms.store(0, Ordering::SeqCst);
                    self.agent.busy.store(false, Ordering::SeqCst);
                    self.agent.emit(json!({
                        "kind": "turn_done",
                        "ok": false,
                        "error": "turn terminated unexpectedly",
                    }));
                }
            }
        }

        let mut guard = TurnFinalizeGuard {
            agent: self,
            turn_gen,
            completed: false,
        };

        // Taken up front: every attempt replays them and none can leak into a later turn.
        let attachments = std::mem::take(&mut *lock_or_recover(&self.attachments, "attachments"));
        let input = TurnInput {
            backend,
            account: account.as_deref(),
            text: &text,
            model: model.as_deref(),
            reasoning: reasoning.as_deref(),
            attachments: &attachments,
        };
        let result = self.run_with_recovery(turn_gen, input).await;

        guard.completed = true;

        if self.turn_generation.load(Ordering::SeqCst) != turn_gen {
            return;
        }

        *self
            .active_principal
            .lock()
            .expect("active_principal lock poisoned") = None;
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
            account: requested_account,
            text,
            model: requested_model,
            reasoning: requested_reasoning,
            attachments,
        } = *input;
        let (rpc, session_id, is_first_turn) = self
            .ensure_session(backend, requested_account, requested_model)
            .await?;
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
                None => {
                    let opts = AdminMcpOptions {
                        with_ask_human: self.cfg.policy.enable_ask_human,
                        ..AdminMcpOptions::default()
                    };
                    let directive =
                        render_admin_system_directive(opts, self.admin.telegram_hub().is_some());
                    format!("{directive}{note}{text}")
                }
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
        account: Option<&str>,
        model_hint: Option<&str>,
    ) -> Result<(RpcClient, String, bool)> {
        let mut guard = self.session.lock().await;
        // A live session whose bridge epoch no longer matches was invalidated by a concurrent
        // reset/recycle that has not removed it yet: never reuse it.
        if guard
            .as_ref()
            .is_some_and(|s| s.bridge_epoch != self.session_epoch.load(Ordering::SeqCst))
            && let Some(stale) = guard.take()
        {
            stale.shutdown().await;
        }
        if let Some(ref existing) = *guard {
            let is_first = existing.first_turn.swap(false, Ordering::SeqCst);
            return Ok((existing.rpc.clone(), existing.session_id.clone(), is_first));
        }

        let created = self.spawn_session(backend, account, model_hint).await?;
        let is_first = created.first_turn.swap(false, Ordering::SeqCst);
        let rpc = created.rpc.clone();
        let session_id = created.session_id.clone();
        *guard = Some(created);
        Ok((rpc, session_id, is_first))
    }

    /// Starts a new ACP session with its own MCP bridge. Every attempt gets a fresh, distinct
    /// `session_epoch` for its bridge, and a failed attempt bumps it again: an authenticated
    /// bridge connection can outlive its (aborted) listener, so neither a failed nor a replaced
    /// session's bridge may ever match the current epoch.
    pub(super) async fn spawn_session(
        self: &Arc<Self>,
        backend: BackendPreset,
        account: Option<&str>,
        model_hint: Option<&str>,
    ) -> Result<ActiveAdminSession> {
        let bridge_epoch = self.session_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let res = self
            .spawn_session_with_epoch(backend, account, model_hint, bridge_epoch)
            .await;
        if res.is_err() {
            self.session_epoch.fetch_add(1, Ordering::SeqCst);
        }
        res
    }

    async fn spawn_session_with_epoch(
        self: &Arc<Self>,
        backend: BackendPreset,
        account: Option<&str>,
        model_hint: Option<&str>,
        bridge_epoch: u64,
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
        let (plan, account_name, account_lease) =
            prepare_account_launch(backend, account, model_hint, program, args).await?;
        let label_program = plan.label_program.clone();

        let bridge_secret = random_hex_secure(24)?;
        let (bridge_addr, bridge_task) = self
            .spawn_admin_mcp_bridge(bridge_secret.clone(), bridge_epoch)
            .await?;

        let mut cmd = Command::new(&plan.program);
        cmd.args(&plan.args)
            .current_dir(&admin_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env(ADMIN_BRIDGE_SECRET_ENV, &bridge_secret)
            .kill_on_drop(true);
        for key in &plan.env_remove {
            cmd.env_remove(key);
        }
        for (key, value) in &plan.env_set {
            cmd.env(key, value);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                bridge_task.abort();
                return Err(err)
                    .with_context(|| format!("failed to spawn admin ACP agent `{label_program}`"));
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

        let timeout_dur = startup_timeout(&label_program);
        let init_res = match tokio::time::timeout(
            timeout_dur,
            rpc.request("initialize", initialize_params_for(false)),
        )
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(err)) => {
                cleanup_failed_spawn(&mut child, tasks).await;
                let msg = format!("admin ACP initialize failed for `{label_program}`: {err:#}");
                note_account_quota_failure(account_name.as_deref(), &msg);
                return Err(anyhow!(msg));
            }
            Err(_) => {
                cleanup_failed_spawn(&mut child, tasks).await;
                return Err(anyhow!(
                    "admin ACP initialize timed out after {}s for `{label_program}`",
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
        let backend_label = backend.to_string();
        let persisted = self.main_hub().and_then(|hub| {
            hub.load_persisted_acp_session(&backend_label, account_name.as_deref())
        });
        let (sess_res, session_id, resumed) = match try_load_or_new_session(
            &rpc,
            &init_res,
            &label_program,
            &cwd_str,
            mcp_server,
            timeout_dur,
            persisted.as_ref().map(|p| p.session_id.as_str()),
            &self.suppress_replay,
        )
        .await
        {
            Ok(res) => res,
            Err(err) => {
                cleanup_failed_spawn(&mut child, tasks).await;
                note_account_quota_failure(account_name.as_deref(), &format!("{err:#}"));
                return Err(err);
            }
        };

        if let Some(hub) = self.main_hub()
            && (!resumed
                || persisted
                    .as_ref()
                    .is_none_or(|p| p.session_id != session_id))
        {
            hub.save_persisted_acp_session(&session_id, &backend_label, account_name.as_deref());
        }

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
        let (token_id, token_name) = if self.cfg.policy.main_tools {
            (INTERNAL_MAIN_AGENT_TOKEN_ID, "Main Agent")
        } else {
            (INTERNAL_ADMIN_AGENT_TOKEN_ID, "Admin Agent")
        };
        let conn_guard = self.admin.registry.register(ConnEntry {
            conn_id,
            kind: ConnKind::AdminAgent,
            peer: "127.0.0.1:0".parse().expect("valid loopback addr"),
            token_id: token_id.to_string(),
            token_name: token_name.to_string(),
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
            account_name,
            bridge_epoch,
            _account_lease: account_lease,
            first_turn: AtomicBool::new(!resumed),
            child: Some(child),
            tasks,
            _conn_guard: conn_guard,
            prompt_capabilities,
            stderr_tail,
        })
    }

    pub(super) async fn session_process_exited(&self) -> bool {
        let mut guard = self.session.lock().await;
        guard.as_mut().is_some_and(|s| {
            s.child
                .as_mut()
                .is_some_and(|c| !matches!(c.try_wait(), Ok(None)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spawns a mock ACP JSON-RPC responder on an in-memory duplex stream.
    fn mock_rpc(
        handler: impl Fn(Value) -> Value + Send + 'static,
    ) -> (RpcClient, tokio::task::JoinHandle<()>) {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client_io);
        let (server_r, mut server_w) = tokio::io::split(server_io);
        let (rpc, _req_rx, _notif_rx) = RpcClient::spawn(client_r, client_w);
        let task = tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(req) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let resp = handler(req);
                let mut out = serde_json::to_string(&resp).expect("serialize response");
                out.push('\n');
                if server_w.write_all(out.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        (rpc, task)
    }

    #[tokio::test]
    async fn try_load_reuses_persisted_session_when_supported() {
        let methods = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&methods);
        let (rpc, task) = mock_rpc(move |req| {
            let id = req["id"].clone();
            let method = req["method"].as_str().unwrap_or("").to_string();
            seen.lock().unwrap().push(method.clone());
            match method.as_str() {
                "session/load" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "sessionId": req["params"]["sessionId"] },
                }),
                _ => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "unexpected method" },
                }),
            }
        });

        let init_res = json!({ "agentCapabilities": { "loadSession": true } });
        let suppress = AtomicBool::new(false);
        let (_, sid, resumed) = try_load_or_new_session(
            &rpc,
            &init_res,
            "agy",
            "/tmp",
            json!({}),
            Duration::from_secs(5),
            Some("persisted-sid-1"),
            &suppress,
        )
        .await
        .expect("session/load should succeed");

        assert!(resumed);
        assert_eq!(sid, "persisted-sid-1");
        assert!(!suppress.load(Ordering::SeqCst));
        assert_eq!(*methods.lock().unwrap(), vec!["session/load"]);
        task.abort();
    }

    #[tokio::test]
    async fn try_load_falls_back_to_session_new_when_unsupported() {
        let methods = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&methods);
        let (rpc, task) = mock_rpc(move |req| {
            let id = req["id"].clone();
            let method = req["method"].as_str().unwrap_or("").to_string();
            seen.lock().unwrap().push(method.clone());
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "sessionId": "fresh-sid-1" },
            })
        });

        let init_res = json!({ "agentCapabilities": { "loadSession": false } });
        let suppress = AtomicBool::new(false);
        let (_, sid, resumed) = try_load_or_new_session(
            &rpc,
            &init_res,
            "agy",
            "/tmp",
            json!({}),
            Duration::from_secs(5),
            Some("persisted-sid-1"),
            &suppress,
        )
        .await
        .expect("fallback session/new should succeed");

        assert!(!resumed);
        assert_eq!(sid, "fresh-sid-1");
        assert!(!suppress.load(Ordering::SeqCst));
        assert_eq!(*methods.lock().unwrap(), vec!["session/new"]);
        task.abort();
    }

    #[tokio::test]
    async fn try_load_falls_back_to_session_new_when_load_errors() {
        let methods = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&methods);
        let (rpc, task) = mock_rpc(move |req| {
            let id = req["id"].clone();
            let method = req["method"].as_str().unwrap_or("").to_string();
            seen.lock().unwrap().push(method.clone());
            match method.as_str() {
                "session/load" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32000, "message": "session not found" },
                }),
                "session/new" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "sessionId": "fresh-sid-2" },
                }),
                _ => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "unexpected method" },
                }),
            }
        });

        let init_res = json!({ "agentCapabilities": { "loadSession": true } });
        let suppress = AtomicBool::new(false);
        let (_, sid, resumed) = try_load_or_new_session(
            &rpc,
            &init_res,
            "agy",
            "/tmp",
            json!({}),
            Duration::from_secs(5),
            Some("stale-sid"),
            &suppress,
        )
        .await
        .expect("fallback session/new should succeed after load failure");

        assert!(!resumed);
        assert_eq!(sid, "fresh-sid-2");
        assert!(!suppress.load(Ordering::SeqCst));
        assert_eq!(
            *methods.lock().unwrap(),
            vec!["session/load", "session/new"]
        );
        task.abort();
    }

    fn test_agent() -> Arc<AdminAgent> {
        let state = Arc::new(crate::fleet::server::FleetState::new(
            crate::fleet::proto::FleetServerConfig::default(),
            None,
        ));
        AdminAgent::new(
            state.admin_core(),
            AdminAgentConfig {
                default_backend: BackendPreset::Custom,
                custom_cmd: Some("cat".to_string()),
                fleet_addr: "127.0.0.1:1".to_string(),
                fleet_tls: None,
                ..AdminAgentConfig::default()
            },
        )
    }

    /// Installs an inert ACP session (no child process) tagged with `bridge_epoch`.
    async fn install_fake_session(
        agent: &Arc<AdminAgent>,
        backend: BackendPreset,
        bridge_epoch: u64,
    ) {
        let (rpc, _task) =
            mock_rpc(|req| json!({ "jsonrpc": "2.0", "id": req["id"], "result": {} }));
        let (kill_tx, _kill_rx) = watch::channel(false);
        let conn_guard = agent.admin.registry.register(ConnEntry {
            conn_id: agent.admin.fleet.next_conn_id(),
            kind: ConnKind::AdminAgent,
            peer: "127.0.0.1:0".parse().expect("valid loopback addr"),
            token_id: INTERNAL_ADMIN_AGENT_TOKEN_ID.to_string(),
            token_name: "Admin Agent".to_string(),
            connected_at: Instant::now(),
            kill: kill_tx,
        });
        *agent.session.lock().await = Some(ActiveAdminSession {
            rpc,
            session_id: "fake-session".to_string(),
            backend,
            account_name: None,
            bridge_epoch,
            _account_lease: None,
            first_turn: AtomicBool::new(false),
            child: None,
            tasks: Vec::new(),
            _conn_guard: conn_guard,
            prompt_capabilities: Value::Null,
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
        });
    }

    fn real_principal(level: AdminLevel) -> AdminPrincipal {
        AdminPrincipal {
            level,
            token_id: "tk_session_test".to_string(),
            token_name: "session-test".to_string(),
        }
    }

    #[tokio::test]
    async fn prompt_after_session_switch_keeps_the_initiating_principal() {
        let agent = test_agent();
        install_fake_session(
            &agent,
            BackendPreset::Claude,
            agent.session_epoch.load(Ordering::SeqCst),
        )
        .await;
        let epoch_before = agent.session_epoch.load(Ordering::SeqCst);
        let generation_before = agent.turn_generation.load(Ordering::SeqCst);

        // Requested backend differs from the live session: the prompt resets it first.
        let principal = real_principal(AdminLevel::Operator);
        agent
            .prompt_with_account(
                "switch backends",
                Some(BackendPreset::Custom),
                None,
                None,
                None,
                principal.clone(),
            )
            .await
            .expect("prompt admitted");

        assert!(
            agent.session_epoch.load(Ordering::SeqCst) > epoch_before,
            "the switch must invalidate the old session"
        );
        assert!(agent.turn_generation.load(Ordering::SeqCst) > generation_before);
        assert_eq!(
            agent.active_principal_snapshot(),
            Some(principal),
            "the reset must not erase the principal of the turn it admits"
        );
        assert!(agent.worker_authority().is_ok());

        agent.reset().await.expect("reset");
        assert!(agent.active_principal_snapshot().is_none());
        assert!(agent.worker_authority().is_err());
    }

    #[tokio::test]
    async fn prompt_without_a_session_switch_records_the_principal() {
        let agent = test_agent();
        let principal = real_principal(AdminLevel::Admin);
        agent
            .prompt("plain turn", None, None, None, principal.clone())
            .await
            .expect("prompt admitted");
        assert_eq!(agent.active_principal_snapshot(), Some(principal));
        agent.reset().await.expect("reset");
    }

    #[tokio::test]
    async fn recycle_session_invalidates_the_old_bridge_epoch() {
        let agent = test_agent();
        let bridge_epoch = agent.session_epoch.load(Ordering::SeqCst);
        install_fake_session(&agent, BackendPreset::Custom, bridge_epoch).await;

        // A busy agent keeps its session and its epoch.
        agent.set_busy_for_test(true);
        assert!(!agent.recycle_session().await);
        assert_eq!(agent.session_epoch.load(Ordering::SeqCst), bridge_epoch);
        agent.set_busy_for_test(false);

        assert!(agent.recycle_session().await);
        assert_ne!(
            agent.session_epoch.load(Ordering::SeqCst),
            bridge_epoch,
            "a bridge spawned for the recycled session must now be stale"
        );
        assert!(agent.session.lock().await.is_none());
        // Nothing to recycle: the epoch stays put.
        let epoch = agent.session_epoch.load(Ordering::SeqCst);
        assert!(!agent.recycle_session().await);
        assert_eq!(agent.session_epoch.load(Ordering::SeqCst), epoch);
    }

    #[tokio::test]
    async fn every_spawn_attempt_gets_a_distinct_epoch_even_when_startup_fails() {
        let state = Arc::new(crate::fleet::server::FleetState::new(
            crate::fleet::proto::FleetServerConfig::default(),
            None,
        ));
        let agent = AdminAgent::new(
            state.admin_core(),
            AdminAgentConfig {
                default_backend: BackendPreset::Custom,
                custom_cmd: Some("/nonexistent/mini-harness-no-such-agent".to_string()),
                fleet_addr: "127.0.0.1:1".to_string(),
                fleet_tls: None,
                ..AdminAgentConfig::default()
            },
        );
        let mut seen = vec![agent.session_epoch.load(Ordering::SeqCst)];
        for _ in 0..2 {
            let res = agent.spawn_session(BackendPreset::Custom, None, None).await;
            assert!(res.is_err(), "the agent binary does not exist");
            let now = agent.session_epoch.load(Ordering::SeqCst);
            // One bump for the attempt's bridge, one more for its failure: whatever bridge
            // that attempt left behind cannot match the current epoch.
            assert!(now >= seen.last().unwrap() + 2, "{seen:?} -> {now}");
            seen.push(now);
        }
        assert!(agent.session.lock().await.is_none());
    }

    #[tokio::test]
    async fn reset_invalidates_the_session_and_clears_provenance() {
        let agent = test_agent();
        let bridge_epoch = agent.session_epoch.load(Ordering::SeqCst);
        install_fake_session(&agent, BackendPreset::Custom, bridge_epoch).await;
        agent.set_active_principal_for_test(real_principal(AdminLevel::Admin));

        agent.reset().await.expect("reset");
        assert_ne!(agent.session_epoch.load(Ordering::SeqCst), bridge_epoch);
        assert!(agent.session.lock().await.is_none());
        assert!(agent.active_principal_snapshot().is_none());
    }
}
