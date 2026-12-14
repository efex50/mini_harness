//! Bridge side of the Path 1 `main` tab, the local design loop and provisioning commands.

use super::*;
use crate::design::{DesignArgs, DesignPlan, DesignReply, DesignUpdate, start_design};
use crate::main_client::{MainApproval, MainClient, MainEvent, history_events, pending_approvals};
use repl_core::TranscriptReducer;

const MAIN_HISTORY_LIMIT: usize = 200;
const MAX_DESIGNS: usize = 4;

/// State of a tab attached to the server's main agent. Its transcript has its own reducer
/// because turns may be started by other front-ends, which `ReplCore` cannot follow.
#[derive(Default)]
pub(super) struct MainTab {
    client: Option<MainClient>,
    pub(super) reducer: TranscriptReducer,
    turn: u64,
    turn_open: bool,
    /// Server `req_id` to local approval id.
    requests: BTreeMap<String, u64>,
}

pub(super) struct DesignRun {
    tab: String,
    replies: mpsc::UnboundedSender<DesignReply>,
    /// Parameters of the pending `design/ask`, resent when the view is rebuilt.
    ask: Option<Value>,
}

/// A permission whose answer is forwarded to the server. Dropping it (tab closed, timed out,
/// answered elsewhere) sends nothing.
fn main_permission(
    client: MainClient,
    approval: &MainApproval,
    tab: String,
    inbound: mpsc::Sender<Inbound>,
) -> (PendingPermission, JoinHandle<()>) {
    let (reply, answer) = tokio::sync::oneshot::channel();
    let req_id = approval.req_id.clone();
    let task = tokio::spawn(async move {
        let Ok(decision) = answer.await else {
            return;
        };
        let allow = !matches!(decision, PermissionDecision::Reject);
        if let Err(err) = client.approve(&req_id, allow).await {
            let event = TabEvent::Output {
                label: "main/approve".into(),
                lang: "",
                result: Err(redact_secrets(&format!("{err:#}"))),
            };
            let _ = inbound
                .send(Inbound::event(Event::Tab { tab, event }))
                .await;
        }
    });
    let option = |id: &str, name: &str| crate::acp::types::PermissionOption {
        option_id: id.into(),
        name: name.into(),
        kind: id.into(),
    };
    let pending = PendingPermission {
        title: format!(
            "main: {} (level {})",
            approval.tool, approval.required_level
        ),
        kind: Some("main".into()),
        summary: approval.summary.clone(),
        options: vec![
            option("allow_once", "Allow once"),
            option("reject_once", "Reject"),
        ],
        input: Value::Null,
        reply,
    };
    (pending, task)
}

impl UiActor {
    pub(super) fn is_main_tab(&self, id: &str) -> bool {
        self.state.tabs.get(id).is_some_and(|t| t.main.is_some())
    }

    pub(super) fn connect_main(&mut self, id: &str) {
        let Some(target) = self.cfg.main.clone() else {
            return;
        };
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        if tab.connecting || tab.main.as_ref().is_none_or(|m| m.client.is_some()) {
            return;
        }
        tab.connecting = true;
        let inbound = self.inbound.clone();
        let tab_id = id.to_string();
        tab.tasks.push(tokio::spawn(async move {
            let send = async |event: TabEvent| {
                let event = Event::Tab {
                    tab: tab_id.clone(),
                    event,
                };
                inbound.send(Inbound::event(event)).await.is_ok()
            };
            let (client, mut events, attach) = match MainClient::connect(&target).await {
                Ok(connected) => connected,
                Err(err) => {
                    send(TabEvent::Failed(redact_secrets(&format!("{err:#}")))).await;
                    return;
                }
            };
            let mut history = history_events(&attach);
            let mut history_err = None;
            if history.is_empty() {
                match client.history(MAIN_HISTORY_LIMIT).await {
                    Ok(events) => history = events,
                    Err(err) => {
                        let msg = redact_secrets(&format!("{err:#}"));
                        tracing::warn!(
                            target: "mh::bridge",
                            tab = %tab_id,
                            "failed to load main history: {msg}"
                        );
                        history_err = Some(msg);
                    }
                }
            }
            let ready = TabEvent::MainReady {
                client,
                history,
                approvals: pending_approvals(&attach),
            };
            if !send(ready).await {
                return;
            }
            if let Some(msg) = history_err
                && !send(TabEvent::Output {
                    label: "main/history".into(),
                    lang: "",
                    result: Err(msg),
                })
                .await
            {
                return;
            }
            while let Some(event) = events.recv().await {
                if !send(TabEvent::Main(event)).await {
                    return;
                }
            }
            send(TabEvent::MainClosed).await;
        }));
        self.emit_tab_status(id);
    }

    pub(super) fn main_ready(
        &mut self,
        id: &str,
        client: MainClient,
        history: Vec<MainEvent>,
        approvals: Vec<MainApproval>,
    ) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        tab.connecting = false;
        let Some(main) = tab.main.as_mut() else {
            return;
        };
        main.client = Some(client);
        // The history replaces whatever an earlier connection had shown.
        let ops = main.reducer.clear();
        main.turn_open = false;
        self.main_patch(id, ops);
        for event in history {
            // Old approval requests are not actionable; `approvals` lists the live ones.
            if !matches!(
                event,
                MainEvent::ApprovalRequest(_) | MainEvent::ApprovalResolved { .. }
            ) {
                self.main_event(id, event);
            }
        }
        for approval in approvals {
            self.main_event(id, MainEvent::ApprovalRequest(approval));
        }
        self.tab_notice(id, NoticeLevel::Info, "attached to the main agent");
        let pending: Vec<String> = self
            .state
            .tabs
            .get_mut(id)
            .map(|t| t.drain_pending_prompts())
            .unwrap_or_default();
        if !pending.is_empty() {
            let text = if pending.len() == 1 {
                pending[0].clone()
            } else {
                format_queued_prompts(&pending)
            };
            self.main_send_prompt(id, text);
        }
        self.main_status(id, None);
    }

    pub(super) fn main_closed(&mut self, id: &str) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        tab.connecting = false;
        if let Some(main) = tab.main.as_mut() {
            main.client = None;
        }
        let stale: Vec<u64> = self
            .state
            .tabs
            .get_mut(id)
            .and_then(|t| t.main.as_mut())
            .map(|m| std::mem::take(&mut m.requests).into_values().collect())
            .unwrap_or_default();
        for approval in stale {
            self.main_drop_approval(id, approval);
        }
        self.main_status(id, Some(false));
        self.tab_notice(
            id,
            NoticeLevel::Error,
            "connection to the main agent closed; submit again to reconnect",
        );
    }

    fn main_status(&mut self, id: &str, busy: Option<bool>) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let mut status = tab.status_input();
        if let Some(busy) = busy {
            status.busy = busy;
        }
        self.emit(id, ReplEvent::Status(status));
    }

    /// Sends reducer output of a main tab to the view.
    pub(super) fn main_patch(&mut self, id: &str, ops: Vec<TranscriptOp>) {
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        for op in &ops {
            record_event(tab, &ReplEvent::Transcript(op.clone()));
        }
        let mut wire: Vec<Value> = ops.into_iter().map(|op| wire_op(op, None)).collect();
        self.push_patch(id, &mut wire);
    }

    pub(super) fn main_event(&mut self, id: &str, event: MainEvent) {
        let Some(main) = self.state.tabs.get_mut(id).and_then(|t| t.main.as_mut()) else {
            return;
        };
        let mut ops = Vec::new();
        let opens_turn = matches!(
            event,
            MainEvent::TurnStart
                | MainEvent::Text(_)
                | MainEvent::Thought(_)
                | MainEvent::ToolStart { .. }
                | MainEvent::ToolEnd { .. }
        );
        let mut busy = None;
        if opens_turn && !main.turn_open {
            main.turn_open = true;
            main.turn += 1;
            busy = Some(true);
        }
        let turn = main.turn;
        let reducer = &mut main.reducer;
        match event {
            MainEvent::TurnStart => {}
            MainEvent::User(text) => {
                ops = reducer.push_complete(BlockKind::User, None, &text);
            }
            MainEvent::Text(text) => {
                ops = reducer.apply(&SessionEvent::TextDelta { turn, text });
            }
            MainEvent::Thought(text) => {
                if self.state.tabs.get(id).is_some_and(|t| t.show_thoughts) {
                    let main = self.state.tabs.get_mut(id).and_then(|t| t.main.as_mut());
                    if let Some(main) = main {
                        ops = main
                            .reducer
                            .apply(&SessionEvent::ThoughtDelta { turn, text });
                    }
                }
            }
            MainEvent::ToolStart { call_id, title } => {
                ops = reducer.apply(&SessionEvent::ToolStart {
                    turn,
                    call_id,
                    title,
                });
            }
            MainEvent::ToolEnd {
                call_id,
                ok,
                output,
            } => {
                if let Some(text) = output {
                    ops = reducer.apply(&SessionEvent::ToolDelta {
                        turn,
                        call_id: call_id.clone(),
                        text,
                    });
                }
                ops.extend(reducer.apply(&SessionEvent::ToolEnd { turn, call_id, ok }));
            }
            MainEvent::TurnDone {
                ok,
                stop_reason,
                error,
            } => {
                main.turn_open = false;
                busy = Some(false);
                let end = if ok {
                    SessionEvent::TurnEnd { turn }
                } else if stop_reason == "cancelled" {
                    SessionEvent::Interrupted { turn }
                } else {
                    SessionEvent::Error {
                        turn,
                        message: redact_secrets(&error.unwrap_or(stop_reason)),
                    }
                };
                ops = reducer.apply(&end);
            }
            MainEvent::ApprovalRequest(approval) => {
                self.main_add_approval(id, &approval);
            }
            MainEvent::ApprovalResolved {
                req_id,
                allowed,
                by,
            } => {
                if let Some(local) = main.requests.remove(&req_id) {
                    self.main_drop_approval(id, local);
                    let verb = if allowed { "approved" } else { "denied" };
                    self.tab_notice(id, NoticeLevel::Info, format!("{req_id} {verb} by {by}"));
                }
            }
            MainEvent::Provision(card) => {
                ops = reducer.push_complete(BlockKind::System, None, &card.line());
            }
            MainEvent::Notice(text) => {
                ops = reducer.push_complete(BlockKind::System, None, &text);
            }
            MainEvent::Error(text) => {
                ops = reducer.push_complete(BlockKind::Error, None, &redact_secrets(&text));
            }
            MainEvent::Reset => {
                main.turn_open = false;
                busy = Some(false);
                ops = reducer.clear();
            }
        }
        self.main_patch(id, ops);
        if busy.is_some() {
            self.main_status(id, busy);
        }
    }

    fn main_add_approval(&mut self, id: &str, approval: &MainApproval) {
        let inbound = self.inbound.clone();
        let expires = Instant::now() + self.cfg.approval_ttl;
        let Some(tab) = self.state.tabs.get_mut(id) else {
            return;
        };
        let Some(main) = tab.main.as_mut() else {
            return;
        };
        let Some(client) = main.client.clone() else {
            return;
        };
        if main.requests.contains_key(&approval.req_id) || tab.approvals.len() >= MAX_APPROVALS {
            return;
        }
        tab.next_approval += 1;
        let local = tab.next_approval;
        main.requests.insert(approval.req_id.clone(), local);
        let (pending, task) = main_permission(client, approval, id.to_string(), inbound);
        // The task ends by itself once the sender is used or dropped.
        drop(task);
        let diff = DiffData {
            path: approval.tool.clone(),
            filetype: String::new(),
            old: String::new(),
            new: format!("{}\nrequest: {}", approval.summary, approval.req_id),
        };
        let view = ApprovalView {
            id: local,
            tool: "main".into(),
            summary: pending.title.clone(),
            diff_hash: Some(diff_hash(&diff)),
            diff_path: Some(diff.path.clone()),
        };
        tab.approvals.insert(
            local,
            TabApproval {
                view: view.clone(),
                diff,
                pending,
                expires,
            },
        );
        self.state.dirty(Panel::Approvals);
        self.emit(id, ReplEvent::ApprovalRequested(view));
    }

    /// Removes an approval without answering it.
    pub(super) fn main_drop_approval(&mut self, id: &str, approval: u64) {
        let removed = self.state.tabs.get_mut(id).and_then(|t| {
            if let Some(main) = t.main.as_mut() {
                main.requests.retain(|_, v| *v != approval);
            }
            t.approvals.remove(&approval)
        });
        if removed.is_some() {
            self.emit(id, ReplEvent::ApprovalResolved { id: approval });
        }
    }

    fn main_send_prompt(&mut self, id: &str, text: String) {
        let inbound = self.inbound.clone();
        let tab_id = id.to_string();
        let pushed = {
            let Some(tab) = self.state.tabs.get_mut(id) else {
                return;
            };
            match tab.main.as_ref().and_then(|m| m.client.clone()) {
                Some(client) => {
                    tab.tasks.retain(|t| !t.is_finished());
                    tab.tasks.push(tokio::spawn(async move {
                        if let Err(err) = client.prompt(&text).await {
                            let event = TabEvent::Output {
                                label: "main/prompt".into(),
                                lang: "",
                                result: Err(redact_secrets(&format!("{err:#}"))),
                            };
                            let _ = inbound
                                .send(Inbound::event(Event::Tab { tab: tab_id, event }))
                                .await;
                        }
                    }));
                    None
                }
                None => Some(tab.pending_queue_push(text)),
            }
        };
        if let Some(result) = pushed {
            match result {
                Ok(_) => {
                    self.connect_main(id);
                    self.emit_queue_status(id);
                }
                Err(msg) => self.tab_notice(id, NoticeLevel::Warn, msg),
            }
        }
    }

    pub(super) fn main_cancel(&mut self, id: &str) {
        let client = {
            let Some(tab) = self.state.tabs.get_mut(id) else {
                return;
            };
            tab.pending_queue.clear();
            tab.main.as_ref().and_then(|m| m.client.clone())
        };
        self.sync_queue_status(id);
        if let Some(client) = client {
            let task = tokio::spawn(async move {
                if let Err(err) = client.cancel().await {
                    tracing::warn!(target: "mh::bridge", "main/cancel failed: {err:#}");
                }
            });
            if let Some(tab) = self.state.tabs.get_mut(id) {
                tab.tasks.push(task);
            } else {
                task.abort();
            }
        }
    }

    /// `/design` and `/provision` are unknown to `ReplCore`; a main tab sends everything else
    /// to the server. Returns `None` for input the core should handle.
    pub(super) fn orchestrator_submit(
        &mut self,
        id: &str,
        text: &str,
    ) -> Option<Result<Value, RpcError>> {
        let line = text.trim();
        let (command, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let rest = rest.trim();
        let result = match command {
            "/design" => self.design_start(id, &json!({"line": rest})),
            "/provision" => self.slash_provision(id, rest),
            _ if !self.is_main_tab(id) => return None,
            "/cancel" => {
                self.main_cancel(id);
                Ok(json!({"accepted": true}))
            }
            "/exit" | "/quit" => return None,
            _ if line.starts_with('/') => Err(invalid_params(format!(
                "{command} is not available in the main tab; open a new tab for it"
            ))),
            _ => {
                self.main_send_prompt(id, line.to_string());
                Ok(json!({"accepted": true}))
            }
        };
        if let Some(tab) = self.state.tabs.get_mut(id) {
            tab.history.push(line.to_string());
        }
        Some(result)
    }

    // ----- provisioning -----------------------------------------------------

    fn slash_provision(&mut self, id: &str, args: &str) -> Result<Value, RpcError> {
        let mut words = args.split_whitespace();
        let action = words.next().unwrap_or("list");
        let target = words.next();
        let usage = || invalid_params("usage: /provision list|approve <id>|deny <id>|claim <id>");
        if words.next().is_some() {
            return Err(usage());
        }
        let method = match (action, target) {
            ("list", None) => "admin/provision_list",
            ("approve", Some(_)) => "admin/provision_approve",
            ("deny", Some(_)) => "admin/provision_deny",
            ("claim", Some(_)) => "admin/provision_claim",
            _ => return Err(usage()),
        };
        self.admin_method(method, &json!({"tab": id, "id": target}))
    }

    pub(super) fn provision_method(
        &mut self,
        admin: Arc<AdminHttpClient>,
        tab: String,
        method: &str,
        params: &Value,
    ) -> Result<Value, RpcError> {
        let inbound = self.inbound.clone();
        let provision_id = if method == "admin/provision_list" {
            String::new()
        } else {
            let id = req_str(params, "id")?;
            validate_safe_id(id, "provision id").map_err(|e| invalid_params(e.to_string()))?;
            id.to_string()
        };
        // A claim can be shown only once, and a screen recording would keep it.
        if method == "admin/provision_claim" && self.cfg.screen_recorded {
            return Err((
                ERR_DENIED,
                "refusing to claim while --debug-cinema records the screen".into(),
            ));
        }
        let method = method.to_string();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            let fail = |e: anyhow::Error| redact_secrets(&format!("{e:#}"));
            let done = |label: String, result: Result<String, String>| Event::AdminActionDone {
                tab: tab.clone(),
                label,
                refresh_panel: None,
                result,
                token_created: None,
            };
            let event = match method.as_str() {
                "admin/provision_list" => {
                    let result = admin.list_provisions().await.map_err(fail).map(|list| {
                        if list.is_empty() {
                            "no provision requests".to_string()
                        } else {
                            list.iter()
                                .map(|p| p.card_line())
                                .collect::<Vec<_>>()
                                .join("\n")
                        }
                    });
                    Event::Tab {
                        tab: tab.clone(),
                        event: TabEvent::Output {
                            label: "/provision list".into(),
                            lang: "",
                            result,
                        },
                    }
                }
                "admin/provision_claim" => Event::ProvisionClaimed {
                    tab: tab.clone(),
                    result: admin.claim_provision(&provision_id).await.map_err(fail),
                    id: provision_id,
                },
                "admin/provision_approve" => done(
                    format!("provision {provision_id} approve"),
                    admin
                        .approve_provision(&provision_id)
                        .await
                        .map_err(fail)
                        .map(|_| "ok".into()),
                ),
                _ => done(
                    format!("provision {provision_id} deny"),
                    admin
                        .deny_provision(&provision_id)
                        .await
                        .map_err(fail)
                        .map(|_| "ok".into()),
                ),
            };
            let _ = inbound.send(Inbound::event(event)).await;
        }));
        Ok(json!({"accepted": true}))
    }

    // ----- design loop ------------------------------------------------------

    /// `design/start {tab, line}` or `{tab, brief}`.
    pub(super) fn design_start(&mut self, id: &str, params: &Value) -> Result<Value, RpcError> {
        let args = match opt_str(params, "line")? {
            Some(line) => DesignArgs::parse_line(line)
                .map_err(|e| invalid_params(redact_secrets(&format!("{e:#}"))))?,
            None => DesignArgs {
                brief: vec![req_str(params, "brief")?.to_string()],
                ..DesignArgs::default()
            },
        };
        if self.state.designs.len() >= MAX_DESIGNS {
            return Err((ERR_DENIED, "too many designs running".into()));
        }
        let cwd = self
            .workspace_guard(id)
            .or_else(|| self.cfg.session.as_ref().map(|s| &s.guard))
            .map(|g| g.root().to_path_buf())
            .ok_or_else(|| {
                (
                    ERR_DENIED,
                    "no workspace; restart `ui` without --no-connect".to_string(),
                )
            })?;
        let plan = DesignPlan::load(&args, &cwd, Some(&self.settings_path()))
            .map_err(|e| invalid_params(redact_secrets(&format!("{e:#}"))))?;
        let mut handle =
            start_design(plan).map_err(|e| (ERR_DENIED, redact_secrets(&format!("{e:#}"))))?;
        let design = handle.id.clone();
        self.state.designs.insert(
            design.clone(),
            DesignRun {
                tab: id.to_string(),
                replies: handle.replies.clone(),
                ask: None,
            },
        );
        self.push_block(
            id,
            BlockKind::System,
            &format!(
                "design {design} started; artifacts: {}",
                handle.dir.display()
            ),
        );
        let inbound = self.inbound.clone();
        let tab = id.to_string();
        let run = design.clone();
        // Only the actor keeps a reply sender, so that dropping it cancels the design.
        drop(handle.replies);
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            while let Some(update) = handle.updates.recv().await {
                let event = TabEvent::Design {
                    id: run.clone(),
                    update,
                };
                let event = Event::Tab {
                    tab: tab.clone(),
                    event,
                };
                if inbound.send(Inbound::event(event)).await.is_err() {
                    break;
                }
            }
        }));
        Ok(json!({"accepted": true, "id": design}))
    }

    /// `design/reply {id, ask_id, choice?, text?}` or `{id, cancel: true}`; `choice` is the
    /// zero-based option index.
    pub(super) fn design_reply(&mut self, params: &Value) -> Result<Value, RpcError> {
        let id = req_str(params, "id")?;
        let run = self
            .state
            .designs
            .get_mut(id)
            .ok_or_else(|| invalid_params(format!("unknown design `{id}`")))?;
        let reply = if params.get("cancel").and_then(Value::as_bool) == Some(true) {
            DesignReply::Cancel
        } else {
            let ask_id = req_str(params, "ask_id")?.to_string();
            if run.ask.as_ref().is_none_or(|a| a["ask_id"] != ask_id) {
                return Err((ERR_STALE_APPROVAL, "that question is no longer open".into()));
            }
            DesignReply::Answer {
                ask_id,
                choice: u64_param(params, &["choice"]).and_then(|c| usize::try_from(c).ok()),
                text: opt_str(params, "text")?.map(str::to_string),
            }
        };
        run.ask = None;
        run.replies
            .send(reply)
            .map_err(|_| (ERR_DENIED, "the design has already ended".to_string()))?;
        Ok(json!({"ok": true}))
    }

    pub(super) fn design_update(&mut self, tab: &str, id: String, update: DesignUpdate) {
        match update {
            DesignUpdate::Progress { phase, summary } => {
                let line = format!("design {id} · {phase}: {summary}");
                self.push_block(tab, BlockKind::System, &line);
            }
            DesignUpdate::Draft { rev, .. } => {
                self.tab_notice(tab, NoticeLevel::Info, format!("design {id}: draft r{rev}"));
            }
            DesignUpdate::Ledger(_) => {}
            DesignUpdate::Ask(ask) => {
                let params = json!({
                    "tab": tab,
                    "id": id,
                    "ask_id": ask.ask_id,
                    "question": ask.question,
                    "options": ask.options,
                });
                if let Some(run) = self.state.designs.get_mut(&id) {
                    run.ask = Some(params.clone());
                    self.notify_ui("design/ask", params);
                }
            }
            DesignUpdate::Done(report) => {
                self.state.designs.remove(&id);
                self.push_block(tab, BlockKind::System, &report.summary());
                self.notify_ui("design/done", json!({"tab": tab, "id": id}));
            }
        }
    }

    pub(super) fn resend_design_asks(&mut self, tab: &str) {
        let asks: Vec<Value> = self
            .state
            .designs
            .values()
            .filter(|run| run.tab == tab)
            .filter_map(|run| run.ask.clone())
            .collect();
        for ask in asks {
            self.notify_ui("design/ask", ask);
        }
    }

    /// Dropping the reply sender cancels the tab's designs.
    pub(super) fn cancel_designs(&mut self, tab: &str) {
        self.state.designs.retain(|_, run| run.tab != tab);
    }
}
