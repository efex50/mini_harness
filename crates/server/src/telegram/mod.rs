//! Telegram Bot API bridge (`TelegramHub`): outbound alert fan-out, long-polling or
//! webhook update ingestion, fail-closed Admin/Notify RBAC, isolated agent session pool,
//! and interactive approval / `ask_human` resolution.

mod accounts;
pub mod acl;
mod acl_cmd;
pub(crate) mod acl_target;
mod activation;
pub(crate) mod agent_approvals;
pub(crate) mod agents_cmd;
mod album;
pub mod auth;
pub(crate) mod bugs_cmd;
pub mod client;
pub(crate) mod commands;
pub mod config;
pub mod dispatch;
pub mod interact;
pub mod media;
pub mod notify;
pub mod poller;
pub mod project_cmd;
pub mod project_route;
pub mod projects_cmd;
pub mod ratelimit;
pub mod relay;
pub mod render;
mod role_cmd;
pub mod session;
mod settings_cmd;
pub mod state;
pub(crate) mod strangers;
pub mod targets;
#[cfg(test)]
mod tests;
pub mod types;
mod update_cmd;
mod user_agent_cmd;
pub(crate) mod user_workspace;
pub mod yolo_cmd;

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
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
use crate::telegram::acl::TelegramAcl;
use crate::telegram::auth::{InboundRateLimiter, resolve_principal_with_acl};
use crate::telegram::client::{BotToken, TelegramClient, TelegramError};
use crate::telegram::config::{
    ChatRole, TelegramChatRule, TelegramConfig, TelegramMode, TelegramRuntimeSettings,
    TelegramUserRule, TokenSource, validate_and_normalize_chats, validate_approval_delete_after,
    validate_approval_ttl, validate_max_sessions, validate_users,
};
use crate::telegram::dispatch::{handle_authorized_update, is_addressed_to_bot};
use crate::telegram::interact::{
    AskError, ExternalTarget, HumanAnswer, InteractionKind, InteractionStore, PendingInteraction,
    SWEEP_INTERVAL, format_resolved_card_html,
};
use crate::telegram::notify::{
    AlertCoalescer, WorkerApprovalCardContext, approval_allowed_users,
    chat_allows_approval_buttons, chat_subscribes_to, coalesce_key_for, fleet_event_name,
    format_fleet_event_html, format_worker_approval_card_html,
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
/// Telegram Bot API document caption limit (in characters).
const MAX_CAPTION_CHARS: usize = 1024;

fn distinct_chat_ids(cfg: &TelegramConfig) -> Vec<i64> {
    let mut chat_ids = Vec::new();
    for chat in &cfg.chats {
        if !chat_ids.contains(&chat.id) {
            chat_ids.push(chat.id);
        }
    }
    chat_ids
}

/// Best-effort startup menu sync: publishes `commands::menu_commands()` and clears stale
/// per-chat overrides on configured chats so they never shadow the updated menu.
async fn sync_commands_menu(cli: &TelegramClient, cfg: &TelegramConfig) {
    if let Err(err) = cli.set_my_commands(&commands::menu_commands()).await {
        eprintln!("[telegram] could not sync the command menu: {err}");
    }
    for chat_id in distinct_chat_ids(cfg) {
        let scope = json!({ "type": "chat", "chat_id": chat_id });
        if let Err(err) = cli.delete_my_commands_in_scope(Some(scope), None).await {
            eprintln!(
                "[telegram] could not clear per-chat command menu override for chat {chat_id}: {err}"
            );
        }
    }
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
    #[serde(default)]
    pub approval_delete_after_secs: Option<u64>,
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

#[derive(Debug, Clone)]
pub(crate) struct ActiveProjectTask {
    pub task_id: String,
    pub project_id: String,
    pub worker_id: String,
    pub owner_chat_key: (i64, Option<i64>),
}

/// Live Telegram Bot API bridge attached to the server.
pub struct TelegramHub {
    pub(crate) core: AdminCore,
    config: RwLock<TelegramConfig>,
    client: Option<TelegramClient>,
    rate_limiter: OutboundRateLimiter,
    inbound_limiter: InboundRateLimiter,
    /// Reply and attempt limits for people who are not (yet) authorized.
    activation_limits: activation::ActivationLimits,
    /// Messages of people who are not allowlisted.
    stranger_inbox: strangers::StrangerInbox,
    /// Pending inbound batches (albums) and the group album gate.
    albums: album::Albums,
    /// Dynamic chats/users and channel tokens, on top of the static configuration.
    pub(crate) acl: TelegramAcl,
    /// Per-chat / per-thread routing target (`Main` vs `Project`).
    pub(crate) targets: Arc<targets::ChatTargetStore>,
    /// Active direct Middle Manager task metadata keyed by `(chat_id, thread_id)` for `/cancel`
    /// and `/steer`.
    project_tasks: Mutex<HashMap<(i64, Option<i64>), ActiveProjectTask>>,
    /// Monotonic outbound message counter per `(chat_id, thread_id)` so active turns know when
    /// an approval card, `ask_human`, or relay message landed after their working placeholder.
    chat_send_seq: Mutex<HashMap<(i64, Option<i64>), u64>>,
    pub(crate) interactions: Arc<InteractionStore>,
    pub(crate) sessions: Arc<SessionPool>,
    /// In-flight `/accounts add` login processes awaiting a pasted code.
    pub(crate) pending_logins: Arc<accounts::PendingLogins>,
    coalescer: AlertCoalescer,
    web_agent: RwLock<Option<Arc<AdminAgent>>>,
    /// Set once the always-on Main Agent approval forwarder is attached (idempotence).
    main_attached: AtomicBool,
    /// Origin `(thread_id, reply_to)` of the latest Telegram-started Main turn per chat, so the
    /// forwarder posts approval cards into the same topic (see `agent_approvals`).
    main_turn_origin: Mutex<HashMap<i64, (Option<i64>, Option<i64>)>>,
    /// `(chat_id, req_id)` Main Agent approval cards currently being posted (dedup claim).
    agent_card_inflight: Mutex<HashSet<(i64, String)>>,
    bot_id: AtomicI64,
    bot_username: RwLock<Option<String>>,
    update_tx: mpsc::Sender<Update>,
    webhook_dedup: Mutex<state::UpdateDedupRing>,
    metrics: Arc<Metrics>,
    shutdown_tx: watch::Sender<bool>,
    yolo_main_gen: AtomicU64,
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

        let acl = TelegramAcl::load(cfg.data_dir.as_deref());
        if let Some(reason) = acl.load_error() {
            eprintln!("[telegram] ignoring the dynamic ACL: {reason}");
            core.audit.error(
                "tg.acl_load_failed",
                AuditActor::new("telegram"),
                None,
                json!({}),
                reason,
            );
        }

        let targets_path = cfg
            .data_dir
            .as_deref()
            .map(|d| d.join(acl::ACL_DIR).join("chat_targets.json"));
        let targets = Arc::new(targets::ChatTargetStore::open(targets_path)?);
        let pruned = targets.prune_with(|chat_id, _thread_id, target| {
            let chat_ok = if chat_id > 0 {
                cfg.find_user(chat_id).is_some() || acl.dynamic_user(&cfg, chat_id).is_some()
            } else {
                let is_notify = cfg
                    .chats
                    .iter()
                    .any(|c| c.id == chat_id && c.role == ChatRole::Notify)
                    || acl.dynamic_chat_cap(&cfg, chat_id) == Some(acl::ChatCap::Notify);
                acl.is_registered_chat(&cfg, chat_id) && !is_notify
            };
            if !chat_ok {
                return false;
            }
            match target {
                targets::ChatTarget::Main => true,
                targets::ChatTarget::Project { project_id } => core
                    .fleet
                    .projects
                    .get(project_id)
                    .is_some_and(|p| p.status == crate::projects::ProjectStatus::Active),
            }
        });
        for (key, target_id) in pruned {
            core.audit.ok(
                "tg.target.pruned",
                AuditActor::new("telegram"),
                Some(key),
                json!({ "target": target_id }),
            );
        }

        let hub = Arc::new(Self {
            core: core.clone(),
            config: RwLock::new(cfg.clone()),
            client: client.clone(),
            rate_limiter: OutboundRateLimiter::new(),
            inbound_limiter: InboundRateLimiter::default(),
            activation_limits: activation::ActivationLimits::default(),
            stranger_inbox: strangers::StrangerInbox::default(),
            albums: album::Albums::default(),
            acl,
            targets,
            project_tasks: Mutex::new(HashMap::new()),
            chat_send_seq: Mutex::new(HashMap::new()),
            interactions: Arc::new(InteractionStore::new()),
            sessions,
            pending_logins: Arc::new(accounts::PendingLogins::default()),
            coalescer,
            web_agent: RwLock::new(web_agent.clone()),
            main_attached: AtomicBool::new(false),
            main_turn_origin: Mutex::new(HashMap::new()),
            agent_card_inflight: Mutex::new(HashSet::new()),
            bot_id: AtomicI64::new(0),
            bot_username: RwLock::new(None),
            update_tx: update_tx.clone(),
            webhook_dedup: Mutex::new(state::UpdateDedupRing::new(state::DEDUP_RING_CAPACITY)),
            metrics: Arc::new(Metrics::default()),
            shutdown_tx,
            yolo_main_gen: AtomicU64::new(0),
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
                // Group mentions and replies stay closed until the identity is known.
                let mut delay = Duration::from_secs(5);
                let me = loop {
                    match cli.get_me().await {
                        Ok(me) => break me,
                        Err(_) => {
                            tokio::time::sleep(delay).await;
                            delay = (delay * 2).min(Duration::from_secs(300));
                        }
                    }
                };
                hub_me.set_bot_identity(me.id, me.username);
                // Best-effort: a failing `setMyCommands` never affects the bridge.
                sync_commands_menu(&cli, &hub_me.config()).await;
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

        // 3. FleetEvent subscriber (alerts + approval buttons + Admin API sync).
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
                                // Approval-bearing events run in their own task so their
                                // buttons never queue behind alert fan-out sends.
                                Ok(ev) if matches!(
                                    ev,
                                    FleetEvent::WorkerApprovalRequested { .. }
                                        | FleetEvent::ProvisionRequested { .. }
                                        | FleetEvent::PairingPending { .. }
                                        | FleetEvent::EnrollmentPending { .. }
                                ) => {
                                    let h = Arc::clone(&hub_ev);
                                    tokio::spawn(async move { h.handle_fleet_event(ev).await });
                                }
                                Ok(ev) => hub_ev.handle_fleet_event(ev).await,
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    }
                }
            }));
        }

        // 4. HTTP-facing AdminAgent redacted `events_tx` subscriber ONLY for approval sync (NEVER `admin_events_tx`).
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

        // 6. Dedicated bounded MM -> Telegram relay consumer (cap 64; NEVER `admin_events_tx`).
        {
            let (relay_tx, relay_rx) = mpsc::channel(relay::RELAY_CHANNEL_CAP);
            let _ = core.fleet.set_tg_relay(relay_tx);
            let hub_relay = Arc::clone(&hub);
            let sd_relay = shutdown_rx.clone();
            spawned.push(tokio::spawn(async move {
                relay::run_relay_consumer(hub_relay, relay_rx, sd_relay).await;
            }));
        }

        // 7. Long-poller task in Poll mode when enabled.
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

        // 8. Always-on Main Agent approval forwarder (redacted `events_tx` only; idempotent, so
        //    the admin API attaching it again later is harmless). Attached after the task list
        //    is stored so `shutdown()` aborts it too.
        if let Some(main) = core.fleet.main_hub() {
            hub.attach_main_agent(main);
        }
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

    /// Attaches the Admin API's `AdminAgent` after construction so `/approvals` and approval sync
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

    pub fn approval_delete_after_secs(&self) -> u64 {
        self.config
            .read()
            .expect("config lock poisoned")
            .approval_delete_after_secs
    }

    /// Schedules deletion of a resolved Telegram approval card after `approval_delete_after_secs`.
    /// No-op when `approval_delete_after_secs == 0` or no Telegram client is configured.
    pub(crate) fn schedule_approval_card_delete(&self, chat_id: i64, message_id: i64) {
        let delay_secs = self.approval_delete_after_secs();
        if delay_secs == 0 {
            return;
        }
        self.schedule_approval_card_delete_after(
            chat_id,
            message_id,
            Duration::from_secs(delay_secs),
        );
    }

    /// Schedules deletion of a resolved Telegram approval card after an explicit `delay`.
    /// Errors (missing delete permission, already deleted, rate limit) are logged and ignored.
    pub(crate) fn schedule_approval_card_delete_after(
        &self,
        chat_id: i64,
        message_id: i64,
        delay: Duration,
    ) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let mut shutdown = self.subscribe_shutdown();
        tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            return;
                        }
                    }
                }
            }
            if *shutdown.borrow() {
                return;
            }
            if let Err(err) = client.delete_message(chat_id, message_id).await {
                eprintln!(
                    "[telegram] auto-delete of resolved approval card ({chat_id}/{message_id}) failed: {}",
                    harness_core::fleet::redact::redact_secrets(&err.to_string())
                );
            }
        });
    }

    pub fn allowed_users_for_chat(&self, chat_id: i64, thread_id: Option<i64>) -> Vec<i64> {
        let cfg = self.config.read().expect("config lock poisoned");
        let mut users = match cfg.find_chat(chat_id, thread_id) {
            Some(chat) => approval_allowed_users(chat, &cfg),
            // Configured for other topics only.
            None if TelegramAcl::is_static_chat(&cfg, chat_id) => return Vec::new(),
            None => Vec::new(),
        };
        // Buttons still enforce `min_level` against the tapping user's effective level.
        for id in self.acl.extra_button_users(&cfg, chat_id) {
            if !users.contains(&id) {
                users.push(id);
            }
        }
        users
    }

    pub fn is_enabled(&self) -> bool {
        self.config.read().expect("config lock poisoned").enabled
    }

    pub(crate) fn bump_yolo_main_gen(&self) -> u64 {
        self.yolo_main_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(crate) fn yolo_main_gen(&self) -> u64 {
        self.yolo_main_gen.load(Ordering::Acquire)
    }

    pub(crate) fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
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
        let mut group_album = None;
        if let Some(msg) = update.message.as_ref() {
            if msg.chat.id < 0 {
                // A user token or `/activate` in a group gets no reply and goes nowhere.
                if activation::is_secret_message(msg) {
                    return;
                }
                let bot_username = self.bot_username();
                // `/auth` is the only thing an unregistered group can say.
                if let Some(token) = acl_cmd::parse_auth_command(msg, bot_username.as_deref()) {
                    acl_cmd::handle_auth(self, &cfg_snapshot, update.update_id, msg, token).await;
                    return;
                }
                if !self.acl.is_registered_chat(&cfg_snapshot, msg.chat.id) {
                    self.metrics.updates_denied.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                // Talk between people is none of the bot's business: no reply, no audit.
                // Only album parts wait briefly, for a sibling that addresses the bot.
                if is_addressed_to_bot(msg, self.bot_id(), bot_username.as_deref()) {
                    group_album = album::album_key(msg);
                } else {
                    let Some(key) = album::album_key(msg) else {
                        return;
                    };
                    let now = tokio::time::Instant::now();
                    let Some(admitted) = self.albums.admit_or_hold(key, update.clone(), now) else {
                        return;
                    };
                    self.dispatch_authorized(admitted, &cfg_snapshot).await;
                    return;
                }
            } else if activation::handle_secret(self, &cfg_snapshot, &update, msg).await
                || acl_cmd::try_claim_binding(self, &cfg_snapshot, msg).await
                || activation::handle_start(self, &cfg_snapshot, update.update_id, msg).await
            {
                return;
            }
        }
        let refused = update
            .message
            .as_ref()
            .filter(|msg| strangers::is_stranger(self, &cfg_snapshot, msg))
            .cloned();
        let authorized = self.dispatch_authorized(update, &cfg_snapshot).await;
        if !authorized && let Some(msg) = refused {
            strangers::record(self, &cfg_snapshot, &msg).await;
        }
        // Siblings are released only by an addressed part that itself passed the gate.
        if authorized && let Some(key) = group_album {
            let held = self.albums.mark_addressed(key, tokio::time::Instant::now());
            for sibling in held {
                self.dispatch_authorized(sibling, &cfg_snapshot).await;
            }
        }
    }

    /// Authorizes one update and dispatches it. Returns `false` when it was denied.
    async fn dispatch_authorized(self: &Arc<Self>, update: Update, cfg: &TelegramConfig) -> bool {
        let Some(principal) = resolve_principal_with_acl(
            &update,
            self.bot_id(),
            cfg,
            Some(&self.acl),
            &self.core.audit,
            &self.inbound_limiter,
        ) else {
            self.metrics.updates_denied.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        Box::pin(handle_authorized_update(self, update, principal)).await;
        true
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

    fn fleet_event_external_target(ev: &FleetEvent) -> Option<ExternalTarget<'_>> {
        match ev {
            FleetEvent::WorkerApprovalRequested { approval_id, .. } => {
                Some(ExternalTarget::WorkerApproval(approval_id))
            }
            FleetEvent::EnrollmentPending { worker_id, .. } => {
                Some(ExternalTarget::Enrollment(worker_id))
            }
            FleetEvent::PairingPending { pair_id, .. } => Some(ExternalTarget::Pairing(pair_id)),
            FleetEvent::ProvisionRequested { id, .. } => Some(ExternalTarget::Provision(id)),
            _ => None,
        }
    }

    fn is_fleet_event_still_pending(&self, ev: &FleetEvent) -> bool {
        match ev {
            FleetEvent::WorkerApprovalRequested { approval_id, .. } => self
                .core
                .fleet
                .list_approvals()
                .iter()
                .any(|a| a.approval_id == *approval_id),
            FleetEvent::ProvisionRequested { id, .. } => self
                .core
                .fleet
                .provision
                .get(id)
                .is_some_and(|p| p.status == crate::provision::ProvisionStatus::PendingHuman),
            FleetEvent::EnrollmentPending { worker_id, .. } => self
                .core
                .list_workers()
                .iter()
                .any(|w| w.id == *worker_id && w.status == "pending"),
            FleetEvent::PairingPending { pair_id, .. } => {
                self.core.list_pairings().iter().any(|p| p.id == *pair_id)
            }
            _ => true,
        }
    }

    pub(crate) async fn cleanup_raced_approval_message(
        &self,
        chat_id: i64,
        message_id: i64,
        base_html: &str,
    ) {
        if !matches!(self.delete_message(chat_id, message_id).await, Ok(true)) {
            let _ = self
                .edit_html(
                    chat_id,
                    message_id,
                    format_resolved_card_html(base_html, "ℹ️ Already resolved"),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
        }
    }

    /// Sends an event notification to `target` respecting coalescing, chat event filters, and
    /// strict Admin-only approval button rules.
    pub async fn notify(&self, target: Target, ev: &FleetEvent) {
        let cfg = self.config.read().expect("config lock poisoned").clone();
        if !cfg.enabled || self.client.is_none() {
            return;
        }

        let ext_target = Self::fleet_event_external_target(ev);
        if let Some(ext) = ext_target
            && (self.interactions.was_recently_resolved(ext)
                || !self.is_fleet_event_still_pending(ev))
        {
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
        let html = match ev {
            FleetEvent::WorkerApprovalRequested {
                approval_id,
                worker_id,
                task_id,
                owner,
                title,
                ..
            } => {
                let ctx = self.core.fleet.get_approval(approval_id).map(|ap| {
                    let project_id = ap
                        .scope
                        .as_ref()
                        .and_then(|s| s.project_id.clone())
                        .or_else(|| self.core.fleet.task_project_id(&ap.task_id));
                    WorkerApprovalCardContext {
                        project_id,
                        kind: ap.kind,
                        summary: (!ap.summary.is_empty()).then_some(ap.summary),
                        scope: ap.scope,
                        recommendation: ap.recommendation,
                    }
                });
                format_worker_approval_card_html(
                    approval_id,
                    worker_id,
                    task_id.as_deref(),
                    owner,
                    title,
                    ctx.as_ref(),
                    self.token_str(),
                )
            }
            _ => format_fleet_event_html(ev, self.token_str(), prior_suppressed),
        };
        let mut chats = select_target_chats(&cfg, &target, Some(event_name));
        if target == Target::AllSubscribed {
            chats.extend(self.acl.notify_chats(&cfg));
        }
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
            if let Some(ext) = ext_target
                && (self.interactions.was_recently_resolved(ext)
                    || !self.is_fleet_event_still_pending(ev))
            {
                break;
            }
            let attach_buttons = chat_allows_approval_buttons(&chat)
                && matches!(
                    ev,
                    FleetEvent::WorkerApprovalRequested { .. }
                        | FleetEvent::EnrollmentPending { .. }
                        | FleetEvent::PairingPending { .. }
                        | FleetEvent::ProvisionRequested { .. }
                );
            if attach_buttons {
                if let Some(ext) = ext_target
                    && self
                        .interactions
                        .has_active_external(chat.id, ext, Instant::now())
                {
                    continue;
                }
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
                    if let Some(ext) = ext_target
                        && (self.interactions.was_recently_resolved(ext)
                            || !self.is_fleet_event_still_pending(ev))
                    {
                        self.cleanup_raced_approval_message(chat.id, sent.message_id, &html)
                            .await;
                        continue;
                    }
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
        self.ask_with_text_policy(target, question, options, ttl, true)
            .await
    }

    pub(crate) async fn ask_with_text_policy(
        &self,
        target: Target,
        question: &str,
        options: &[&str],
        ttl: Duration,
        allow_text: bool,
    ) -> Result<HumanAnswer, AskError> {
        if options.len() > crate::admin::tools::ASK_HUMAN_MAX_OPTIONS {
            return Err(AskError::Denied(
                "ask_human accepts at most 8 options".into(),
            ));
        }
        if options.is_empty() && !allow_text {
            return Err(AskError::Denied(
                "button-only questions require options".into(),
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

        let option_strings: Vec<String> = options
            .iter()
            .map(|s| render::redact_for_telegram(s, self.token_str()))
            .collect();
        let nonce = InteractionStore::generate_nonce();
        let kb = (!option_strings.is_empty())
            .then(|| InteractionStore::options_keyboard(&nonce, &option_strings));
        let html = render::format_ask_html(question, self.token_str(), allow_text);

        let sent = self
            .send_html(chat.id, chat.thread_id, None, html.clone(), kb)
            .await
            .map_err(|e| AskError::Unavailable(e.to_string()))?;

        let (tx, rx) = oneshot::channel();
        self.interactions.insert(PendingInteraction {
            nonce: nonce.clone(),
            kind: InteractionKind::Ask {
                question: question.to_string(),
                options: option_strings,
                allow_text,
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
        let commands = commands.unwrap_or_else(commands::menu_commands);
        BotCommand::validate_list(&commands)?;
        if commands.is_empty() {
            return Err(
                "`commands` must not be empty; use `set_commands` to remove the menu".to_string(),
            );
        }
        let Some(client) = &self.client else {
            return Err("telegram client not configured".to_string());
        };
        let chat_ids = distinct_chat_ids(&self.config());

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

    /// Sends already escaped and redacted HTML to every approval Admin chat (never Notify chats).
    pub(crate) async fn notify_admins_html(&self, html: &str) {
        let cfg = self.config();
        if !cfg.enabled || self.client.is_none() {
            return;
        }
        for chat in select_target_chats(&cfg, &Target::ApprovalAdmins, None) {
            if let Err(err) = self
                .send_html_no_preview(chat.id, chat.thread_id, None, html.to_string())
                .await
            {
                eprintln!(
                    "[telegram] admin notice to {} failed: {}",
                    chat.id,
                    render::redact_for_telegram(&err.to_string(), self.token_str())
                );
            }
        }
    }

    fn resolve_notify_targets(
        &self,
        chat_id: Option<i64>,
        admin_only: bool,
    ) -> Result<Vec<TelegramChatRule>, String> {
        let cfg = self.config();
        if !cfg.enabled || self.client.is_none() {
            return Err("Telegram bridge is not enabled or configured".to_string());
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
        Ok(targets)
    }

    /// Sends redacted free-form text to one configured chat, or to every approval Admin chat.
    /// With `admin_only`, a chat without the Admin role is refused.
    pub async fn notify_text(
        &self,
        chat_id: Option<i64>,
        text: &str,
        admin_only: bool,
    ) -> Result<Vec<i64>, String> {
        let targets = self.resolve_notify_targets(chat_id, admin_only)?;
        if text.trim().is_empty() || text.len() > MAX_NOTIFY_TEXT_BYTES {
            return Err(format!("text must be 1..={MAX_NOTIFY_TEXT_BYTES} bytes"));
        }
        let text = render::redact_for_telegram(text, self.token_str());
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

    /// Sends a document attachment with an optional redacted, HTML-escaped caption (capped at
    /// 1024 characters) to one configured chat or every approval Admin chat.
    pub async fn notify_document(
        &self,
        chat_id: Option<i64>,
        filename: &str,
        bytes: &[u8],
        caption: Option<&str>,
        admin_only: bool,
    ) -> Result<Vec<i64>, String> {
        let targets = self.resolve_notify_targets(chat_id, admin_only)?;
        if bytes.is_empty() || bytes.len() > client::MAX_DOCUMENT_BYTES {
            return Err(format!(
                "document must be 1..={} bytes",
                client::MAX_DOCUMENT_BYTES
            ));
        }
        let safe_filename = client::sanitize_filename(filename);
        let caption_html = caption.and_then(|raw| cap_and_escape_caption(raw, self.token_str()));
        let mut sent_to = Vec::new();
        for chat in targets {
            self.send_document(
                chat.id,
                chat.thread_id,
                None,
                caption_html.as_deref(),
                &safe_filename,
                bytes,
            )
            .await
            .map_err(|e| {
                format!(
                    "failed to send to {}: {}",
                    chat.id,
                    render::redact_for_telegram(&e.to_string(), self.token_str())
                )
            })?;
            sent_to.push(chat.id);
        }
        Ok(sent_to)
    }

    /// Synchronizes an external approval/enrollment resolution (e.g. from the Admin API) by removing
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
        let should_auto_delete = !matches!(target, ExternalTarget::Provision(_)) || !approved;
        for (chat_id, message_id, base_html) in stale {
            let _ = self
                .edit_html(
                    chat_id,
                    message_id,
                    format_resolved_card_html(
                        &base_html,
                        &format!("{verb} by {by_html} ({src_html})"),
                    ),
                    Some(InlineKeyboardMarkup::empty()),
                )
                .await;
            if should_auto_delete {
                self.schedule_approval_card_delete(chat_id, message_id);
            }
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
                    format_resolved_card_html(&base_html, "⌛ Expired"),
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
        if let Some(secs) = patch.approval_delete_after_secs {
            validate_approval_delete_after(secs).map_err(|e| format!("{e:#}"))?;
            next.approval_delete_after_secs = secs;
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
            approval_delete_after_secs: Some(cfg.approval_delete_after_secs),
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
            "approval_delete_after_secs": cfg.approval_delete_after_secs,
            "metrics": self.metrics_snapshot(),
        })
    }

    pub(crate) fn register_project_task(
        &self,
        key: (i64, Option<i64>),
        task_id: String,
        project_id: String,
        worker_id: String,
    ) {
        harness_core::sync::lock_or_recover(&self.project_tasks, "tg project tasks").insert(
            key,
            ActiveProjectTask {
                task_id,
                project_id,
                worker_id,
                owner_chat_key: key,
            },
        );
    }

    pub(crate) fn unregister_project_task(&self, key: (i64, Option<i64>)) {
        harness_core::sync::lock_or_recover(&self.project_tasks, "tg project tasks").remove(&key);
    }

    pub(crate) fn unregister_project_task_if_matches(
        &self,
        key: (i64, Option<i64>),
        task_id: &str,
    ) {
        let mut map = harness_core::sync::lock_or_recover(&self.project_tasks, "tg project tasks");
        if map.get(&key).is_some_and(|t| t.task_id == task_id) {
            map.remove(&key);
        }
    }

    pub(crate) fn active_project_task(&self, key: (i64, Option<i64>)) -> Option<ActiveProjectTask> {
        harness_core::sync::lock_or_recover(&self.project_tasks, "tg project tasks")
            .get(&key)
            .cloned()
    }

    pub(crate) fn active_project_task_for_project(
        &self,
        project_id: &str,
    ) -> Option<ActiveProjectTask> {
        harness_core::sync::lock_or_recover(&self.project_tasks, "tg project tasks")
            .values()
            .find(|t| t.project_id == project_id)
            .cloned()
    }

    pub(crate) fn cancel_project_task(&self, key: (i64, Option<i64>)) -> bool {
        let task_id = harness_core::sync::lock_or_recover(&self.project_tasks, "tg project tasks")
            .get(&key)
            .map(|t| t.task_id.clone());
        let Some(task_id) = task_id else {
            return false;
        };
        self.core
            .fleet
            .cancel_task(
                &task_id,
                crate::fleet::server::CancelAuthority::AdminFull,
                None,
                None,
                None,
            )
            .unwrap_or(false)
    }

    fn bump_send_seq(&self, chat_id: i64, thread_id: Option<i64>) -> u64 {
        let mut seqs = self
            .chat_send_seq
            .lock()
            .expect("chat_send_seq lock poisoned");
        if seqs.len() >= 4096 && !seqs.contains_key(&(chat_id, thread_id)) {
            seqs.clear();
        }
        let entry = seqs.entry((chat_id, thread_id)).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    pub(crate) fn current_send_seq(&self, chat_id: i64, thread_id: Option<i64>) -> u64 {
        self.chat_send_seq
            .lock()
            .expect("chat_send_seq lock poisoned")
            .get(&(chat_id, thread_id))
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn has_newer_message_after(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        seq: u64,
    ) -> bool {
        self.current_send_seq(chat_id, thread_id) > seq
    }

    pub(crate) async fn delete_message(
        &self,
        chat_id: i64,
        message_id: i64,
    ) -> Result<bool, TelegramError> {
        let Some(client) = &self.client else {
            return Err(TelegramError::InvalidInput(
                "telegram client not configured".to_string(),
            ));
        };
        self.rate_limiter.acquire(chat_id).await;
        match client.delete_message(chat_id, message_id).await {
            Ok(deleted) => Ok(deleted),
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

    fn record_rate_limit(&self, chat_id: i64, retry_after_secs: u64) {
        self.metrics.rate_limits_429.fetch_add(1, Ordering::Relaxed);
        self.rate_limiter
            .pause_chat(chat_id, Duration::from_secs(retry_after_secs));
    }

    async fn send_no_preview_once(
        &self,
        client: &TelegramClient,
        chat_id: i64,
        thread_id: Option<i64>,
        reply_to: Option<i64>,
        html: String,
    ) -> Result<Message, TelegramError> {
        self.rate_limiter.acquire(chat_id).await;
        match client
            .send_message_no_preview(chat_id, thread_id, reply_to, html)
            .await
        {
            Ok(msg) => {
                self.metrics.messages_sent.fetch_add(1, Ordering::Relaxed);
                self.bump_send_seq(chat_id, thread_id);
                Ok(msg)
            }
            Err(TelegramError::RateLimited {
                retry_after_secs,
                description,
            }) => {
                self.record_rate_limit(chat_id, retry_after_secs);
                Err(TelegramError::RateLimited {
                    retry_after_secs,
                    description,
                })
            }
            Err(err) => Err(err),
        }
    }

    async fn send_with_retry(
        &self,
        client: &TelegramClient,
        chat_id: i64,
        thread_id: Option<i64>,
        reply_to: Option<i64>,
        html: String,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> Result<Message, TelegramError> {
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
                    self.bump_send_seq(chat_id, thread_id);
                    return Ok(msg);
                }
                Err(TelegramError::RateLimited {
                    retry_after_secs, ..
                }) if attempt == 0 => {
                    self.record_rate_limit(chat_id, retry_after_secs);
                }
                Err(err) => return Err(err),
            }
        }
        Err(TelegramError::RateLimited {
            retry_after_secs: 5,
            description: "rate limited after retry".to_string(),
        })
    }

    async fn edit_once(
        &self,
        client: &TelegramClient,
        chat_id: i64,
        message_id: i64,
        html: String,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> Result<Value, TelegramError> {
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
                self.record_rate_limit(chat_id, retry_after_secs);
                Err(TelegramError::RateLimited {
                    retry_after_secs,
                    description,
                })
            }
            Err(err) => Err(err),
        }
    }

    pub(crate) async fn send_html_no_preview(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        reply_to: Option<i64>,
        html: String,
    ) -> Result<Message, TelegramError> {
        let Some(client) = &self.client else {
            return Err(TelegramError::InvalidInput(
                "telegram client not configured".to_string(),
            ));
        };
        match self
            .send_no_preview_once(client, chat_id, thread_id, reply_to, html.clone())
            .await
        {
            Ok(msg) => Ok(msg),
            Err(ref err) if err.is_parse_entities_error() => {
                eprintln!(
                    "[telegram] HTML parse rejected in send_html_no_preview, retrying as escaped plain text: {}",
                    render::redact_for_telegram(&err.to_string(), self.token_str())
                );
                let chunks = render::fallback_plain_html_chunks(&html, render::MAX_CHUNK_CHARS);
                let mut last_msg = None;
                for chunk in chunks {
                    let msg = self
                        .send_no_preview_once(client, chat_id, thread_id, reply_to, chunk)
                        .await?;
                    last_msg = Some(msg);
                }
                last_msg.ok_or_else(|| {
                    TelegramError::InvalidInput("empty fallback message".to_string())
                })
            }
            Err(err) => Err(err),
        }
    }

    /// Boxed here, not by the ~100 callers whose frames it would otherwise bloat.
    pub(crate) fn send_html<'a>(
        &'a self,
        chat_id: i64,
        thread_id: Option<i64>,
        reply_to: Option<i64>,
        html: String,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> BoxFuture<'a, Result<Message, TelegramError>> {
        Box::pin(async move {
            let Some(client) = &self.client else {
                return Err(TelegramError::InvalidInput(
                    "telegram client not configured".to_string(),
                ));
            };
            match self
                .send_with_retry(
                    client,
                    chat_id,
                    thread_id,
                    reply_to,
                    html.clone(),
                    reply_markup.clone(),
                )
                .await
            {
                Ok(msg) => Ok(msg),
                Err(ref err) if err.is_parse_entities_error() => {
                    eprintln!(
                        "[telegram] HTML parse rejected in send_html, retrying as escaped plain text: {}",
                        render::redact_for_telegram(&err.to_string(), self.token_str())
                    );
                    let chunks = render::fallback_plain_html_chunks(&html, render::MAX_CHUNK_CHARS);
                    let total = chunks.len();
                    let mut last_msg = None;
                    for (idx, chunk) in chunks.into_iter().enumerate() {
                        let markup = if idx + 1 == total {
                            reply_markup.clone()
                        } else {
                            None
                        };
                        let msg = self
                            .send_with_retry(client, chat_id, thread_id, reply_to, chunk, markup)
                            .await?;
                        last_msg = Some(msg);
                    }
                    last_msg.ok_or_else(|| {
                        TelegramError::InvalidInput("empty fallback message".to_string())
                    })
                }
                Err(err) => Err(err),
            }
        })
    }

    /// Boxed for the same reason as [`Self::send_html`].
    pub(crate) fn edit_html<'a>(
        &'a self,
        chat_id: i64,
        message_id: i64,
        html: String,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> BoxFuture<'a, Result<Value, TelegramError>> {
        Box::pin(async move {
            let Some(client) = &self.client else {
                return Err(TelegramError::InvalidInput(
                    "telegram client not configured".to_string(),
                ));
            };
            match self
                .edit_once(
                    client,
                    chat_id,
                    message_id,
                    html.clone(),
                    reply_markup.clone(),
                )
                .await
            {
                Ok(v) => Ok(v),
                Err(ref err) if err.is_parse_entities_error() => {
                    eprintln!(
                        "[telegram] HTML parse rejected in edit_html, retrying as escaped plain text: {}",
                        render::redact_for_telegram(&err.to_string(), self.token_str())
                    );
                    let fallback =
                        render::fallback_plain_html_chunks(&html, render::MAX_CHUNK_CHARS)
                            .into_iter()
                            .next()
                            .unwrap_or_default();
                    self.edit_once(client, chat_id, message_id, fallback, reply_markup)
                        .await
                }
                Err(err) => Err(err),
            }
        })
    }

    /// Like [`Self::edit_html`] for progress edits that must never starve other sends: when no
    /// outbound rate-limit token is available right now it returns `Ok(None)` without waiting
    /// or touching the network. A 429 is still recorded like in `edit_once`.
    pub(crate) async fn edit_html_if_ready(
        &self,
        chat_id: i64,
        message_id: i64,
        html: String,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> Result<Option<Value>, TelegramError> {
        let Some(client) = &self.client else {
            return Err(TelegramError::InvalidInput(
                "telegram client not configured".to_string(),
            ));
        };
        if !self.rate_limiter.try_acquire_now(chat_id) {
            return Ok(None);
        }
        match client
            .edit_message_text(chat_id, message_id, html.clone(), reply_markup.clone())
            .await
        {
            Ok(v) => Ok(Some(v)),
            Err(TelegramError::RateLimited {
                retry_after_secs,
                description,
            }) => {
                self.record_rate_limit(chat_id, retry_after_secs);
                Err(TelegramError::RateLimited {
                    retry_after_secs,
                    description,
                })
            }
            Err(ref err) if err.is_parse_entities_error() => {
                if !self.rate_limiter.try_acquire_now(chat_id) {
                    return Ok(None);
                }
                let fallback = render::fallback_plain_html_chunks(&html, render::MAX_CHUNK_CHARS)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                match client
                    .edit_message_text(chat_id, message_id, fallback, reply_markup)
                    .await
                {
                    Ok(v) => Ok(Some(v)),
                    Err(TelegramError::RateLimited {
                        retry_after_secs,
                        description,
                    }) => {
                        self.record_rate_limit(chat_id, retry_after_secs);
                        Err(TelegramError::RateLimited {
                            retry_after_secs,
                            description,
                        })
                    }
                    Err(err) => Err(err),
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Boxed for the same reason as [`Self::send_html`].
    pub(crate) fn answer_callback<'a>(
        &'a self,
        callback_query_id: &'a str,
        text: Option<String>,
        show_alert: bool,
    ) -> BoxFuture<'a, Result<bool, TelegramError>> {
        Box::pin(async move {
            let Some(client) = &self.client else {
                return Ok(false);
            };
            client
                .answer_callback_query(callback_query_id, text, show_alert)
                .await
        })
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
        self.bump_send_seq(chat_id, thread_id);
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

fn cap_and_escape_caption(raw: &str, bot_token: Option<&str>) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    let redacted = render::redact_for_telegram(raw, bot_token);
    let mut out = String::with_capacity(redacted.len().min(MAX_CAPTION_CHARS));
    let mut chars_used = 0usize;
    for ch in redacted.chars() {
        let (piece, w) = match ch {
            '&' => ("&amp;", 5),
            '<' => ("&lt;", 4),
            '>' => ("&gt;", 4),
            _ => ("", 1),
        };
        if chars_used + w > MAX_CAPTION_CHARS {
            break;
        }
        if piece.is_empty() {
            out.push(ch);
        } else {
            out.push_str(piece);
        }
        chars_used += w;
    }
    (!out.is_empty()).then_some(out)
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
            "approval_delete_after_secs": c.approval_delete_after_secs,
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
            "approval_delete_after_secs": config::DEFAULT_APPROVAL_DELETE_AFTER_SECS,
            "metrics": TelegramMetricsSnapshot::default(),
        }),
    }
}
