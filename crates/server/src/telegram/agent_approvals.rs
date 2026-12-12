//! Always-on Main Agent approval forwarder.
//!
//! Main Agent approval cards (`apr_N`) used to be posted only from inside a per-turn
//! `stream_turn` loop, so server-originated turns (handoff reports, schedules) never produced
//! a card and Telegram-originated turns could starve cards behind rate-limited progress edits
//! or lose them on a broadcast `Lagged`. This module owns the cards instead: one background
//! task, independent of any turn, forwards every `approval_request` of the Main Agent to
//! Telegram immediately and reconciles against the live pending set after a lag.
//!
//! SECURITY INVARIANT (D4): the forwarder subscribes ONLY to the redacted `events_tx` stream
//! via `AdminAgent::subscribe(None)` (Viewer level), NEVER to `admin_events_tx`.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::admin::agent::AdminAgent;
use crate::fleet::tokens::AdminLevel;
use crate::main_agent::MainAgentHub;
use crate::telegram::interact::{
    ExternalTarget, InteractionKind, InteractionStore, PendingInteraction,
};
use crate::telegram::notify::approval_allowed_users;
use crate::telegram::render::redact_for_telegram;
use crate::telegram::{Target, TelegramHub, select_target_chats};

/// Largest number of remembered per-chat Main turn origins before the map is reset.
const MAX_TURN_ORIGINS: usize = 256;

/// Parses a `required_level` event field: missing or invalid means `Admin`; anything lower
/// than `Operator` is raised to `Operator` (buttons are never offered below that).
pub(crate) fn parse_required_level(value: Option<&Value>) -> AdminLevel {
    value
        .cloned()
        .and_then(|v| serde_json::from_value::<AdminLevel>(v).ok())
        .map(|lvl| lvl.max(AdminLevel::Operator))
        .unwrap_or(AdminLevel::Admin)
}

/// Claim on `(chat_id, req_id)` so concurrent event + reconcile posts cannot duplicate a card.
/// Released on drop (after the interaction is inserted or the raced message cleaned up).
struct InflightClaim<'a> {
    hub: &'a TelegramHub,
    key: (i64, String),
}

impl<'a> InflightClaim<'a> {
    fn claim(hub: &'a TelegramHub, chat_id: i64, req_id: &str) -> Option<Self> {
        let key = (chat_id, req_id.to_string());
        let mut set =
            harness_core::sync::lock_or_recover(&hub.agent_card_inflight, "tg agent card inflight");
        if !set.insert(key.clone()) {
            return None;
        }
        drop(set);
        Some(Self { hub, key })
    }
}

impl Drop for InflightClaim<'_> {
    fn drop(&mut self) {
        harness_core::sync::lock_or_recover(
            &self.hub.agent_card_inflight,
            "tg agent card inflight",
        )
        .remove(&self.key);
    }
}

impl TelegramHub {
    /// Records where the Main turn started from `chat_id` came from, so the forwarder can post
    /// its cards into the same topic and as a reply to the same message. Returns the previous
    /// entry so a failed turn start can restore it.
    pub(crate) fn set_main_turn_origin(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        reply_to: Option<i64>,
    ) -> Option<(Option<i64>, Option<i64>)> {
        let mut map =
            harness_core::sync::lock_or_recover(&self.main_turn_origin, "tg main turn origin");
        if map.len() >= MAX_TURN_ORIGINS && !map.contains_key(&chat_id) {
            map.clear();
        }
        map.insert(chat_id, (thread_id, reply_to))
    }

    /// Undoes [`Self::set_main_turn_origin`] after the turn did not start.
    pub(crate) fn restore_main_turn_origin(
        &self,
        chat_id: i64,
        previous: Option<(Option<i64>, Option<i64>)>,
    ) {
        let mut map =
            harness_core::sync::lock_or_recover(&self.main_turn_origin, "tg main turn origin");
        match previous {
            Some(prev) => {
                map.insert(chat_id, prev);
            }
            None => {
                map.remove(&chat_id);
            }
        }
    }

    fn main_turn_origin(&self, chat_id: i64) -> (Option<i64>, Option<i64>) {
        harness_core::sync::lock_or_recover(&self.main_turn_origin, "tg main turn origin")
            .get(&chat_id)
            .copied()
            .unwrap_or((None, None))
    }

    /// Starts the always-on Main Agent approval forwarder (idempotent).
    ///
    /// Subscribes ONLY to the Main Agent's redacted `events_tx` (never `admin_events_tx`).
    pub fn attach_main_agent(self: &Arc<Self>, main: Arc<MainAgentHub>) {
        if self.main_attached.swap(true, Ordering::AcqRel) {
            return;
        }
        // SECURITY INVARIANT (D4): `subscribe(None)` is the redacted Viewer stream.
        // Subscribed here, synchronously, so no event between attach and task start is lost.
        let (_replay, rx) = main.agent().subscribe(None);
        let task = run_forwarder(Arc::clone(self), main, rx, self.shutdown_tx.subscribe());
        self.tasks.lock().expect("tasks lock poisoned").push(task);
    }
}

fn run_forwarder(
    hub: Arc<TelegramHub>,
    main: Arc<MainAgentHub>,
    mut rx: tokio::sync::broadcast::Receiver<crate::admin::agent::AdminAgentEvent>,
    mut sd: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        // Anything already pending when the forwarder starts gets a card too.
        reconcile(&hub, &main);
        loop {
            tokio::select! {
                _ = sd.changed() => {
                    if *sd.borrow() {
                        break;
                    }
                }
                ev = rx.recv() => {
                    match ev {
                        Ok(ev) => handle_event(&hub, &main, &ev.payload),
                        Err(RecvError::Lagged(_)) => reconcile(&hub, &main),
                        Err(RecvError::Closed) => break,
                    }
                }
            }
        }
    })
}

/// Never awaits network I/O: every Telegram call happens in a spawned task.
fn handle_event(hub: &Arc<TelegramHub>, main: &Arc<MainAgentHub>, payload: &Value) {
    let str_of = |k: &str| payload.get(k).and_then(|v| v.as_str());
    match str_of("kind") {
        Some("approval_request") => {
            let req_id = str_of("req_id").unwrap_or("").to_string();
            if req_id.is_empty() {
                return;
            }
            spawn_post(
                hub,
                main,
                req_id,
                str_of("tool").unwrap_or("tool").to_string(),
                str_of("summary").unwrap_or("").to_string(),
                parse_required_level(payload.get("required_level")),
            );
        }
        Some("approval_resolved") => {
            let Some(req_id) = str_of("req_id").map(ToString::to_string) else {
                return;
            };
            let allowed = payload
                .get("allowed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let by = str_of("by").unwrap_or("operator").to_string();
            let source = str_of("source").unwrap_or("web").to_string();
            let hub = Arc::clone(hub);
            tokio::spawn(async move {
                hub.sync_external_resolution(
                    ExternalTarget::AgentApproval(&req_id),
                    allowed,
                    &by,
                    &source,
                )
                .await;
            });
        }
        _ => {}
    }
}

/// After a broadcast lag the exact missed events are unknown: post a card for every approval
/// that is still pending. The per-`(chat, req_id)` dedup makes this idempotent.
fn reconcile(hub: &Arc<TelegramHub>, main: &Arc<MainAgentHub>) {
    for view in main.agent().status().pending_approvals {
        spawn_post(
            hub,
            main,
            view.req_id,
            view.tool,
            view.summary,
            view.required_level.max(AdminLevel::Operator),
        );
    }
}

fn spawn_post(
    hub: &Arc<TelegramHub>,
    main: &Arc<MainAgentHub>,
    req_id: String,
    tool: String,
    summary: String,
    required_level: AdminLevel,
) {
    let hub = Arc::clone(hub);
    let main = Arc::clone(main);
    tokio::spawn(async move {
        post_main_approval(&hub, &main, req_id, tool, summary, required_level).await;
    });
}

/// One card destination: `(chat_id, thread_id, reply_to, allowed_users)`.
type CardTarget = (i64, Option<i64>, Option<i64>, Vec<i64>);

fn card_targets(hub: &TelegramHub, main: &MainAgentHub) -> Vec<CardTarget> {
    // The active turn came from a Telegram chat: the card goes right there.
    if let Some(chat_id) = main.telegram_reply_chat() {
        let (thread_id, reply_to) = hub.main_turn_origin(chat_id);
        let allowed = hub.allowed_users_for_chat(chat_id, thread_id);
        return vec![(chat_id, thread_id, reply_to, allowed)];
    }
    // Web / ctl / schedule / handoff turns: approval Admin chats only (never Notify chats),
    // and never a button card nobody is allowed to press.
    let cfg = hub.config();
    select_target_chats(&cfg, &Target::ApprovalAdmins, None)
        .into_iter()
        .filter_map(|chat| {
            let allowed = approval_allowed_users(&chat, &cfg);
            (!allowed.is_empty()).then_some((chat.id, chat.thread_id, None, allowed))
        })
        .collect()
}

async fn post_main_approval(
    hub: &Arc<TelegramHub>,
    main: &Arc<MainAgentHub>,
    req_id: String,
    tool: String,
    summary: String,
    required_level: AdminLevel,
) {
    let agent = main.agent();
    if !agent.is_approval_pending(&req_id) {
        return;
    }
    if !hub.is_enabled() || hub.client().is_none() {
        return;
    }
    let targets = card_targets(hub, main);
    let mut handles = Vec::with_capacity(targets.len());
    // One task per chat: a rate-limited chat must not delay the others.
    for (chat_id, thread_id, reply_to, allowed) in targets {
        let hub = Arc::clone(hub);
        let agent = Arc::clone(agent);
        let (req_id, tool, summary) = (req_id.clone(), tool.clone(), summary.clone());
        handles.push(tokio::spawn(async move {
            post_agent_approval_card(
                &hub,
                &agent,
                chat_id,
                thread_id,
                reply_to,
                allowed,
                &req_id,
                &tool,
                &summary,
                required_level,
            )
            .await;
        }));
    }
    for handle in handles {
        let _ = handle.await;
    }
}

/// Posts one Agent Approval card (`🤖 Agent Approval Needed` with Approve/Deny buttons) and
/// registers its [`PendingInteraction`]. Returns the interaction nonce when a card is live.
///
/// Skips when the approval is no longer pending, was recently resolved, already has a live card
/// in `chat_id`, or another task is posting it right now. If the approval resolves while the
/// message is in flight, the raced message is cleaned up and `None` is returned.
///
/// Buttons keep `min_level = required_level` (at least `Operator`); the approve path
/// (`AdminAgent::approve_with_source`) still enforces the level (G11).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn post_agent_approval_card(
    hub: &Arc<TelegramHub>,
    agent: &Arc<AdminAgent>,
    chat_id: i64,
    thread_id: Option<i64>,
    reply_to: Option<i64>,
    allowed_users: Vec<i64>,
    req_id: &str,
    tool: &str,
    summary: &str,
    required_level: AdminLevel,
) -> Option<String> {
    if req_id.is_empty() {
        return None;
    }
    let ext = ExternalTarget::AgentApproval(req_id);
    // Claim first, then check: the claim serialises event + reconcile posts for this chat.
    let _claim = InflightClaim::claim(hub, chat_id, req_id)?;
    if !agent.is_approval_pending(req_id)
        || hub.interactions.was_recently_resolved(ext)
        || hub
            .interactions
            .has_active_external(chat_id, ext, Instant::now())
    {
        return None;
    }

    let nonce = InteractionStore::generate_nonce();
    let kb = InteractionStore::approve_deny_keyboard(&nonce);
    let html = format!(
        "🤖 <b>Agent Approval Needed</b>\n<b>ID:</b> <code>{}</code>\n<b>Tool:</b> <code>{}</code>\n<b>Summary:</b> {}",
        hub.safe_html(req_id),
        hub.safe_html(tool),
        hub.safe_html(summary),
    );
    let sent = match hub
        .send_html(chat_id, thread_id, reply_to, html.clone(), Some(kb))
        .await
    {
        Ok(sent) => sent,
        Err(err) => {
            eprintln!(
                "[telegram] failed to post agent approval card: {}",
                redact_for_telegram(&err.to_string(), hub.token_str())
            );
            return None;
        }
    };
    if !agent.is_approval_pending(req_id) || hub.interactions.was_recently_resolved(ext) {
        hub.cleanup_raced_approval_message(chat_id, sent.message_id, &html)
            .await;
        return None;
    }
    hub.interactions.insert(PendingInteraction {
        nonce: nonce.clone(),
        kind: InteractionKind::AgentApproval {
            agent: Arc::clone(agent),
            req_id: req_id.to_string(),
            summary: summary.to_string(),
        },
        chat_id,
        message_id: sent.message_id,
        allowed_users,
        min_level: required_level.max(AdminLevel::Operator),
        expires_at: Instant::now() + Duration::from_secs(hub.approval_ttl_secs()),
        base_html: html,
    });
    Some(nonce)
}
