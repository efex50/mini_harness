use super::*;

#[derive(Default)]
pub(super) struct CollectedSubagentEvents {
    pub(super) agent_output: String,
    pub(super) blocked_tools: Vec<String>,
    pub(super) executed_tools: Vec<String>,
    pub(super) errors: Vec<String>,
}

/// Collects subagent events until told to stop, then hands the channel back so a pooled
/// session can keep using it.
#[cfg(test)]
pub(super) async fn collect_events(
    rx: mpsc::UnboundedReceiver<HarnessEvent>,
    collected: Arc<Mutex<CollectedSubagentEvents>>,
    bg: Option<Arc<BackgroundSubagentJob>>,
    gate: Option<Arc<StaggerGate>>,
    progress: Option<ProgressEmitter>,
    approvals: Approvals,
    stop: tokio::sync::oneshot::Receiver<()>,
) -> mpsc::UnboundedReceiver<HarnessEvent> {
    collect_events_tracked(rx, collected, bg, gate, progress, approvals, None, stop).await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn collect_events_tracked(
    mut rx: mpsc::UnboundedReceiver<HarnessEvent>,
    collected: Arc<Mutex<CollectedSubagentEvents>>,
    bg: Option<Arc<BackgroundSubagentJob>>,
    gate: Option<Arc<StaggerGate>>,
    mut progress: Option<ProgressEmitter>,
    mut approvals: Approvals,
    tracker: Option<crate::tools::agent_tracker::AgentNodeHandle>,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) -> mpsc::UnboundedReceiver<HarnessEvent> {
    loop {
        let flush_deadline = progress.as_ref().and_then(ProgressEmitter::flush_deadline);
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(HarnessEvent::PermissionPrompt(pending)) => approvals.escalate(pending),
                Some(event) => {
                    handle_collected_event_tracked(
                        event,
                        &collected,
                        bg.as_deref(),
                        gate.as_deref(),
                        progress.as_mut(),
                        tracker.as_ref(),
                    )
                    .await;
                }
                None => {
                    if let Some(p) = progress.as_mut() {
                        p.flush_text_delta();
                    }
                    break;
                }
            },
            _ = async {
                match flush_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if let Some(p) = progress.as_mut() {
                    p.flush_text_delta();
                }
            },
            _ = &mut stop => {
                while let Ok(event) = rx.try_recv() {
                    // A prompt arriving after the turn is dropped, which rejects it.
                    handle_collected_event_tracked(
                        event,
                        &collected,
                        bg.as_deref(),
                        gate.as_deref(),
                        progress.as_mut(),
                        tracker.as_ref(),
                    )
                    .await;
                }
                if let Some(p) = progress.as_mut() {
                    p.flush_text_delta();
                }
                break;
            }
        }
    }
    rx
}

/// Answers the permission prompts of a running subagent through its escalation route.
/// Dropping it (the run ended) withdraws whatever is still pending, which rejects the prompt.
pub(super) struct Approvals {
    pub(super) binding: EscalationBinding,
    pub(super) tasks: tokio::task::JoinSet<()>,
    pub(super) tracker: Option<crate::tools::agent_tracker::AgentNodeHandle>,
}

impl Approvals {
    pub(super) fn new(binding: EscalationBinding) -> Self {
        Self {
            binding,
            tasks: tokio::task::JoinSet::new(),
            tracker: None,
        }
    }

    pub(super) fn with_tracker(
        mut self,
        tracker: Option<crate::tools::agent_tracker::AgentNodeHandle>,
    ) -> Self {
        self.tracker = tracker;
        self
    }

    pub(super) fn escalate(&mut self, mut pending: PendingPermission) {
        while self.tasks.try_join_next().is_some() {}
        if self.binding.context.is_none() {
            let _ = pending.reply.send(PermissionDecision::Reject);
            return;
        }
        let binding = self.binding.clone();
        let tracker = self.tracker.clone();
        self.tasks.spawn(async move {
            let _waiting = tracker
                .as_ref()
                .map(crate::tools::agent_tracker::AgentNodeHandle::waiting_guard);
            let request = EscalationRequest::new(
                binding.task_id,
                binding.depth,
                EscalationKind::Tool {
                    title: pending.title.clone(),
                    summary: pending.summary.clone(),
                    args_hash: subagent_broker::sha256_hex(pending.input.to_string().as_bytes()),
                },
                "",
            );
            let broker = subagent_broker::broker();
            let decision = tokio::select! {
                decision = broker.escalate(&binding, request) => decision,
                _ = pending.reply.closed() => return,
            };
            let reply = match decision {
                EscalationDecision::Grant { .. } => pending
                    .options
                    .iter()
                    .find(|o| o.kind == "allow_once")
                    .or_else(|| {
                        pending
                            .options
                            .iter()
                            .find(|o| !o.kind.starts_with("reject") && o.kind != "allow_always")
                    })
                    .map_or(PermissionDecision::Reject, |o| {
                        PermissionDecision::SelectOption(o.option_id.clone())
                    }),
                _ => PermissionDecision::Reject,
            };
            let _ = pending.reply.send(reply);
        });
    }
}

/// Revokes the grants of one run when it ends, however it ends.
pub(super) struct TaskGrants {
    pub(super) guard: WorkspaceGuard,
    pub(super) task: String,
}

impl Drop for TaskGrants {
    fn drop(&mut self) {
        self.guard.scope().end_task(&self.task);
        // A browser grant belongs to one run: a resumed worker has to ask again.
        self.guard.scope().revoke_browser();
    }
}

pub(super) async fn handle_collected_event_tracked(
    event: HarnessEvent,
    collected: &Mutex<CollectedSubagentEvents>,
    bg: Option<&BackgroundSubagentJob>,
    gate: Option<&StaggerGate>,
    progress: Option<&mut ProgressEmitter>,
    tracker: Option<&crate::tools::agent_tracker::AgentNodeHandle>,
) {
    if let Some(node) = tracker {
        node.on_event(&event);
    }
    match event {
        HarnessEvent::AgentChunk(text) => {
            if let Some(g) = gate {
                g.signal();
            }
            collected.lock().await.agent_output.push_str(&text);
            if let Some(job) = bg {
                job.live_output.lock().await.push_str(&text);
            }
            if let Some(p) = progress {
                p.push_text_delta(&text);
            }
        }
        HarnessEvent::BlockedBuiltinTool { title } => {
            collected.lock().await.blocked_tools.push(title);
        }
        HarnessEvent::ToolCall { title, status, .. } => {
            if let Some(p) = progress {
                p.flush_text_delta();
                p.emit(
                    "tool_start",
                    Some(title),
                    (!status.is_empty()).then_some(status),
                    None,
                    false,
                );
            }
        }
        HarnessEvent::HarnessToolExecuted {
            name,
            summary,
            is_error,
        } => {
            let tag = if is_error { "err" } else { "ok" };
            let entry = if summary.is_empty() {
                format!("{name}[{tag}]")
            } else {
                format!("{name}[{tag}]: {summary}")
            };
            collected.lock().await.executed_tools.push(entry.clone());
            if let Some(job) = bg {
                job.live_tools.lock().await.push(entry);
            }
            if let Some(p) = progress {
                p.flush_text_delta();
                p.emit(
                    "tool_end",
                    Some(name),
                    (!summary.is_empty()).then_some(summary),
                    None,
                    is_error,
                );
            }
        }
        HarnessEvent::Status(msg) => {
            if let Some(p) = progress {
                p.flush_text_delta();
                p.emit("status", None, None, Some(msg), false);
            }
        }
        HarnessEvent::Error(err) => {
            collected.lock().await.errors.push(err.clone());
            if let Some(p) = progress {
                p.flush_text_delta();
                p.emit("error", None, None, Some(err), true);
            }
        }
        HarnessEvent::ThoughtChunk(_)
        | HarnessEvent::ToolUpdate { .. }
        | HarnessEvent::PermissionPrompt(_) => {}
    }
}

pub(super) async fn finish_collector(
    stop_tx: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<mpsc::UnboundedReceiver<HarnessEvent>>,
) -> Option<mpsc::UnboundedReceiver<HarnessEvent>> {
    let _ = stop_tx.send(());
    let abort = task.abort_handle();
    match tokio::time::timeout(Duration::from_millis(500), task).await {
        Ok(Ok(rx)) => Some(rx),
        _ => {
            abort.abort();
            None
        }
    }
}
