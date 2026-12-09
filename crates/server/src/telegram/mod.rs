//! Telegram Bot API bridge (`TelegramHub`): outbound alert fan-out, long-polling or
//! webhook update ingestion, fail-closed Admin/Notify RBAC, isolated agent session pool,
//! and interactive approval / `ask_human` resolution.

mod accounts;
pub mod auth;
pub mod client;
pub mod config;
pub mod dispatch;
pub mod interact;
pub mod media;
pub mod notify;
pub mod poller;
pub mod ratelimit;
pub mod render;
pub mod session;
pub mod state;
#[cfg(test)]
mod tests;
pub mod types;
mod update_cmd;

use std::net::IpAddr;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::admin::agent::{AdminAgent, AdminAgentConfig};
use crate::fleet::AdminCore;
use crate::fleet::audit::AuditActor;
use crate::fleet::events::FleetEvent;
use crate::fleet::proto::constant_time_eq;
use crate::fleet::store_util::now_unix;
use crate::fleet::tokens::AdminLevel;
use crate::telegram::auth::{InboundRateLimiter, resolve_principal};
use crate::telegram::client::{BotToken, TelegramClient, TelegramError};
use crate::telegram::config::{
    ChatRole, TelegramChatRule, TelegramConfig, TelegramMode, TelegramRuntimeSettings,
    TelegramUserRule, TokenSource, validate_and_normalize_chats, validate_approval_ttl,
    validate_max_sessions, validate_users,
};
use crate::telegram::dispatch::handle_authorized_update;
use crate::telegram::interact::{
    AskError, ExternalTarget, HumanAnswer, InteractionKind, InteractionStore, PendingInteraction,
    SWEEP_INTERVAL,
};
use crate::telegram::notify::{
    AlertCoalescer, approval_allowed_users, chat_allows_approval_buttons, chat_subscribes_to,
    coalesce_key_for, fleet_event_name, format_fleet_event_html,
};
use crate::telegram::poller::run_poller;
use crate::telegram::ratelimit::OutboundRateLimiter;
use crate::telegram::render::{RenderedOutput, escape_html, render_text, safe_html};
use crate::telegram::session::SessionPool;
use crate::telegram::state::{PollerLock, UpdateStateStore};
use crate::telegram::types::{BotCommand, InlineKeyboardMarkup, Message, Update};

const UPDATE_CHANNEL_CAP: usize = 128;
/// Largest free-form text accepted by [`TelegramHub::notify_text`].
pub const MAX_NOTIFY_TEXT_BYTES: usize = 16 * 1024;

/// Minimal menu synced at startup.
fn default_commands() -> Vec<BotCommand> {
    vec![
        BotCommand::new("status", "Fleet and agent status"),
        BotCommand::new("approvals", "Pending approvals"),
        BotCommand::new("cancel", "Cancel the running turn"),
        BotCommand::new("mode", "Main agent ve proje izin modlarini gor/degistir"),
        BotCommand::new("accounts", "Manage accounts, quota and usage"),
    ]
}

/// Target selector for [`TelegramHub::notify`] and [`TelegramHub::ask`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Specific chat (and optional forum topic thread).
    Chat {
        chat_id: i64,
        thread_id: Option<i64>,
    },
    /// All allowlisted `Admin` chats with `approvals = true`.
    ApprovalAdmins,
    /// All configured chats subscribed to an event.
    AllSubscribed,
}

/// Metrics counters exposed via `GET /api/telegram`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TelegramMetricsSnapshot {
    pub updates_received: u64,
    pub updates_denied: u64,
    pub messages_sent: u64,
    pub alerts_emitted: u64,
    pub alerts_coalesced: u64,
    pub conflicts_409: u64,
    pub rate_limits_429: u64,
    pub poll_errors: u64,
    pub webhook_accepted: u64,
    pub webhook_denied: u64,
    pub active_sessions: usize,
    pub pending_interactions: usize,
}

#[derive(Default)]
struct Metrics {
    updates_received: AtomicU64,
    updates_denied: AtomicU64,
    messages_sent: AtomicU64,
    alerts_emitted: AtomicU64,
    alerts_coalesced: AtomicU64,
    conflicts_409: AtomicU64,
    rate_limits_429: AtomicU64,
    poll_errors: AtomicU64,
    webhook_accepted: AtomicU64,
    webhook_denied: AtomicU64,
}

/// Non-secret update payload accepted by `PUT /api/telegram`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramRuntimePatch {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub users: Option<Vec<TelegramUserRule>>,
    #[serde(default)]
    pub chats: Option<Vec<TelegramChatRule>>,
    #[serde(default)]
    pub max_sessions: Option<usize>,
    #[serde(default)]
    pub approval_ttl_secs: Option<u64>,
}

/// Result of ingesting a `POST /telegram/webhook/<id>` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookIngestResult {
    Accepted,
    NotWebhookMode,
    Unauthorized,
    QueueFull,
    BadPayload,
}

/// Live Telegram Bot API bridge attached to the server.
pub struct TelegramHub {
    pub(crate) core: AdminCore,
    config: RwLock<TelegramConfig>,
    client: Option<TelegramClient>,
    rate_limiter: OutboundRateLimiter,
    inbound_limiter: InboundRateLimiter,
    pub(crate) interactions: Arc<InteractionStore>,
    pub(crate) sessions: Arc<SessionPool>,
    /// In-flight `/accounts add` login processes awaiting a pasted code.
    pub(crate) pending_logins: Arc<accounts::PendingLogins>,
    coalescer: AlertCoalescer,
    web_agent: RwLock<Option<Arc<AdminAgent>>>,
    bot_id: AtomicI64,
    bot_username: RwLock<Option<String>>,
    update_tx: mpsc::Sender<Update>,
    webhook_dedup: Mutex<state::UpdateDedupRing>,
    metrics: Arc<Metrics>,
    shutdown_tx: watch::Sender<bool>,
    _poller_lock: Mutex<Option<PollerLock>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl TelegramHub {
    /// Validates `cfg`, optionally acquires the poller singleton `flock`, and spawns the
    /// background dispatcher, alert fan-out subscriber, expiry sweeper, and (in `Poll` mode)
    /// long-poller tasks.
    ///
    /// Security invariant (D4): NEVER subscribes to `web_agent`'s `admin_events_tx`.
    pub fn spawn(
        mut cfg: TelegramConfig,
        core: AdminCore,
        agent_cfg: AdminAgentConfig,
        web_agent: Option<Arc<AdminAgent>>,
    ) -> anyhow::Result<Arc<Self>> {
        cfg.validate_and_normalize()?;

        let client = if let Some(ref raw_token) = cfg.bot_token {
            Some(TelegramClient::new(
                BotToken::new(raw_token.clone())?,
                Some(cfg.api_base.clone()),
            )?)
        } else {
            None
        };

        let poller_lock = if cfg.enabled && cfg.mode == TelegramMode::Poll {
            match cfg.data_dir.as_deref() {
                Some(dir) => Some(PollerLock::acquire(dir)?),
                None => None,
            }
        } else {
            None
        };

        let state_store = if cfg.enabled && cfg.mode == TelegramMode::Poll {
            Some(UpdateStateStore::open(cfg.data_dir.as_deref())?)
        } else {
            None
        };

        let (update_tx, update_rx) = mpsc::channel(UPDATE_CHANNEL_CAP);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let sessions = Arc::new(SessionPool::new(core.clone(), agent_cfg, cfg.max_sessions));
        let coalescer = AlertCoalescer::new(Duration::from_secs(cfg.coalesce_window_secs));

        let hub = Arc::new(Self {
            core: core.clone(),
            config: RwLock::new(cfg.clone()),
            client: client.clone(),
            rate_limiter: OutboundRateLimiter::new(),
            inbound_limiter: InboundRateLimiter::default(),
            interactions: Arc::new(InteractionStore::new()),
            sessions,
            pending_logins: Arc::new(accounts::PendingLogins::default()),
            coalescer,
            web_agent: RwLock::new(web_agent.clone()),
            bot_id: AtomicI64::new(0),
            bot_username: RwLock::new(None),
            update_tx: update_tx.clone(),
            webhook_dedup: Mutex::new(state::UpdateDedupRing::new(state::DEDUP_RING_CAPACITY)),
            metrics: Arc::new(Metrics::default()),
            shutdown_tx,
            _poller_lock: Mutex::new(poller_lock),
            tasks: Mutex::new(Vec::new()),
        });

        let mut spawned = Vec::new();

        // 1. Resolve bot identity (`getMe`) in background if client configured.
        if let Some(cli) = client.clone()
            && cfg.enabled
        {
            let hub_me = Arc::clone(&hub);
            spawned.push(tokio::spawn(async move {
                if let Ok(me) = cli.get_me().await {
                    hub_me.set_bot_identity(me.id, me.username);
                    // Best-effort: a failing `setMyCommands` never affects the bridge.
                    if let Err(err) = cli.set_my_commands(&default_commands()).await {
                        eprintln!("[telegram] could not sync the command menu: {err}");
                    }
                }
            }));
        }

        // 2. Inbound update dispatcher loop (shared by Poll and Webhook modes).
        {
            let hub_disp = Arc::clone(&hub);
            let mut rx = update_rx;
            let mut sd = shutdown_rx.clone();
            spawned.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = sd.changed() => {
                            if *sd.borrow() {
                                break;
                            }
                        }
                        maybe_upd = rx.recv() => {
                            let Some(upd) = maybe_upd else { break; };
                            hub_disp.process_inbound_update(upd).await;
                        }
                    }
                }
            }));
        }

        // 3. FleetEvent subscriber (alerts + approval buttons + Web UI sync).
        {
            let hub_ev = Arc::clone(&hub);
            let mut fleet_rx = core.subscribe_fleet_events();
            let mut sd = shutdown_rx.clone();
            spawned.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = sd.changed() => {
                            if *sd.borrow() {
                                break;
                            }
                        }
                        res = fleet_rx.recv() => {
                            match res {
                                Ok(ev) => hub_ev.handle_fleet_event(ev).await,
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    }
                }
            }));
        }

        // 4. Web AdminAgent redacted `events_tx` subscriber ONLY for approval sync (NEVER `admin_events_tx`).
        if let Some(wa) = web_agent {
            let hub_wa = Arc::clone(&hub);
            spawned.push(hub_wa.spawn_web_agent_sync_task(wa, shutdown_rx.clone()));
        }

        // 5. 10-second expiry sweeper for pending interactions.
        {
            let hub_sweep = Arc::clone(&hub);
            let mut sd = shutdown_rx.clone();
            spawned.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(SWEEP_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = sd.changed() => {
                            if *sd.borrow() {
                                break;
                            }
                        }
                        _ = tick.tick() => {
                            media::sweep(&media::media_dir(hub_sweep.config().data_dir.as_deref()));
                            hub_sweep.sweep_expired_interactions().await;
                        }
                    }
                }
            }));
        }

        // 6. Long-poller task in Poll mode when enabled.
        if cfg.enabled
            && cfg.mode == TelegramMode::Poll
            && let (Some(cli), Some(st)) = (client, state_store)
        {
            let metrics_c = Arc::clone(&hub.metrics);
            let metrics_e = Arc::clone(&hub.metrics);
            let poll_timeout = cfg.poll_timeout_secs;
            let sd = shutdown_rx.clone();
            spawned.push(tokio::spawn(async move {
                run_poller(
                    cli,
                    st,
                    poll_timeout,
                    update_tx,
                    sd,
                    Arc::new(move || {
                        metrics_c.conflicts_409.fetch_add(1, Ordering::Relaxed);
                    }),
                    Arc::new(move || {
                        metrics_e.poll_errors.fetch_add(1, Ordering::Relaxed);
                    }),
                )
                .await;
            }));
        }

        *hub.tasks.lock().expect("tasks lock poisoned") = spawned;
        Ok(hub)
    }

    fn spawn_web_agent_sync_task(
        self: &Arc<Self>,
        web_agent: Arc<AdminAgent>,
        mut sd: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        let hub = Arc::clone(self);
        // SECURITY INVARIANT (D4): `subscribe(None)` subscribes ONLY to redacted `events_tx`!
        let (_replay, mut rx) = web_agent.subscribe(None);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = sd.changed() => {
                        if *sd.borrow() {
                            break;
                        }
                    }
                    ev = rx.recv() => {
                        match ev {
                            Ok(ev) => {
                                if ev.payload.get("kind").and_then(|v| v.as_str()) == Some("approval_resolved")
                                    && let Some(req_id) = ev.payload.get("req_id").and_then(|v| v.as_str())
                                {
                                    let allowed = ev.payload.get("allowed").and_then(|v| v.as_bool()).unwrap_or(false);
                                    let by = ev.payload.get("by").and_then(|v| v.as_str()).unwrap_or("admin");
                                    let source = ev.payload.get("source").and_then(|v| v.as_str()).unwrap_or("web");
                                    hub.sync_external_resolution(
                                        ExternalTarget::AgentApproval(req_id),
                                        allowed,
                                        by,
                                        source,
                                    ).await;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        })
    }

    /// Attaches the web UI's `AdminAgent` after construction so `/approvals` and approval sync
    /// observe its redacted `events_tx` stream (never `admin_events_tx`).
    pub fn attach_web_agent(self: &Arc<Self>, web_agent: Arc<AdminAgent>) {
        let mut slot = self.web_agent.write().expect("web_agent lock poisoned");
        if slot.is_some() {
            return;
        }
        *slot = Some(Arc::clone(&web_agent));
        drop(slot);
        let task = self.spawn_web_agent_sync_task(web_agent, self.shutdown_tx.subscribe());
        self.tasks.lock().expect("tasks lock poisoned").push(task);
    }

    pub fn web_agent(&self) -> Option<Arc<AdminAgent>> {
        self.web_agent
            .read()
            .expect("web_agent lock poisoned")
            .clone()
    }

    pub fn set_bot_identity(&self, id: i64, username: Option<String>) {
        self.bot_id.store(id, Ordering::SeqCst);
        *self
            .bot_username
            .write()
            .expect("bot_username lock poisoned") = username;
    }

    pub fn bot_id(&self) -> Option<i64> {
        let id = self.bot_id.load(Ordering::SeqCst);
        (id > 0).then_some(id)
    }

    pub fn bot_username(&self) -> Option<String> {
        self.bot_username
            .read()
            .expect("bot_username lock poisoned")
            .clone()
    }

    /// Snapshot of the live configuration.
    pub fn config(&self) -> TelegramConfig {
        self.config.read().expect("config lock poisoned").clone()
    }

    pub(crate) fn client(&self) -> Option<&TelegramClient> {
        self.client.as_ref()
    }

    pub fn token_str(&self) -> Option<&str> {
        self.client.as_ref().map(TelegramClient::token_str)
    }

    pub fn safe_html(&self, text: &str) -> String {
        safe_html(text, self.token_str())
    }

    pub fn approval_ttl_secs(&self) -> u64 {
        self.config
            .read()
            .expect("config lock poisoned")
            .approval_ttl_secs
    }

    pub fn allowed_users_for_chat(&self, chat_id: i64, thread_id: Option<i64>) -> Vec<i64> {
        let cfg = self.config.read().expect("config lock poisoned");
        match cfg.find_chat(chat_id, thread_id) {
            Some(chat) => approval_allowed_users(chat, &cfg),
            None => Vec::new(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.config.read().expect("config lock poisoned").enabled
    }

    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        let tasks: Vec<JoinHandle<()>> = {
            let mut guard = self.tasks.lock().expect("tasks lock poisoned");
            guard.drain(..).collect()
        };
        for task in tasks {
            task.abort();
        }
        self.sessions.shutdown().await;
        // Release flock.
        let _ = self._poller_lock.lock().expect("lock poisoned").take();
    }

    /// Processes a single inbound update through the fail-closed auth gate and dispatcher.
    pub async fn process_inbound_update(self: &Arc<Self>, update: Update) {
        self.metrics
            .updates_received
            .fetch_add(1, Ordering::Relaxed);
        let cfg_snapshot = self.config.read().expect("config lock poisoned").clone();
        if !cfg_snapshot.enabled {
            return;
        }
        let Some(principal) = resolve_principal(
            &update,
            self.bot_id(),
            &cfg_snapshot,
            &self.core.audit,
            &self.inbound_limiter,
        ) else {
            self.metrics.updates_denied.fetch_add(1, Ordering::Relaxed);
            return;
        };
        handle_authorized_update(self, update, principal).await;
    }

    /// Handles `POST /telegram/webhook/<id>` with constant-time path and secret checks.
    pub fn webhook_ingest(
        &self,
        path_id: &str,
        secret_header: Option<&str>,
        body: &[u8],
        peer_ip: IpAddr,
    ) -> WebhookIngestResult {
        let cfg = self.config.read().expect("config lock poisoned").clone();
        if !cfg.enabled || cfg.mode != TelegramMode::Webhook {
            return WebhookIngestResult::NotWebhookMode;
        }
        let Some(expected_path) = cfg.webhook_path_id.as_deref() else {
            return WebhookIngestResult::NotWebhookMode;
        };
        let Some(expected_secret) = cfg.webhook_secret.as_deref() else {
            return WebhookIngestResult::NotWebhookMode;
        };

        let path_ok = constant_time_eq(path_id.as_bytes(), expected_path.as_bytes());
        let secret_ok = secret_header
            .map(|h| constant_time_eq(h.as_bytes(), expected_secret.as_bytes()))
            .unwrap_or(false);

        if !path_ok || !secret_ok {
            self.metrics.webhook_denied.fetch_add(1, Ordering::Relaxed);
            self.core.audit.denied_coalesced(
                "tg.webhook_denied",
                AuditActor::new("telegram").peer_str(peer_ip.to_string()),
                peer_ip,
                json!({ "path_ok": path_ok, "secret_present": secret_header.is_some() }),
                "invalid webhook path or secret token",
            );
            return WebhookIngestResult::Unauthorized;
        }

        let update: Update = match serde_json::from_slice(body) {
            Ok(u) => u,
            Err(_) => return WebhookIngestResult::BadPayload,
        };

        // Deduplicate webhook redeliveries.
        {
            let mut dedup = self
                .webhook_dedup
                .lock()
                .expect("webhook_dedup lock poisoned");
            if !dedup.mark_if_new(update.update_id) {
                self.metrics
                    .webhook_accepted
                    .fetch_add(1, Ordering::Relaxed);
                return WebhookIngestResult::Accepted;
            }
        }

        match self.update_tx.try_send(update) {
            Ok(()) => {
                self.metrics
                    .webhook_accepted
                    .fetch_add(1, Ordering::Relaxed);
                WebhookIngestResult::Accepted
            }
            Err(_) => WebhookIngestResult::QueueFull,
        }
    }

    /// Fans out a [`FleetEvent`] to configured chats (or synchronizes external resolutions).
    pub async fn handle_fleet_event(&self, ev: FleetEvent) {
        match &ev {
            FleetEvent::WorkerApprovalResolved {
                approval_id,
                allowed,
                by,
                source,
                ..
            } => {
                self.sync_external_resolution(
                    ExternalTarget::WorkerApproval(approval_id),
                    *allowed,
                    by,
                    source,
                )
                .await;
                return;
            }
            FleetEvent::EnrollmentResolved {
                worker_id,
                approved,
                by,
            } => {
                self.sync_external_resolution(
                    ExternalTarget::Enrollment(worker_id),
                    *approved,
                    by,
                    "web",
                )
                .await;
                return;
            }
            FleetEvent::ProvisionResolved {
                id,
                approved,
                by,
                source,
            } => {
                self.sync_external_resolution(ExternalTarget::Provision(id), *approved, by, source)
                    .await;
                return;
            }
            FleetEvent::PairingResolved {
                pair_id,
                approved,
                by,
                source,
                ..
            } => {
                self.sync_external_resolution(
                    ExternalTarget::Pairing(pair_id),
                    *approved,
                    by,
                    source,
                )
                .await;
                return;
            }
            _ => {}
        }

        self.notify(Target::AllSubscribed, &ev).await;
    }

    /// Sends an event notification to `target` respecting coalescing, chat event filters, and
    /// strict Admin-only approval button rules.
    pub async fn notify(&self, target: Target, ev: &FleetEvent) {
        let cfg = self.config.read().expect("config lock poisoned").clone();
        if !cfg.enabled || self.client.is_none() {
            return;
        }

        let prior_suppressed = if let Some(key) = coalesce_key_for(ev) {
            match self.coalescer.should_emit(key) {
                Some(suppressed) => suppressed,
                None => {
                    self.metrics
                        .alerts_coalesced
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
        } else {
            0
        };

        let event_name = fleet_event_name(ev);
        let html = format_fleet_event_html(ev, self.token_str(), prior_suppressed);
        let mut chats = select_target_chats(&cfg, &target, Some(event_name));
        let mut ttl = Duration::from_secs(cfg.approval_ttl_secs);
        if let FleetEvent::ProvisionRequested { expires_at, .. } = ev {
            // A pending request needs a human: approval chats get it whatever their filter,
            // and the buttons live as long as the request.
            ttl = Duration::from_secs(expires_at.saturating_sub(now_unix()));
            for chat in cfg.chats.iter().filter(|c| chat_allows_approval_buttons(c)) {
                if !chats
                    .iter()
                    .any(|c| c.id == chat.id && c.thread_id == chat.thread_id)
                {
                    chats.push(chat.clone());
                }
            }
        }

        for chat in chats {
            let attach_buttons = chat_allows_approval_buttons(&chat)
                && matches!(
                    ev,
                    FleetEvent::WorkerApprovalRequested { .. }
                        | FleetEvent::EnrollmentPending { .. }
                        | FleetEvent::PairingPending { .. }
                        | FleetEvent::ProvisionRequested { .. }
                );
            if attach_buttons {
                let allowed_users = approval_allowed_users(&chat, &cfg);
                if allowed_users.is_empty() {
                    let _ = self
                        .send_html(chat.id, chat.thread_id, None, html.clone(), None)
                        .await;
                    continue;
                }
                let nonce = InteractionStore::generate_nonce();
                let kb = InteractionStore::approve_deny_keyboard(&nonce);
                if let Ok(sent) = self
                    .send_html(chat.id, chat.thread_id, None, html.clone(), Some(kb))
                    .await
                {
                    let kind = match ev {
                        FleetEvent::WorkerApprovalRequested {
                            approval_id,
                            worker_id,
                            title,
                            ..
                        } => InteractionKind::WorkerApproval {
                            approval_id: approval_id.clone(),
                            worker_id: worker_id.clone(),
                            title: title.clone(),
                        },
                        FleetEvent::EnrollmentPending { worker_id, .. } => {
                            InteractionKind::Enrollment {
                                worker_id: worker_id.clone(),
                            }
                        }
                        FleetEvent::PairingPending {
                            pair_id,
                            pair_code,
                            fingerprint,
                            ..
                        } => InteractionKind::Pairing {
                            pair_id: pair_id.clone(),
                            pair_code: pair_code.clone(),
                            fingerprint: fingerprint.clone(),
                        },
                        FleetEvent::ProvisionRequested {
                            id, params_hash, ..
                        } => InteractionKind::Provision {
                            id: id.clone(),
                            params_hash: params_hash.clone(),
                        },
                        _ => continue,
                    };
                    self.interactions.insert(PendingInteraction {
                        nonce,
                        kind,
                        chat_id: chat.id,
                        message_id: sent.message_id,
                        allowed_users,
                        min_level: AdminLevel::Admin,
                        expires_at: Instant::now() + ttl,
                        base_html: html.clone(),
                    });
                    self.metrics.alerts_emitted.fetch_add(1, Ordering::Relaxed);
                }
            } else if self
                .send_html(chat.id, chat.thread_id, None, html.clone(), None)
                .await
                .is_ok()
            {
                self.metrics.alerts_emitted.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Programmatic human-in-the-loop question/answer flow (`ask_human` MCP tool).
    pub async fn ask(
        &self,
        target: Target,
        question: &str,
        options: &[&str],
        ttl: Duration,
    ) -> Result<HumanAnswer, AskError> {
        if options.is_empty() || options.len() > 8 {
            return Err(AskError::Denied(
                "ask_human requires between 1 and 8 options".to_string(),
            ));
        }
        let cfg = self.config.read().expect("config lock poisoned").clone();
        if !cfg.enabled || self.client.is_none() {
            return Err(AskError::Unavailable(
                "Telegram bridge is not enabled or configured".to_string(),
            ));
        }

        let chats: Vec<TelegramChatRule> = select_target_chats(&cfg, &target, None)
            .into_iter()
            .filter(|c| c.role == ChatRole::Admin)
            .collect();
        if chats.is_empty() {
            return Err(AskError::Unavailable(
                "No authorized Admin Telegram chat matched target".to_string(),
            ));
        }

        let chat = &chats[0];
        let allowed_users = approval_allowed_users(chat, &cfg);
        if allowed_users.is_empty() {
            return Err(AskError::Denied(
                "Target Admin chat has no allowlisted users".to_string(),
            ));
        }

        let option_strings: Vec<String> = options.iter().map(|s| (*s).to_string()).collect();
        let nonce = InteractionStore::generate_nonce();
        let kb = InteractionStore::options_keyboard(&nonce, &option_strings);
        let html = format!(
            "❓ <b>Human Input Requested</b>\n{}",
            self.safe_html(question)
        );

        let sent = self
            .send_html(chat.id, chat.thread_id, None, html.clone(), Some(kb))
            .await
            .map_err(|e| AskError::Unavailable(e.to_string()))?;

        let (tx, rx) = oneshot::channel();
        self.interactions.insert(PendingInteraction {
            nonce: nonce.clone(),
            kind: InteractionKind::Ask {
                question: question.to_string(),
                options: option_strings,
                reply: tx,
            },
            chat_id: chat.id,
            message_id: sent.message_id,
            allowed_users,
            min_level: AdminLevel::Admin,
            expires_at: Instant::now() + ttl,
            base_html: html.clone(),
        });

        match tokio::time::timeout(ttl, rx).await {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(_)) => Err(AskError::Timeout),
            Err(_) => {
                if let Some(removed) = self.interactions.remove_nonce(&nonce) {
                    let _ = self
                        .edit_html(
                            removed.chat_id,
                            removed.message_id,
                            format!("{}\n\n⌛ Expired", removed.base_html),
                            Some(InlineKeyboardMarkup::empty()),
                        )
                        .await;
                }
                Err(AskError::Timeout)
            }
        }
    }

    /// Sends a redacted test alert to `chat_id` (or all configured chats if `None`).
    pub async fn send_test(&self, chat_id: Option<i64>) -> Result<Vec<i64>, String> {
        let cfg = self.config.read().expect("config lock poisoned").clone();
        if self.client.is_none() {
            return Err("Telegram bot token is not configured".to_string());
        }
        let targets: Vec<TelegramChatRule> = match chat_id {
            Some(cid) => {
                let Some(chat) = cfg.chats.iter().find(|c| c.id == cid).cloned() else {
                    return Err(format!("chat_id {cid} is not in configured Telegram chats"));
                };
                vec![chat]
            }
            None => cfg.chats.clone(),
        };
        if targets.is_empty() {
            return Err("no Telegram chats configured".to_string());
        }
        let html = format!(
            "🔔 <b>mini_harness Test Alert</b>\nTelegram bridge connectivity check succeeded (mode=<code>{}</code>).",
            escape_html(cfg.mode.as_str())
        );
        let mut sent_to = Vec::new();
        for chat in targets {
            self.send_html(chat.id, chat.thread_id, None, html.clone(), None)
                .await
                .map_err(|e| format!("failed to send to {}: {e}", chat.id))?;
            sent_to.push(chat.id);
        }
        Ok(sent_to)
    }

    /// The bot's current slash-command menu.
    pub async fn get_commands(&self) -> Result<Vec<BotCommand>, TelegramError> {
        let Some(client) = &self.client else {
            return Err(TelegramError::InvalidInput(
                "telegram client not configured".to_string(),
            ));
        };
        client.get_my_commands().await
    }

    /// Replaces the slash-command menu; an empty list removes it.
    pub async fn set_commands(&self, commands: &[BotCommand]) -> Result<(), TelegramError> {
        BotCommand::validate_list(commands).map_err(TelegramError::InvalidInput)?;
        let Some(client) = &self.client else {
            return Err(TelegramError::InvalidInput(
                "telegram client not configured".to_string(),
            ));
        };
        if commands.is_empty() {
            client.delete_my_commands().await
        } else {
            client.set_my_commands(commands).await
        }
    }

    /// Force-resets the command menu in every scope, re-publishes `commands` (the built-in
    /// defaults when `None`) to the default, private and configured chat scopes, and sets the
    /// chat menu button to `commands`. Best-effort: every call is attempted, and partial
    /// failures are reported as `ok=false` with an `errors` list.
    pub async fn force_sync_commands(
        &self,
        commands: Option<Vec<BotCommand>>,
    ) -> Result<Value, String> {
        let commands = commands.unwrap_or_else(default_commands);
        BotCommand::validate_list(&commands)?;
        if commands.is_empty() {
            return Err(
                "`commands` must not be empty; use `set_commands` to remove the menu".to_string(),
            );
        }
        let Some(client) = &self.client else {
            return Err("telegram client not configured".to_string());
        };
        let mut chat_ids: Vec<i64> = Vec::new();
        for chat in self.config().chats {
            if !chat_ids.contains(&chat.id) {
                chat_ids.push(chat.id);
            }
        }

        let fixed: Vec<(String, Value)> = [
            "default",
            "all_private_chats",
            "all_group_chats",
            "all_chat_administrators",
        ]
        .into_iter()
        .map(|t| (t.to_string(), json!({ "type": t })))
        .collect();
        let chat_scopes: Vec<(String, Value)> = chat_ids
            .iter()
            .map(|id| {
                (
                    format!("chat {id}"),
                    json!({ "type": "chat", "chat_id": id }),
                )
            })
            .collect();
        let clear_scopes: Vec<&(String, Value)> = fixed.iter().chain(&chat_scopes).collect();
        let set_scopes: Vec<&(String, Value)> = fixed.iter().take(2).chain(&chat_scopes).collect();

        let mut errors: Vec<String> = Vec::new();
        let mut scopes_cleared = 0usize;
        let mut scopes_set = 0usize;
        for (label, scope) in clear_scopes {
            for lang in [None, Some("tr"), Some("en")] {
                match client
                    .delete_my_commands_in_scope(Some(scope.clone()), lang)
                    .await
                {
                    Ok(()) => scopes_cleared += 1,
                    Err(e) => errors.push(format!(
                        "deleteMyCommands {label} {}: {e}",
                        lang.unwrap_or("none")
                    )),
                }
            }
        }
        for (label, scope) in set_scopes {
            match client
                .set_my_commands_in_scope(&commands, Some(scope.clone()))
                .await
            {
                Ok(()) => scopes_set += 1,
                Err(e) => errors.push(format!("setMyCommands {label}: {e}")),
            }
        }
        let menu_targets = std::iter::once(None).chain(chat_ids.iter().copied().map(Some));
        for chat_id in menu_targets {
            if let Err(e) = client.set_chat_menu_button(chat_id, "commands").await {
                let label =
                    chat_id.map_or_else(|| "default".to_string(), |id| format!("chat {id}"));
                errors.push(format!("setChatMenuButton {label}: {e}"));
            }
        }

        let mut out = json!({
            "ok": errors.is_empty(),
            "commands": commands,
            "scopes_cleared": scopes_cleared,
            "scopes_set": scopes_set,
            "menu_button": "commands",
        });
        if !errors.is_empty() {
            out["errors"] = json!(errors);
        }
        Ok(out)
    }

    /// Sends redacted free-form text to one configured chat, or to every approval Admin chat.
    /// With `admin_only`, a chat without the Admin role is refused.
    pub async fn notify_text(
        &self,
        chat_id: Option<i64>,
        text: &str,
        admin_only: bool,
    ) -> Result<Vec<i64>, String> {
        let cfg = self.config();
        if !cfg.enabled || self.client.is_none() {
            return Err("Telegram bridge is not enabled or configured".to_string());
        }
        if text.trim().is_empty() || text.len() > MAX_NOTIFY_TEXT_BYTES {
            return Err(format!("text must be 1..={MAX_NOTIFY_TEXT_BYTES} bytes"));
        }
        let allowed = |c: &&TelegramChatRule| !admin_only || c.role == ChatRole::Admin;
        let targets: Vec<TelegramChatRule> = match chat_id {
            Some(id) => cfg
                .chats
                .iter()
                .filter(|c| c.id == id)
                .filter(allowed)
                .take(1)
                .cloned()
                .collect(),
            None => select_target_chats(&cfg, &Target::ApprovalAdmins, None),
        };
        if targets.is_empty() {
            return Err("no authorized Telegram chat matched".to_string());
        }
        let text = harness_core::fleet::redact::redact_secrets(text);
        let mut sent_to = Vec::new();
        for chat in targets {
            self.send_rendered(
                chat.id,
                chat.thread_id,
                None,
                &text,
                false,
                false,
                "message.txt",
            )
            .await
            .map_err(|e| format!("failed to send to {}: {e}", chat.id))?;
            sent_to.push(chat.id);
        }
        Ok(sent_to)
    }

    /// Synchronizes an external approval/enrollment resolution (e.g. from Web UI) by removing
    /// stale nonces and editing the corresponding Telegram message(s).
    pub async fn sync_external_resolution(
        &self,
        target: ExternalTarget<'_>,
        approved: bool,
        by: &str,
        source: &str,
    ) {
        let stale = self.interactions.remove_by_external(target);
        if stale.is_empty() {
            return;
        }
        let verb = if approved {
            "✅ Approved"
        } else {
            "❌ Denied"
        };
        let by_html = self.safe_html(by);
        let src_html = escape_html(source);
        for (chat_id, message_id, base_html) in stale {
            let _ = self
                .edit_html(
                    chat_id,
                    message_id,
                    format!("{base_html}\n\n{verb} by {by_html} ({src_html})"),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
        }
    }

    /// Removes expired interactions and edits their Telegram messages to `"⌛ Expired"`.
    pub async fn sweep_expired_interactions(&self) {
        let expired = self.interactions.sweep_expired(Instant::now());
        for (chat_id, message_id, base_html) in expired {
            let _ = self
                .edit_html(
                    chat_id,
                    message_id,
                    format!("{base_html}\n\n⌛ Expired"),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
        }
    }

    /// Updates non-secret runtime settings (`enabled`, `users`, `chats`, `max_sessions`,
    /// `approval_ttl_secs`) live and returns the updated `GET /api/telegram` view.
    pub fn update_runtime_config(&self, patch: TelegramRuntimePatch) -> Result<Value, String> {
        let mut cfg = self.config.write().expect("config lock poisoned");
        let mut next = cfg.clone();
        if let Some(enabled) = patch.enabled {
            next.enabled = enabled;
        }
        if let Some(users) = patch.users {
            validate_users(&users).map_err(|e| format!("{e:#}"))?;
            next.users = users;
        }
        if let Some(mut chats) = patch.chats {
            validate_and_normalize_chats(&mut chats).map_err(|e| format!("{e:#}"))?;
            next.chats = chats;
        }
        if let Some(max_sessions) = patch.max_sessions {
            validate_max_sessions(max_sessions).map_err(|e| format!("{e:#}"))?;
            next.max_sessions = max_sessions;
        }
        if let Some(ttl) = patch.approval_ttl_secs {
            validate_approval_ttl(ttl).map_err(|e| format!("{e:#}"))?;
            next.approval_ttl_secs = ttl;
        }
        if next.enabled && self.client.is_none() {
            return Err("cannot enable Telegram without a configured bot token".to_string());
        }
        let max_s = next.max_sessions;
        *cfg = next;
        drop(cfg);
        self.sessions.set_max_sessions(max_s);
        Ok(self.status_view())
    }

    /// Extracts the current non-secret runtime settings for persistence into `settings.json`.
    pub fn runtime_settings_snapshot(&self) -> TelegramRuntimeSettings {
        let cfg = self.config.read().expect("config lock poisoned");
        TelegramRuntimeSettings {
            enabled: Some(cfg.enabled),
            users: Some(cfg.users.clone()),
            chats: Some(cfg.chats.clone()),
            max_sessions: Some(cfg.max_sessions),
            approval_ttl_secs: Some(cfg.approval_ttl_secs),
        }
    }

    pub fn metrics_snapshot(&self) -> TelegramMetricsSnapshot {
        TelegramMetricsSnapshot {
            updates_received: self.metrics.updates_received.load(Ordering::Relaxed),
            updates_denied: self.metrics.updates_denied.load(Ordering::Relaxed),
            messages_sent: self.metrics.messages_sent.load(Ordering::Relaxed),
            alerts_emitted: self.metrics.alerts_emitted.load(Ordering::Relaxed),
            alerts_coalesced: self.metrics.alerts_coalesced.load(Ordering::Relaxed),
            conflicts_409: self.metrics.conflicts_409.load(Ordering::Relaxed),
            rate_limits_429: self.metrics.rate_limits_429.load(Ordering::Relaxed),
            poll_errors: self.metrics.poll_errors.load(Ordering::Relaxed),
            webhook_accepted: self.metrics.webhook_accepted.load(Ordering::Relaxed),
            webhook_denied: self.metrics.webhook_denied.load(Ordering::Relaxed),
            active_sessions: self.sessions.active_count(),
            pending_interactions: self.interactions.len(),
        }
    }

    /// Non-secret status document returned by `GET /api/telegram` (NEVER includes the bot token
    /// or webhook secret).
    pub fn status_view(&self) -> Value {
        let cfg = self.config.read().expect("config lock poisoned");
        let bot_username = self.bot_username().map(|u| {
            if u.starts_with('@') {
                u
            } else {
                format!("@{u}")
            }
        });
        json!({
            "enabled": cfg.enabled,
            "mode": cfg.mode.as_str(),
            "token_configured": self.client.is_some(),
            "source": cfg.token_source.as_str(),
            "bot_username": bot_username,
            "users": cfg.users,
            "chats": cfg.chats,
            "max_sessions": cfg.max_sessions,
            "approval_ttl_secs": cfg.approval_ttl_secs,
            "metrics": self.metrics_snapshot(),
        })
    }

    pub(crate) async fn send_html(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        reply_to: Option<i64>,
        html: String,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> Result<Message, TelegramError> {
        let Some(client) = &self.client else {
            return Err(TelegramError::InvalidInput(
                "telegram client not configured".to_string(),
            ));
        };
        for attempt in 0..2 {
            self.rate_limiter.acquire(chat_id).await;
            match client
                .send_message(
                    chat_id,
                    thread_id,
                    reply_to,
                    html.clone(),
                    reply_markup.clone(),
                )
                .await
            {
                Ok(msg) => {
                    self.metrics.messages_sent.fetch_add(1, Ordering::Relaxed);
                    return Ok(msg);
                }
                Err(TelegramError::RateLimited {
                    retry_after_secs, ..
                }) if attempt == 0 => {
                    self.metrics.rate_limits_429.fetch_add(1, Ordering::Relaxed);
                    self.rate_limiter
                        .pause_chat(chat_id, Duration::from_secs(retry_after_secs));
                }
                Err(err) => return Err(err),
            }
        }
        Err(TelegramError::RateLimited {
            retry_after_secs: 5,
            description: "rate limited after retry".to_string(),
        })
    }

    pub(crate) async fn edit_html(
        &self,
        chat_id: i64,
        message_id: i64,
        html: String,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> Result<Value, TelegramError> {
        let Some(client) = &self.client else {
            return Err(TelegramError::InvalidInput(
                "telegram client not configured".to_string(),
            ));
        };
        self.rate_limiter.acquire(chat_id).await;
        match client
            .edit_message_text(chat_id, message_id, html, reply_markup)
            .await
        {
            Ok(v) => Ok(v),
            Err(TelegramError::RateLimited {
                retry_after_secs,
                description,
            }) => {
                self.metrics.rate_limits_429.fetch_add(1, Ordering::Relaxed);
                self.rate_limiter
                    .pause_chat(chat_id, Duration::from_secs(retry_after_secs));
                Err(TelegramError::RateLimited {
                    retry_after_secs,
                    description,
                })
            }
            Err(err) => Err(err),
        }
    }

    pub(crate) async fn answer_callback(
        &self,
        callback_query_id: &str,
        text: Option<String>,
        show_alert: bool,
    ) -> Result<bool, TelegramError> {
        let Some(client) = &self.client else {
            return Ok(false);
        };
        client
            .answer_callback_query(callback_query_id, text, show_alert)
            .await
    }

    pub(crate) async fn send_typing(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
    ) -> Result<bool, TelegramError> {
        let Some(client) = &self.client else {
            return Ok(false);
        };
        client.send_chat_action(chat_id, thread_id, "typing").await
    }

    pub(crate) async fn send_document(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        reply_to: Option<i64>,
        caption_html: Option<&str>,
        filename: &str,
        bytes: &[u8],
    ) -> Result<Message, TelegramError> {
        let Some(client) = &self.client else {
            return Err(TelegramError::InvalidInput(
                "telegram client not configured".to_string(),
            ));
        };
        self.rate_limiter.acquire(chat_id).await;
        let msg = client
            .send_document(chat_id, thread_id, reply_to, caption_html, filename, bytes)
            .await?;
        self.metrics.messages_sent.fetch_add(1, Ordering::Relaxed);
        Ok(msg)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_rendered(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        reply_to: Option<i64>,
        content: &str,
        already_html: bool,
        preformatted: bool,
        doc_filename: &str,
    ) -> Result<(), TelegramError> {
        if already_html {
            let chunks = render::split_html_preserving_pre(content, render::MAX_CHUNK_CHARS);
            for chunk in chunks {
                self.send_html(chat_id, thread_id, reply_to, chunk, None)
                    .await?;
            }
            return Ok(());
        }
        match render_text(content, self.token_str(), preformatted, doc_filename) {
            RenderedOutput::Chunks(chunks) => {
                for chunk in chunks {
                    self.send_html(chat_id, thread_id, reply_to, chunk, None)
                        .await?;
                }
            }
            RenderedOutput::Document {
                caption,
                filename,
                bytes,
            } => {
                self.send_document(
                    chat_id,
                    thread_id,
                    reply_to,
                    Some(&caption),
                    &filename,
                    &bytes,
                )
                .await?;
            }
        }
        Ok(())
    }
}

fn select_target_chats(
    cfg: &TelegramConfig,
    target: &Target,
    event_name: Option<&str>,
) -> Vec<TelegramChatRule> {
    match target {
        Target::Chat { chat_id, thread_id } => cfg
            .find_chat(*chat_id, *thread_id)
            .cloned()
            .into_iter()
            .collect(),
        Target::ApprovalAdmins => cfg
            .chats
            .iter()
            .filter(|c| c.role == ChatRole::Admin && c.approvals)
            .cloned()
            .collect(),
        Target::AllSubscribed => cfg
            .chats
            .iter()
            .filter(|c| event_name.is_none_or(|ev| chat_subscribes_to(c, ev)))
            .cloned()
            .collect(),
    }
}

/// Non-secret status view used by `GET /api/telegram` when no `TelegramHub` is running.
pub fn disabled_status_view(cfg: Option<&TelegramConfig>) -> Value {
    match cfg {
        Some(c) => json!({
            "enabled": c.enabled,
            "mode": c.mode.as_str(),
            "token_configured": c.bot_token.is_some(),
            "source": c.token_source.as_str(),
            "bot_username": Value::Null,
            "users": c.users,
            "chats": c.chats,
            "max_sessions": c.max_sessions,
            "approval_ttl_secs": c.approval_ttl_secs,
            "metrics": TelegramMetricsSnapshot::default(),
        }),
        None => json!({
            "enabled": false,
            "mode": "poll",
            "token_configured": false,
            "source": TokenSource::None.as_str(),
            "bot_username": Value::Null,
            "users": [],
            "chats": [],
            "max_sessions": config::DEFAULT_MAX_SESSIONS,
            "approval_ttl_secs": config::DEFAULT_APPROVAL_TTL_SECS,
            "metrics": TelegramMetricsSnapshot::default(),
        }),
    }
}
