use super::*;
use crate::tools::inbox::MessageMode;
use harness_core::sync::lock_or_recover;

pub(super) type SessionTurns = Vec<(String, String)>;

pub(super) static SUBAGENT_SESSIONS: OnceLock<std::sync::Mutex<HashMap<String, SessionTurns>>> =
    OnceLock::new();
pub(super) static SUBAGENT_JOBS: OnceLock<Mutex<HashMap<String, Arc<BackgroundSubagentJob>>>> =
    OnceLock::new();
static JOB_TRACKER_NODES: OnceLock<
    std::sync::Mutex<HashMap<String, crate::tools::agent_tracker::AgentNodeHandle>>,
> = OnceLock::new();
pub(super) static NEXT_JOB_ID: AtomicU64 = AtomicU64::new(1);

fn job_tracker_nodes()
-> &'static std::sync::Mutex<HashMap<String, crate::tools::agent_tracker::AgentNodeHandle>> {
    JOB_TRACKER_NODES.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

struct JobTrackerNodeCleanup {
    job_id: String,
}

impl Drop for JobTrackerNodeCleanup {
    fn drop(&mut self) {
        lock_or_recover(job_tracker_nodes(), "subagent-job-tracker-nodes").remove(&self.job_id);
    }
}

pub(super) fn subagent_sessions() -> &'static std::sync::Mutex<HashMap<String, SessionTurns>> {
    SUBAGENT_SESSIONS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

pub(super) fn subagent_jobs() -> &'static Mutex<HashMap<String, Arc<BackgroundSubagentJob>>> {
    SUBAGENT_JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Clone)]
pub(super) enum JobStatus {
    Running,
    Completed(String),
    Failed(String),
    Cancelled,
}

impl JobStatus {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed(_) => "completed",
            Self::Failed(_) => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

pub(super) struct BackgroundSubagentJob {
    pub(super) id: String,
    pub(super) backend: String,
    pub(super) role: String,
    pub(super) reasoning: Option<String>,
    pub(super) model: std::sync::Mutex<String>,
    pub(super) session_id: std::sync::Mutex<Option<String>>,
    pub(super) account: std::sync::Mutex<Option<String>>,
    pub(super) started: Instant,
    pub(super) finished: std::sync::Mutex<Option<Instant>>,
    pub(super) status: RwLock<JobStatus>,
    pub(super) notify: Arc<Notify>,
    pub(super) abort_handle: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    pub(super) live_tools: Mutex<Vec<String>>,
    pub(super) live_output: Mutex<String>,
    /// Completed turns of the worker session (0 until the first one finishes).
    pub(super) turns: AtomicUsize,
    /// Broker task of the run (0 until admitted).
    pub(super) task_id: AtomicU64,
    /// Per-job inbox shared with the child `AcpSession` (or mirrored to a pooled session's inbox).
    pub(super) inbox: std::sync::Mutex<Arc<harness_core::inbox::AgentInbox>>,
    /// Set when this background job was forwarded to a root broker over IPC.
    pub(super) forwarded_broker: std::sync::Mutex<Option<BrokerClient>>,
}

impl BackgroundSubagentJob {
    pub(super) fn inbox(&self) -> Arc<harness_core::inbox::AgentInbox> {
        Arc::clone(&lock_or_recover(&self.inbox, "subagent-job-inbox"))
    }

    pub(super) fn adopt_inbox(
        &self,
        inbox: Arc<harness_core::inbox::AgentInbox>,
    ) -> anyhow::Result<()> {
        let mut current = lock_or_recover(&self.inbox, "subagent-job-inbox");
        if Arc::ptr_eq(&current, &inbox) {
            return Ok(());
        }
        // Messages can arrive before this job claims its pooled session.
        let mut inserted = Vec::new();
        for msg in current.peek() {
            match inbox.push(msg.from, msg.kind, msg.text) {
                Ok(msg) => inserted.push(msg.id),
                Err(err) => {
                    for id in inserted {
                        let _ = inbox.drop_by_id(id);
                    }
                    return Err(err)
                        .context("could not transfer startup messages to the resumed inbox");
                }
            }
        }
        *current = inbox;
        Ok(())
    }
    /// e.g. `coder/claude:sonnet-high`.
    pub(super) fn label(&self) -> String {
        let model = lock_or_recover(&self.model, "subagent-job-model").clone();
        roles::role_label(
            &self.role,
            &self.backend,
            Some(&model),
            self.reasoning.as_deref(),
        )
    }

    pub(super) fn elapsed_ms(&self) -> u128 {
        let end =
            lock_or_recover(&self.finished, "subagent-job-finished").unwrap_or_else(Instant::now);
        end.saturating_duration_since(self.started).as_millis()
    }
}

pub(super) async fn spawn_background_run(mut prepared: PreparedRun) -> anyhow::Result<String> {
    let job_num = NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed);
    let job_id = format!("sub_{job_num}");
    let backend_label = prepared.backend_label.clone();
    let initial_model = prepared
        .requested_model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "default".to_string());

    // C7: same backend/model/cwd launched close together -> only the first one starts right
    // away; the others wait for its first output chunk (or STAGGER_TIMEOUT) so that they hit a
    // warm provider prompt cache instead of all writing it concurrently.
    let mut follower_gate: Option<Arc<StaggerGate>> = None;
    if prepared.stagger_enabled && prepared.remote.is_none() {
        let key = format!(
            "{}|{}|{}|{}",
            prepared.backend_label,
            prepared.config.model.as_deref().unwrap_or(""),
            prepared.config.reasoning.as_deref().unwrap_or(""),
            prepared.config.cwd.display()
        );
        match subagent_pool::stagger_registry().register(&key) {
            StaggerRole::Leader(g) => prepared.stagger_leader = Some(g),
            StaggerRole::Follower(g) => follower_gate = Some(g),
            StaggerRole::Immediate => {}
        }
    }

    let job = Arc::new(BackgroundSubagentJob {
        id: job_id.clone(),
        backend: backend_label.clone(),
        role: prepared.selection.role.clone(),
        reasoning: prepared.config.reasoning.clone(),
        model: std::sync::Mutex::new(initial_model),
        session_id: std::sync::Mutex::new(None),
        account: std::sync::Mutex::new(prepared.config.account.clone()),
        started: Instant::now(),
        finished: std::sync::Mutex::new(None),
        status: RwLock::new(JobStatus::Running),
        notify: Arc::new(Notify::new()),
        abort_handle: std::sync::Mutex::new(None),
        live_tools: Mutex::new(Vec::new()),
        live_output: Mutex::new(String::new()),
        turns: AtomicUsize::new(0),
        task_id: AtomicU64::new(0),
        inbox: std::sync::Mutex::new(Arc::new(harness_core::inbox::AgentInbox::with_defaults())),
        forwarded_broker: std::sync::Mutex::new(None),
    });
    let label = job.label();
    let note = prepared.selection.note.clone();

    subagent_jobs()
        .lock()
        .await
        .insert(job_id.clone(), Arc::clone(&job));

    let job_for_task = Arc::clone(&job);
    let parent_account = prepared.parent_account.clone();
    let account_policy = prepared.account_policy;
    let tracker_ctx = prepared.tracker_ctx.clone();
    let node_guard = if prepared.forward.is_none() {
        register_node_for_run(&prepared)
    } else {
        None
    };
    if let Some(ref g) = node_guard {
        lock_or_recover(job_tracker_nodes(), "subagent-job-tracker-nodes")
            .insert(job_id.clone(), g.handle());
    }
    let handle = tokio::spawn(crate::tools::agent_tracker::with_agent_tracker(
        tracker_ctx,
        crate::accounts::with_parent_account(
            parent_account,
            crate::accounts::with_parent_account_policy(account_policy, async move {
                let _node_cleanup = JobTrackerNodeCleanup {
                    job_id: job_for_task.id.clone(),
                };
                if let Some(gate) = follower_gate {
                    let _wait = node_guard
                        .as_ref()
                        .map(crate::tools::agent_tracker::AgentGuard::waiting_guard);
                    gate.wait(subagent_pool::STAGGER_TIMEOUT).await;
                }
                let result = execute_prepared_run_tracked(
                    prepared,
                    Some(Arc::clone(&job_for_task)),
                    node_guard,
                )
                .await;
                {
                    let mut status = job_for_task.status.write().await;
                    if matches!(*status, JobStatus::Running) {
                        *status = match result {
                            Ok(output) => JobStatus::Completed(output),
                            Err(err) => JobStatus::Failed(format!("{err:#}")),
                        };
                        *lock_or_recover(&job_for_task.finished, "subagent-job-finished") =
                            Some(Instant::now());
                    }
                }
                job_for_task.notify.notify_waiters();
            }),
        ),
    ));

    *lock_or_recover(&job.abort_handle, "subagent-job-abort") = Some(handle.abort_handle());

    let note_line = note.map(|n| format!("\nnote: {n}")).unwrap_or_default();
    let reasoning = job.reasoning.as_deref().unwrap_or("default");
    let model = lock_or_recover(&job.model, "subagent-job-model").clone();
    let account_part = lock_or_recover(&job.account, "subagent-job-account")
        .as_deref()
        .map(|a| format!(" account={a}"))
        .unwrap_or_default();
    Ok(format!(
        "[subagent background job_id={job_id} backend={backend_label} role={} model={model} reasoning={reasoning}{account_part} label={label} status=running]{note_line}\nUse subagent with action=\"status\" or action=\"wait\" and job_id=\"{job_id}\".",
        job.role
    ))
}

pub(super) async fn subagent_status(job_id: Option<&str>) -> anyhow::Result<String> {
    let needle = job_id.map(str::trim).filter(|s| !s.is_empty());
    if let Some(id) = needle {
        let job = get_background_job(id).await?;
        return Ok(format_single_job_status(&job).await);
    }

    handle_background_list_jobs().await
}

pub(super) async fn handle_background_list_jobs() -> anyhow::Result<String> {
    let jobs: Vec<Arc<BackgroundSubagentJob>> = {
        let map = subagent_jobs().lock().await;
        let mut list: Vec<(u64, Arc<BackgroundSubagentJob>)> = map
            .values()
            .map(|j| (parse_job_num(&j.id), Arc::clone(j)))
            .collect();
        list.sort_by_key(|(num, _)| *num);
        list.into_iter().map(|(_, j)| j).collect()
    };

    if jobs.is_empty() {
        return Ok("[subagent jobs] No background subagent jobs.".to_string());
    }

    let mut lines = vec!["[subagent jobs]".to_string()];
    for job in jobs {
        let model = lock_or_recover(&job.model, "subagent-job-model").clone();
        let account_part = lock_or_recover(&job.account, "subagent-job-account")
            .as_deref()
            .map(|a| format!(" account={a}"))
            .unwrap_or_default();
        let label = job.label();
        let status_label = job.status.read().await.label();
        let tools_count = job.live_tools.lock().await.len();
        let queued_count = job.inbox().len();
        let elapsed_ms = job.elapsed_ms();
        let escalations = pending_escalation_lines(&job);
        lines.push(format!(
            "- job_id={} role={} backend={} model={}{} label={} status={} elapsed={}ms tools={} turns={} queued={}",
            job.id,
            job.role,
            job.backend,
            model,
            account_part,
            label,
            status_label,
            elapsed_ms,
            tools_count,
            job.turns.load(Ordering::Relaxed),
            queued_count
        ));
        lines.extend(escalations);
    }
    Ok(lines.join("\n"))
}

pub(super) async fn subagent_wait(
    job_id: Option<&str>,
    timeout_ms: Option<u64>,
) -> anyhow::Result<String> {
    let id = job_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("action \"wait\" requires job_id"))?;
    let job = get_background_job(id).await?;

    let deadline = match timeout_ms {
        Some(0) => None,
        other => {
            let max_ms = effective_max_timeout_ms();
            let raw = other.unwrap_or(DEFAULT_TIMEOUT_MS);
            let wait_ms = if max_ms == 0 {
                raw.max(MIN_TIMEOUT_MS)
            } else {
                raw.clamp(MIN_TIMEOUT_MS, max_ms.max(MIN_TIMEOUT_MS))
            };
            Some(tokio::time::Instant::now() + Duration::from_millis(wait_ms))
        }
    };

    loop {
        match job.status.read().await.clone() {
            JobStatus::Completed(output) => return Ok(output),
            JobStatus::Failed(err) => bail!("{err}"),
            JobStatus::Cancelled => return Ok(format_single_job_status(&job).await),
            // The child is waiting on the caller: hand control back to it.
            JobStatus::Running if !pending_escalation_lines(&job).is_empty() => {
                return Ok(format_single_job_status(&job).await);
            }
            JobStatus::Running => {}
        }

        let slice = match deadline {
            Some(dl) => {
                let now = tokio::time::Instant::now();
                if now >= dl {
                    return Ok(format_single_job_status(&job).await);
                }
                (dl - now).min(Duration::from_millis(250))
            }
            None => Duration::from_millis(250),
        };
        tokio::select! {
            _ = job.notify.notified() => {}
            _ = tokio::time::sleep(slice) => {}
        }
    }
}

pub(super) async fn subagent_message(
    job_id: Option<&str>,
    prompt: &str,
    mode: Option<&str>,
) -> anyhow::Result<String> {
    let id = job_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("action \"message\" requires job_id"))?;
    let text = prompt.trim();
    if text.is_empty() {
        bail!("action \"message\" requires a non-empty prompt");
    }
    let mode = MessageMode::parse(mode.unwrap_or("queue"))?;
    let job = get_background_job(id).await?;
    let status = job.status.read().await.clone();
    if !matches!(status, JobStatus::Running) {
        bail!(
            "subagent job `{id}` is not running (status={}); cannot deliver message",
            status.label()
        );
    }

    let forwarded = lock_or_recover(&job.forwarded_broker, "subagent-job-broker").clone();
    let task_id = job.task_id.load(Ordering::SeqCst);
    let (msg_id, queued, delivered) = if let Some(client) = forwarded {
        if task_id == 0 {
            bail!(
                "forwarded subagent job `{id}` has not been admitted by the broker yet; retry shortly"
            );
        }
        let (id, queued, delivered) = client
            .send_message_with_mode(task_id, "parent", mode.as_str(), text)
            .await?;
        (
            id,
            queued,
            delivered.unwrap_or_else(|| mode.as_str().to_owned()),
        )
    } else {
        let (id, queued, delivered) = if task_id == 0 {
            let inbox = lock_or_recover(&job.inbox, "subagent-job-inbox");
            mode.enqueue(&inbox, "parent", text)?
        } else {
            subagent_broker::broker().deliver_inbox_message(task_id, None, "parent", mode, text)?
        };
        (id, queued, delivered.as_str().to_owned())
    };
    job.notify.notify_waiters();
    Ok(format!(
        "[subagent message job_id={id} msg_id={msg_id} mode={delivered} queued={queued}]"
    ))
}

pub(super) async fn subagent_cancel(job_id: Option<&str>) -> anyhow::Result<String> {
    let id = job_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("action \"cancel\" requires job_id"))?;
    let job = get_background_job(id).await?;

    let was_running = {
        let mut status = job.status.write().await;
        if matches!(*status, JobStatus::Running) {
            *status = JobStatus::Cancelled;
            *lock_or_recover(&job.finished, "subagent-job-finished") = Some(Instant::now());
            true
        } else {
            false
        }
    };

    if was_running {
        if let Some(node) =
            lock_or_recover(job_tracker_nodes(), "subagent-job-tracker-nodes").remove(id)
        {
            node.finish_failed();
        }
        if let Some(handle) = lock_or_recover(&job.abort_handle, "subagent-job-abort").take() {
            handle.abort();
        }
        job.notify.notify_waiters();
    }

    Ok(format_single_job_status(&job).await)
}

pub(super) async fn get_background_job(id: &str) -> anyhow::Result<Arc<BackgroundSubagentJob>> {
    subagent_jobs()
        .lock()
        .await
        .get(id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("unknown background subagent job_id `{id}`"))
}

pub(super) async fn format_single_job_status(job: &BackgroundSubagentJob) -> String {
    let model = lock_or_recover(&job.model, "subagent-job-model").clone();
    let session_id = lock_or_recover(&job.session_id, "subagent-job-session").clone();
    let account = lock_or_recover(&job.account, "subagent-job-account").clone();
    let status = job.status.read().await.clone();
    let tools = job.live_tools.lock().await.clone();
    let live_out = job.live_output.lock().await.clone();
    let elapsed_ms = job.elapsed_ms();

    let account_part = account
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|a| format!(" account={a}"))
        .unwrap_or_default();
    let session_part = session_id
        .as_deref()
        .map(|s| format!(" session={s}"))
        .unwrap_or_default();
    let label = job.label();
    let reasoning = job.reasoning.as_deref().unwrap_or("default");
    let queued_count = job.inbox().len();
    let mut out = format!(
        "[subagent job_id={} backend={} role={} model={} reasoning={reasoning}{account_part} label={label} status={} elapsed={}ms queued={queued_count}{session_part}]",
        job.id,
        job.backend,
        job.role,
        model,
        status.label(),
        elapsed_ms
    );

    for line in pending_escalation_lines(job) {
        out.push('\n');
        out.push_str(&line);
    }

    if !tools.is_empty() {
        out.push_str("\ntools: ");
        out.push_str(&tools.join("; "));
    }

    match status {
        JobStatus::Completed(full) => {
            out.push_str("\n\n");
            out.push_str(&full);
        }
        JobStatus::Failed(err) => {
            out.push_str("\nerror: ");
            out.push_str(&err);
            let trimmed = live_out.trim();
            if !trimmed.is_empty() {
                out.push_str("\n\n");
                out.push_str(trimmed);
            }
        }
        JobStatus::Running | JobStatus::Cancelled => {
            let trimmed = live_out.trim();
            if !trimmed.is_empty() {
                out.push_str("\n\n");
                out.push_str(trimmed);
            }
        }
    }

    out
}

/// L1 requests of a background job that its parent agent still has to answer.
pub(super) fn pending_escalation_lines(job: &BackgroundSubagentJob) -> Vec<String> {
    let task = job.task_id.load(Ordering::SeqCst);
    if task == 0 {
        return Vec::new();
    }
    subagent_broker::broker()
        .pending_escalations(task)
        .into_iter()
        .filter_map(|p| {
            let req = p.request;
            if let EscalationKind::Browser {
                ttl_secs,
                max_actions,
            } = &req.kind
            {
                return Some(format!(
                    "pending escalation request_id={} browser access ttl={ttl_secs}s max_actions={max_actions} untrusted_reason={:?} (answer with subagent action=\"grant\" or \"deny\")",
                    req.request_id, req.reason
                ));
            }
            let EscalationKind::Scope {
                path_canon, access, ..
            } = &req.kind
            else {
                return None;
            };
            let access = match access {
                ScopeAccess::Read => "read",
                ScopeAccess::Write => "write",
            };
            Some(format!(
                "pending escalation request_id={} access={access} path={path_canon:?} untrusted_reason={:?} (answer with subagent action=\"grant\" or \"deny\")",
                req.request_id, req.reason
            ))
        })
        .collect()
}

pub(super) fn parse_job_num(id: &str) -> u64 {
    id.strip_prefix("sub_")
        .and_then(|rest| rest.parse::<u64>().ok())
        .unwrap_or(u64::MAX)
}

pub(super) fn lookup_subagent_session(id_or_prefix: &str) -> (String, Option<SessionTurns>) {
    let needle = id_or_prefix.trim();
    if needle.is_empty() {
        return (String::new(), None);
    }
    {
        let sessions = lock_or_recover(subagent_sessions(), "subagent-sessions");
        if let Some(exact) = sessions.get(needle) {
            return (needle.to_string(), Some(exact.clone()));
        }
        let mut matches = sessions.iter().filter(|(id, _)| id.starts_with(needle));
        if let Some((first_id, first_turns)) = matches.next()
            && matches.next().is_none()
        {
            return (first_id.clone(), Some(first_turns.clone()));
        }
    }
    if let Some((resolved, turns)) =
        crate::history::HistoryStore::default_store().load_subagent_turns(needle)
    {
        lock_or_recover(subagent_sessions(), "subagent-sessions")
            .insert(resolved.clone(), turns.clone());
        return (resolved, Some(turns));
    }
    (needle.to_string(), None)
}

pub(super) fn record_subagent_turn(
    session_id: &str,
    prior_turns: Option<SessionTurns>,
    prompt: &str,
    reply: &str,
) {
    let sid = session_id.trim();
    if sid.is_empty() {
        return;
    }
    {
        let mut sessions = lock_or_recover(subagent_sessions(), "subagent-sessions");
        match prior_turns {
            Some(mut turns) => {
                turns.push((prompt.to_string(), reply.to_string()));
                sessions.insert(sid.to_string(), turns);
            }
            None => {
                sessions
                    .entry(sid.to_string())
                    .or_default()
                    .push((prompt.to_string(), reply.to_string()));
            }
        }
    }
    let _ = crate::history::HistoryStore::default_store().append_subagent_turn(sid, prompt, reply);
}

pub(super) fn format_subagent_replay(turns: &[(String, String)], max_chars: usize) -> String {
    if turns.is_empty() {
        return String::new();
    }

    const HEADER: &str = "[Previous Conversation History]\n";
    const FOOTER: &str = "[End of Previous Conversation History]\n\n";

    let budget = max_chars.max(1024);
    let overhead = HEADER.chars().count() + FOOTER.chars().count();
    let avail = budget.saturating_sub(overhead);

    let mut kept: Vec<String> = Vec::new();
    let mut used = 0usize;

    for (user_text, assistant_text) in turns.iter().rev() {
        let mut block = String::new();
        if !user_text.trim().is_empty() {
            block.push_str(&format!("User: {}\n", user_text.trim()));
        }
        if !assistant_text.trim().is_empty() {
            block.push_str(&format!("Assistant: {}\n", assistant_text.trim()));
        }
        if block.is_empty() {
            continue;
        }
        let len = block.chars().count();
        if used + len <= avail {
            used += len;
            kept.push(block);
        } else {
            if kept.is_empty() && avail > 8 {
                let truncated: String = block.chars().take(avail.saturating_sub(4)).collect();
                kept.push(format!("{truncated}...\n"));
            }
            break;
        }
    }

    if kept.is_empty() {
        return String::new();
    }

    kept.reverse();
    let mut out = String::from(HEADER);
    for block in kept {
        out.push_str(&block);
    }
    out.push_str(FOOTER);
    out
}
