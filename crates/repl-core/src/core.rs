//! The Sans-IO state machine: `handle(CoreInput) -> Vec<Effect>`.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::api::{
    ApprovalDecision, BlockKind, BusyPolicy, Catalog, CatalogItem, CoreInput, Effect, FinishStatus,
    NoticeLevel, ReplCommand, ReplEvent, SessionEvent, StatusSnapshot, TranscriptBlock,
    TranscriptOp, UiIntent,
};
use crate::approval::{ApprovalError, ApprovalQueue, ApprovalView};
use crate::reducer::TranscriptReducer;
use crate::slash::{
    CompletionProvider, ParsedSlash, SLASH_COMMANDS, SlashCompleter, help_text, parse_slash,
};

/// Maximum prompts and commands waiting for the current turn to end.
pub const QUEUE_CAP: usize = 8;
/// How long a cancelled turn may take to acknowledge before the core gives up waiting.
pub const CANCEL_DEADLINE_MS: u64 = 5000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreState {
    Idle,
    Streaming,
    AwaitingApproval,
    Cancelling,
}

/// Everything a frontend needs to redraw from scratch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreSnapshot {
    pub state: CoreState,
    pub turn: u64,
    pub blocks: Vec<TranscriptBlock>,
    pub status: StatusSnapshot,
    pub catalog: Catalog,
    pub approvals: Vec<ApprovalView>,
    pub queued: Vec<String>,
}

enum Phase {
    Idle,
    Turn,
    Cancelling { token: u64 },
}

pub struct ReplCore {
    reducer: TranscriptReducer,
    approvals: ApprovalQueue,
    phase: Phase,
    turn: u64,
    /// Submitted lines waiting for idle.
    queue: VecDeque<String>,
    status: StatusSnapshot,
    catalog: Catalog,
    /// Open picker: id and the command its value completes.
    pick: Option<(u64, &'static str)>,
    next_token: u64,
}

impl Default for ReplCore {
    fn default() -> Self {
        Self::new()
    }
}

fn notice(level: NoticeLevel, text: impl Into<String>) -> Effect {
    Effect::Emit(ReplEvent::Notice {
        level,
        text: text.into(),
    })
}

fn intent(intent: UiIntent) -> Effect {
    Effect::Emit(ReplEvent::Intent(intent))
}

fn emit_ops(ops: Vec<TranscriptOp>, fx: &mut Vec<Effect>) {
    fx.extend(
        ops.into_iter()
            .map(|op| Effect::Emit(ReplEvent::Transcript(op))),
    );
}

fn with_commands(mut catalog: Catalog) -> Catalog {
    catalog.commands = SLASH_COMMANDS.iter().map(|s| s.info()).collect();
    catalog
}

impl ReplCore {
    pub fn new() -> Self {
        Self {
            reducer: TranscriptReducer::new(),
            approvals: ApprovalQueue::new(),
            phase: Phase::Idle,
            turn: 0,
            queue: VecDeque::new(),
            status: StatusSnapshot::default(),
            catalog: with_commands(Catalog::default()),
            pick: None,
            next_token: 0,
        }
    }

    pub fn state(&self) -> CoreState {
        match self.phase {
            Phase::Idle => CoreState::Idle,
            Phase::Turn if self.approvals.is_empty() => CoreState::Streaming,
            Phase::Turn => CoreState::AwaitingApproval,
            Phase::Cancelling { .. } => CoreState::Cancelling,
        }
    }

    pub fn completer(&self) -> Arc<dyn CompletionProvider> {
        Arc::new(SlashCompleter)
    }

    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub fn snapshot(&self) -> CoreSnapshot {
        CoreSnapshot {
            state: self.state(),
            turn: self.turn,
            blocks: self.reducer.blocks().to_vec(),
            status: self.current_status(),
            catalog: self.catalog.clone(),
            approvals: self.approvals.pending().cloned().collect(),
            queued: self.queue.iter().cloned().collect(),
        }
    }

    pub fn handle(&mut self, input: CoreInput) -> Vec<Effect> {
        let before = self.current_status();
        let mut fx = Vec::new();
        match input {
            CoreInput::Cmd(command) => self.command(command, &mut fx),
            CoreInput::Session(event) => self.session(event, &mut fx),
            CoreInput::Timer(token) => self.timer(token, &mut fx),
        }
        let after = self.current_status();
        if after != before {
            fx.push(Effect::Emit(ReplEvent::Status(after)));
        }
        fx
    }

    fn busy(&self) -> bool {
        !matches!(self.phase, Phase::Idle)
    }

    fn current_status(&self) -> StatusSnapshot {
        StatusSnapshot {
            busy: self.busy(),
            queued: self.queue.len(),
            ..self.status.clone()
        }
    }

    fn command(&mut self, command: ReplCommand, fx: &mut Vec<Effect>) {
        match command {
            ReplCommand::Submit(line) => self.submit(&line, fx),
            ReplCommand::Cancel => self.cancel(fx),
            ReplCommand::DecideApproval {
                id,
                shown_hash,
                decision,
            } => self.decide(id, shown_hash.as_deref(), decision, fx),
            ReplCommand::PickResult { pick_id, value } => self.picked(pick_id, value, fx),
            ReplCommand::SetStatus(status) => self.status = status,
            ReplCommand::UpdateCatalog(catalog) => {
                self.catalog = with_commands(catalog);
                fx.push(Effect::Emit(ReplEvent::Catalog(self.catalog.clone())));
            }
            ReplCommand::Clear => emit_ops(self.reducer.clear(), fx),
        }
    }

    fn submit(&mut self, line: &str, fx: &mut Vec<Effect>) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        fx.push(Effect::Emit(ReplEvent::HistoryAppend(line.to_string())));
        fx.push(Effect::PersistHistory(line.to_string()));
        self.dispatch(line, fx);
    }

    /// Applies the busy policy to a line, then runs or queues it.
    fn dispatch(&mut self, line: &str, fx: &mut Vec<Effect>) {
        let parsed = parse_slash(line);
        let policy = match &parsed {
            Some(p) => p.spec.busy,
            None if line.starts_with('/') || line == "!" => {
                let name = line.split_whitespace().next().unwrap_or(line);
                let hint = match name {
                    "/reason" | "/reasoning" | "/effort" => {
                        "use `/model [model] [reasoning]`".to_string()
                    }
                    _ => "type /help for commands".to_string(),
                };
                fx.push(notice(
                    NoticeLevel::Error,
                    format!("Unknown command: {name} ({hint})"),
                ));
                return;
            }
            None => BusyPolicy::QueueUntilIdle,
        };
        match policy {
            BusyPolicy::Reject if self.busy() => fx.push(notice(
                NoticeLevel::Warn,
                format!("`{line}` cannot run during a turn; wait for it or cancel with Ctrl+C"),
            )),
            BusyPolicy::QueueUntilIdle if self.busy() => {
                if self.queue.len() >= QUEUE_CAP {
                    fx.push(notice(
                        NoticeLevel::Warn,
                        format!(
                            "Queue is full ({QUEUE_CAP}); wait for the turn to end or cancel it"
                        ),
                    ));
                } else {
                    self.queue.push_back(line.to_string());
                    fx.push(notice(
                        NoticeLevel::Info,
                        format!("Queued ({}/{QUEUE_CAP})", self.queue.len()),
                    ));
                }
            }
            _ => self.run(line, parsed, fx),
        }
    }

    fn run(&mut self, line: &str, parsed: Option<ParsedSlash>, fx: &mut Vec<Effect>) {
        match parsed {
            Some(parsed) => self.run_slash(parsed, fx),
            None => self.start_turn(line, fx),
        }
    }

    fn start_turn(&mut self, prompt: &str, fx: &mut Vec<Effect>) {
        self.turn += 1;
        self.phase = Phase::Turn;
        emit_ops(
            self.reducer.push_complete(BlockKind::User, None, prompt),
            fx,
        );
        fx.push(Effect::SendPrompt(prompt.to_string()));
    }

    fn run_slash(&mut self, parsed: ParsedSlash, fx: &mut Vec<Effect>) {
        let name = parsed.name();
        let args = parsed.args;
        let optional = |s: &str| (!s.is_empty()).then(|| s.to_string());
        match name {
            "help" => emit_ops(
                self.reducer
                    .push_complete(BlockKind::System, None, &help_text()),
                fx,
            ),
            "clear" => emit_ops(self.reducer.clear(), fx),
            "debug" => fx.push(intent(UiIntent::OpenDebug { args })),
            "open" | "diff" if args.is_empty() => fx.push(notice(
                NoticeLevel::Warn,
                format!("Usage: {}", parsed.spec.usage),
            )),
            "open" => fx.push(intent(UiIntent::OpenFile { path: args })),
            "diff" => fx.push(intent(UiIntent::OpenDiff { path: args })),
            "replay" => fx.push(intent(UiIntent::OpenReplay {
                target: optional(&args),
            })),
            "servers" | "recordings" => fx.push(intent(UiIntent::TogglePanel {
                panel: name.to_string(),
            })),
            "shell" if args.is_empty() => {
                fx.push(intent(UiIntent::OpenShellTerm { command: None }));
            }
            "backend" | "model" | "mode" if args.is_empty() && !self.choices(name).is_empty() => {
                self.next_token += 1;
                self.pick = Some((self.next_token, parsed.spec.name));
                fx.push(intent(UiIntent::OpenPicker {
                    pick_id: self.next_token,
                    command: name.to_string(),
                    items: self.choices(name).to_vec(),
                }));
            }
            _ => fx.push(Effect::RunSlash {
                name: name.to_string(),
                args,
            }),
        }
    }

    fn choices(&self, command: &str) -> &[CatalogItem] {
        match command {
            "backend" => &self.catalog.backends,
            "model" => &self.catalog.models,
            "mode" => &self.catalog.modes,
            _ => &[],
        }
    }

    fn picked(&mut self, pick_id: u64, value: Option<String>, fx: &mut Vec<Effect>) {
        let Some((id, command)) = self.pick else {
            return;
        };
        if id != pick_id {
            return;
        }
        self.pick = None;
        if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
            self.dispatch(&format!("{command} {value}"), fx);
        }
    }

    fn decide(
        &mut self,
        id: u64,
        shown_hash: Option<&str>,
        decision: ApprovalDecision,
        fx: &mut Vec<Effect>,
    ) {
        match self.approvals.decide(id, shown_hash, &decision) {
            Ok(_) => {
                fx.push(Effect::ReplyApproval { id, decision });
                fx.push(Effect::Emit(ReplEvent::ApprovalResolved { id }));
            }
            Err(error) => {
                fx.push(notice(NoticeLevel::Warn, error.to_string()));
                if matches!(error, ApprovalError::StaleHash { .. })
                    && let Some(view) = self.approvals.get(id)
                {
                    fx.push(Effect::Emit(ReplEvent::ApprovalRequested(view.clone())));
                }
            }
        }
    }

    /// Denies everything still pending so the agent is never left waiting.
    fn deny_pending(&mut self, fx: &mut Vec<Effect>) {
        for view in self.approvals.drain() {
            fx.push(Effect::ReplyApproval {
                id: view.id,
                decision: ApprovalDecision::Deny,
            });
            fx.push(Effect::Emit(ReplEvent::ApprovalResolved { id: view.id }));
        }
    }

    fn cancel(&mut self, fx: &mut Vec<Effect>) {
        if !matches!(self.phase, Phase::Turn) {
            return;
        }
        self.next_token += 1;
        let token = self.next_token;
        self.phase = Phase::Cancelling { token };
        fx.push(Effect::CancelTurn);
        self.deny_pending(fx);
        emit_ops(
            self.reducer
                .abort_turn(self.turn, FinishStatus::Interrupted),
            fx,
        );
        self.pick = None;
        fx.push(intent(UiIntent::Dismiss));
        if !self.queue.is_empty() {
            fx.push(notice(
                NoticeLevel::Info,
                format!(
                    "Dropped {} queued item(s); recall them from history",
                    self.queue.len()
                ),
            ));
            self.queue.clear();
        }
        fx.push(Effect::StartTimer {
            token,
            after_ms: CANCEL_DEADLINE_MS,
        });
    }

    fn session(&mut self, event: SessionEvent, fx: &mut Vec<Effect>) {
        let current = self.busy() && event.turn() == self.turn;
        let live = current && matches!(self.phase, Phase::Turn);
        let ends_turn = matches!(
            event,
            SessionEvent::TurnEnd { .. }
                | SessionEvent::Error { .. }
                | SessionEvent::Interrupted { .. }
        );
        if let SessionEvent::ApprovalRequested { view, .. } = event {
            if live {
                self.approvals.push(view.clone());
                fx.push(Effect::Emit(ReplEvent::ApprovalRequested(view)));
            } else {
                fx.push(Effect::ReplyApproval {
                    id: view.id,
                    decision: ApprovalDecision::Deny,
                });
            }
            return;
        }
        if !current || (!live && !ends_turn) {
            tracing::debug!(turn = event.turn(), "dropped session event");
            return;
        }
        // A cancelled turn is already closed in the reducer, so this yields nothing for it.
        emit_ops(self.reducer.apply(&event), fx);
        if ends_turn {
            if !self.approvals.is_empty() {
                self.deny_pending(fx);
                fx.push(intent(UiIntent::Dismiss));
            }
            self.become_idle(fx);
        }
    }

    fn timer(&mut self, token: u64, fx: &mut Vec<Effect>) {
        if matches!(self.phase, Phase::Cancelling { token: t } if t == token) {
            fx.push(notice(
                NoticeLevel::Warn,
                "The agent did not confirm the cancel; start a new session with /session new if it \
                 stops responding",
            ));
            self.become_idle(fx);
        }
    }

    /// Runs queued lines until one starts a turn.
    fn become_idle(&mut self, fx: &mut Vec<Effect>) {
        self.phase = Phase::Idle;
        while !self.busy() {
            let Some(line) = self.queue.pop_front() else {
                break;
            };
            let parsed = parse_slash(&line);
            self.run(&line, parsed, fx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::sha256_hex;

    fn submit(core: &mut ReplCore, line: &str) -> Vec<Effect> {
        core.handle(CoreInput::Cmd(ReplCommand::Submit(line.into())))
    }

    fn session(core: &mut ReplCore, event: SessionEvent) -> Vec<Effect> {
        core.handle(CoreInput::Session(event))
    }

    fn cancel(core: &mut ReplCore) -> Vec<Effect> {
        core.handle(CoreInput::Cmd(ReplCommand::Cancel))
    }

    fn text(turn: u64, s: &str) -> SessionEvent {
        SessionEvent::TextDelta {
            turn,
            text: s.into(),
        }
    }

    fn prompts(fx: &[Effect]) -> Vec<&str> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::SendPrompt(p) => Some(p.as_str()),
                _ => None,
            })
            .collect()
    }

    fn approval(id: u64, diff: &str) -> SessionEvent {
        SessionEvent::ApprovalRequested {
            turn: 1,
            view: ApprovalView {
                id,
                tool: "edit".into(),
                summary: "a.rs".into(),
                diff_hash: Some(sha256_hex(diff.as_bytes())),
                diff_path: Some("a.rs".into()),
            },
        }
    }

    fn deny(id: u64) -> Effect {
        Effect::ReplyApproval {
            id,
            decision: ApprovalDecision::Deny,
        }
    }

    #[test]
    fn busy_prompts_queue_up_to_cap_and_run_in_order() {
        let mut core = ReplCore::new();
        assert_eq!(prompts(&submit(&mut core, "first")), ["first"]);
        assert_eq!(core.state(), CoreState::Streaming);
        assert!(prompts(&submit(&mut core, "!make")).is_empty());
        for i in 0..QUEUE_CAP {
            assert!(prompts(&submit(&mut core, &format!("p{i}"))).is_empty());
        }
        assert_eq!(core.snapshot().queued.len(), QUEUE_CAP);
        assert_eq!(core.snapshot().status.queued, QUEUE_CAP);

        // The queued shell command runs, then the next prompt starts turn 2.
        let fx = session(&mut core, SessionEvent::TurnEnd { turn: 1 });
        assert!(fx.contains(&Effect::RunSlash {
            name: "shell".into(),
            args: "make".into()
        }));
        assert_eq!(prompts(&fx), ["p0"]);
        assert_eq!(core.snapshot().turn, 2);
        // A stale event for turn 1 changes nothing.
        assert!(session(&mut core, text(1, "late")).is_empty());
    }

    #[test]
    fn immediate_commands_run_and_rejected_ones_do_not_while_busy() {
        let mut core = ReplCore::new();
        submit(&mut core, "work");
        let fx = submit(&mut core, "/debug tail 5");
        assert!(fx.contains(&intent(UiIntent::OpenDebug {
            args: "tail 5".into()
        })));
        let fx = submit(&mut core, "/session new");
        assert!(!fx.iter().any(|e| matches!(e, Effect::RunSlash { .. })));
        assert!(format!("{fx:?}").contains("cannot run during a turn"));
        assert!(core.snapshot().queued.is_empty());
        let fx = submit(&mut core, "/bogus");
        assert!(format!("{fx:?}").contains("/help"));
        assert!(prompts(&fx).is_empty());
    }

    #[test]
    fn cancel_finalizes_blocks_denies_approvals_and_waits_for_ack() {
        let mut core = ReplCore::new();
        submit(&mut core, "go");
        session(&mut core, text(1, "```\npartial"));
        session(
            &mut core,
            SessionEvent::ToolStart {
                turn: 1,
                call_id: "c".into(),
                title: "t".into(),
            },
        );
        session(&mut core, text(1, "more"));
        session(&mut core, approval(7, "d"));
        assert_eq!(core.state(), CoreState::AwaitingApproval);
        submit(&mut core, "queued");

        let fx = cancel(&mut core);
        assert_eq!(fx[0], Effect::CancelTurn);
        assert!(fx.contains(&deny(7)));
        assert!(fx.contains(&intent(UiIntent::Dismiss)));
        let token = fx
            .iter()
            .find_map(|e| match e {
                Effect::StartTimer { token, .. } => Some(*token),
                _ => None,
            })
            .unwrap();
        assert_eq!(core.state(), CoreState::Cancelling);
        let snap = core.snapshot();
        assert!(snap.blocks.iter().all(|b| b.status.is_some()));
        assert!(snap.queued.is_empty() && snap.approvals.is_empty());
        assert!(cancel(&mut core).is_empty());
        assert!(session(&mut core, text(1, "late")).is_empty());
        assert!(session(&mut core, approval(8, "d")).contains(&deny(8)));

        session(&mut core, SessionEvent::Interrupted { turn: 1 });
        assert_eq!(core.state(), CoreState::Idle);
        assert!(core.handle(CoreInput::Timer(token)).is_empty());
    }

    #[test]
    fn cancel_deadline_forces_idle() {
        let mut core = ReplCore::new();
        submit(&mut core, "go");
        let fx = cancel(&mut core);
        let Some(Effect::StartTimer { token, after_ms }) =
            fx.iter().find(|e| matches!(e, Effect::StartTimer { .. }))
        else {
            panic!("no timer: {fx:?}");
        };
        assert_eq!(*after_ms, CANCEL_DEADLINE_MS);
        assert!(core.handle(CoreInput::Timer(token + 1)).is_empty());
        core.handle(CoreInput::Timer(*token));
        assert_eq!(core.state(), CoreState::Idle);
        assert_eq!(prompts(&submit(&mut core, "again")), ["again"]);
        assert_eq!(core.snapshot().turn, 2);
    }

    #[test]
    fn stale_approval_hash_is_re_requested() {
        let mut core = ReplCore::new();
        submit(&mut core, "go");
        session(&mut core, approval(1, "old"));
        session(&mut core, approval(1, "new"));
        let decide = |hash: &str| {
            CoreInput::Cmd(ReplCommand::DecideApproval {
                id: 1,
                shown_hash: Some(sha256_hex(hash.as_bytes())),
                decision: ApprovalDecision::AllowOnce,
            })
        };
        let fx = core.handle(decide("old"));
        assert!(!fx.iter().any(|e| matches!(e, Effect::ReplyApproval { .. })));
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::Emit(ReplEvent::ApprovalRequested(_))))
        );
        let fx = core.handle(decide("new"));
        assert!(fx.contains(&Effect::ReplyApproval {
            id: 1,
            decision: ApprovalDecision::AllowOnce
        }));
        assert_eq!(core.state(), CoreState::Streaming);
    }

    #[test]
    fn turn_error_returns_to_idle_and_denies_pending() {
        let mut core = ReplCore::new();
        submit(&mut core, "go");
        session(&mut core, approval(2, "d"));
        let fx = session(
            &mut core,
            SessionEvent::Error {
                turn: 1,
                message: "lost".into(),
            },
        );
        assert!(fx.contains(&deny(2)));
        assert_eq!(core.state(), CoreState::Idle);
        assert_eq!(
            core.snapshot().blocks.last().unwrap().kind,
            BlockKind::Error
        );
    }

    #[test]
    fn catalog_status_and_picker_flow() {
        let mut core = ReplCore::new();
        assert_eq!(core.catalog().commands.len(), SLASH_COMMANDS.len());
        core.handle(CoreInput::Cmd(ReplCommand::UpdateCatalog(Catalog {
            models: vec![CatalogItem::new("opus", "Opus")],
            ..Catalog::default()
        })));
        assert_eq!(core.catalog().commands.len(), SLASH_COMMANDS.len());
        let fx = core.handle(CoreInput::Cmd(ReplCommand::SetStatus(StatusSnapshot {
            backend: "claude".into(),
            busy: true,
            ..StatusSnapshot::default()
        })));
        assert!(!core.snapshot().status.busy);
        assert!(matches!(fx[..], [Effect::Emit(ReplEvent::Status(_))]));

        let fx = submit(&mut core, "/model");
        let pick_id = fx
            .iter()
            .find_map(|e| match e {
                Effect::Emit(ReplEvent::Intent(UiIntent::OpenPicker { pick_id, .. })) => {
                    Some(*pick_id)
                }
                _ => None,
            })
            .unwrap();
        let pick = |id| {
            CoreInput::Cmd(ReplCommand::PickResult {
                pick_id: id,
                value: Some("opus".into()),
            })
        };
        assert!(core.handle(pick(pick_id + 1)).is_empty());
        assert_eq!(
            core.handle(pick(pick_id)),
            [Effect::RunSlash {
                name: "model".into(),
                args: "opus".into()
            }]
        );
        assert!(core.handle(pick(pick_id)).is_empty());
    }
}
