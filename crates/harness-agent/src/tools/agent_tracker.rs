#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Live per-task agent tree tracker and task-scoped context propagation.
//!
//! Tracks the root manager and its nested/background subagent nodes without storing prompt text,
//! tool arguments, tool output, or secrets. Snapshots contain only sanitized short tool names and
//! fixed phase words.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use harness_core::fleet::proto::{AgentNode, AgentsSnapshot, MAX_AGENT_NODES};
use harness_core::sync::lock_or_recover;
use tokio::sync::watch;

use super::RemoteSubagentTarget;

/// Maximum number of finished non-root nodes kept in a tracker snapshot.
pub const MAX_FINISHED_AGENT_NODES: usize = 16;
/// Maximum character length of a sanitized tool name.
pub const MAX_TOOL_NAME_CHARS: usize = 64;
const MAX_LABEL_CHARS: usize = 128;
const MAX_ROLE_CHARS: usize = 64;
const ACTIVITY_NOTIFY_MIN_IDLE: Duration = Duration::from_secs(1);

pub const STEP_STARTING: &str = "starting";
pub const STEP_THINKING: &str = "thinking";
pub const STEP_TOOL: &str = "tool";
pub const STEP_WAITING: &str = "waiting";
pub const STEP_DONE: &str = "done";
pub const STEP_FAILED: &str = "failed";

/// Fixed phase word stored in [`AgentNode::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStep {
    Starting,
    Thinking,
    Tool,
    Waiting,
    Done,
    Failed,
}

impl AgentStep {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => STEP_STARTING,
            Self::Thinking => STEP_THINKING,
            Self::Tool => STEP_TOOL,
            Self::Waiting => STEP_WAITING,
            Self::Done => STEP_DONE,
            Self::Failed => STEP_FAILED,
        }
    }
}

#[derive(Debug, Clone)]
struct ActiveTool {
    call_id: Option<String>,
    name: String,
}

struct TrackedNode {
    id: String,
    parent_id: Option<String>,
    role: String,
    backend: String,
    model: Option<String>,
    account: Option<String>,
    active_tools: Vec<ActiveTool>,
    current_tool: Option<String>,
    step: AgentStep,
    waiting_count: usize,
    finished: bool,
    started_at: Instant,
    last_activity: Instant,
    finished_at: Option<Instant>,
    finished_seq: Option<u64>,
}

impl TrackedNode {
    fn to_wire(&self, now: Instant) -> AgentNode {
        let elapsed_ms = if self.finished {
            self.finished_at
                .unwrap_or(now)
                .saturating_duration_since(self.started_at)
                .as_millis() as u64
        } else {
            now.saturating_duration_since(self.started_at).as_millis() as u64
        };
        let idle_ms = now
            .saturating_duration_since(self.last_activity)
            .as_millis() as u64;
        AgentNode {
            id: self.id.clone(),
            parent_id: self.parent_id.clone(),
            role: self.role.clone(),
            backend: self.backend.clone(),
            model: self.model.clone(),
            account: self.account.clone(),
            current_tool: self.current_tool.clone(),
            step: Some(self.step.as_str().to_string()),
            finished: self.finished,
            elapsed_ms,
            idle_ms,
        }
    }

    fn sync_tool_step(&mut self) {
        self.current_tool = self.active_tools.last().map(|t| t.name.clone());
        if self.finished {
            self.current_tool = None;
            return;
        }
        self.step = if self.waiting_count > 0 {
            AgentStep::Waiting
        } else if self.current_tool.is_some() {
            AgentStep::Tool
        } else {
            AgentStep::Thinking
        };
    }
}

struct TrackerInner {
    next_sub_id: u64,
    next_finish_seq: u64,
    rev: u64,
    root_id: Option<String>,
    nodes: Vec<TrackedNode>,
}

/// Thread-safe live agent tree tracker for one root fleet/harness task.
pub struct AgentTracker {
    task_id: String,
    inner: Mutex<TrackerInner>,
    rev_tx: watch::Sender<u64>,
}

impl AgentTracker {
    pub fn new(task_id: impl Into<String>) -> Arc<Self> {
        let (rev_tx, _) = watch::channel(0);
        Arc::new(Self {
            task_id: task_id.into(),
            inner: Mutex::new(TrackerInner {
                next_sub_id: 1,
                next_finish_seq: 1,
                rev: 0,
                root_id: None,
                nodes: Vec::new(),
            }),
            rev_tx,
        })
    }

    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.rev_tx.subscribe()
    }

    pub fn revision(&self) -> u64 {
        lock_or_recover(&self.inner, "agent_tracker.inner").rev
    }

    pub fn root_node_id(&self) -> Option<String> {
        lock_or_recover(&self.inner, "agent_tracker.inner")
            .root_id
            .clone()
    }

    /// Registers the root `"manager"` node and returns an RAII guard that marks it finished on drop.
    pub fn register_manager(
        self: &Arc<Self>,
        role: &str,
        backend: &str,
        model: Option<&str>,
        account: Option<&str>,
    ) -> AgentGuard {
        let id = "manager".to_string();
        let now = Instant::now();
        let rev = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            inner.root_id = Some(id.clone());
            if let Some(existing) = inner.nodes.iter_mut().find(|n| n.id == id) {
                existing.role = sanitize_short_label(role, MAX_ROLE_CHARS, "middle_manager");
                existing.backend = sanitize_short_label(backend, MAX_ROLE_CHARS, "");
                existing.model = sanitize_opt_label(model, MAX_LABEL_CHARS);
                existing.account = sanitize_opt_label(account, MAX_LABEL_CHARS);
                existing.finished = false;
                existing.finished_at = None;
                existing.finished_seq = None;
                existing.active_tools.clear();
                existing.current_tool = None;
                existing.waiting_count = 0;
                existing.step = AgentStep::Starting;
                existing.last_activity = now;
            } else {
                inner.nodes.push(TrackedNode {
                    id: id.clone(),
                    parent_id: None,
                    role: sanitize_short_label(role, MAX_ROLE_CHARS, "middle_manager"),
                    backend: sanitize_short_label(backend, MAX_ROLE_CHARS, ""),
                    model: sanitize_opt_label(model, MAX_LABEL_CHARS),
                    account: sanitize_opt_label(account, MAX_LABEL_CHARS),
                    active_tools: Vec::new(),
                    current_tool: None,
                    step: AgentStep::Starting,
                    waiting_count: 0,
                    finished: false,
                    started_at: now,
                    last_activity: now,
                    finished_at: None,
                    finished_seq: None,
                });
            }
            inner.rev = inner.rev.wrapping_add(1);
            inner.rev
        };
        self.publish_rev(rev);
        AgentGuard {
            tracker: Arc::clone(self),
            id,
        }
    }

    /// Registers a child subagent node (`sub-<n>`) and returns an RAII guard that marks it
    /// finished on drop. Unknown or missing parents attach to the top-level node if one exists.
    pub fn register_subagent(
        self: &Arc<Self>,
        parent_id: Option<&str>,
        role: &str,
        backend: &str,
        model: Option<&str>,
        account: Option<&str>,
    ) -> AgentGuard {
        let now = Instant::now();
        let (id, rev) = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            let id = format!("sub-{}", inner.next_sub_id);
            inner.next_sub_id = inner.next_sub_id.saturating_add(1);
            let resolved_parent = match parent_id.map(str::trim).filter(|s| !s.is_empty()) {
                Some(pid) if inner.nodes.iter().any(|n| n.id == pid) => Some(pid.to_string()),
                _ => inner.root_id.clone(),
            };
            inner.nodes.push(TrackedNode {
                id: id.clone(),
                parent_id: resolved_parent,
                role: sanitize_short_label(role, MAX_ROLE_CHARS, "custom"),
                backend: sanitize_short_label(backend, MAX_ROLE_CHARS, ""),
                model: sanitize_opt_label(model, MAX_LABEL_CHARS),
                account: sanitize_opt_label(account, MAX_LABEL_CHARS),
                active_tools: Vec::new(),
                current_tool: None,
                step: AgentStep::Starting,
                waiting_count: 0,
                finished: false,
                started_at: now,
                last_activity: now,
                finished_at: None,
                finished_seq: None,
            });
            inner.rev = inner.rev.wrapping_add(1);
            (id, inner.rev)
        };
        self.publish_rev(rev);
        AgentGuard {
            tracker: Arc::clone(self),
            id,
        }
    }

    /// Updates `backend`, `model`, and/or `account` on `node_id` once the session opens or fails over.
    pub fn set_session_info(
        &self,
        node_id: &str,
        backend: Option<&str>,
        model: Option<&str>,
        account: Option<Option<&str>>,
    ) {
        let now = Instant::now();
        let rev = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            let Some(node) = inner.nodes.iter_mut().find(|n| n.id == node_id) else {
                return;
            };
            if node.finished {
                return;
            }
            let mut changed = false;
            if let Some(b) = backend {
                let clean = sanitize_short_label(b, MAX_ROLE_CHARS, "");
                if !clean.is_empty() && node.backend != clean {
                    node.backend = clean;
                    changed = true;
                }
            }
            if let Some(m) = model {
                let clean = sanitize_opt_label(Some(m), MAX_LABEL_CHARS);
                if node.model != clean {
                    node.model = clean;
                    changed = true;
                }
            }
            if let Some(acct_opt) = account {
                let clean = sanitize_opt_label(acct_opt, MAX_LABEL_CHARS);
                if node.account != clean {
                    node.account = clean;
                    changed = true;
                }
            }
            node.last_activity = now;
            if !changed {
                return;
            }
            inner.rev = inner.rev.wrapping_add(1);
            inner.rev
        };
        self.publish_rev(rev);
    }

    pub fn set_model(&self, node_id: &str, model: Option<&str>) {
        let clean = sanitize_opt_label(model, MAX_LABEL_CHARS);
        let now = Instant::now();
        let rev = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            let Some(node) = inner.nodes.iter_mut().find(|n| n.id == node_id) else {
                return;
            };
            if node.finished {
                return;
            }
            node.last_activity = now;
            if node.model == clean {
                return;
            }
            node.model = clean;
            inner.rev = inner.rev.wrapping_add(1);
            inner.rev
        };
        self.publish_rev(rev);
    }

    pub fn set_account(&self, node_id: &str, account: Option<&str>) {
        self.set_session_info(node_id, None, None, Some(account));
    }

    pub fn set_step(&self, node_id: &str, step: AgentStep) {
        let now = Instant::now();
        let rev = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            let Some(node) = inner.nodes.iter_mut().find(|n| n.id == node_id) else {
                return;
            };
            if node.finished {
                return;
            }
            node.last_activity = now;
            if node.step == step {
                return;
            }
            node.step = step;
            inner.rev = inner.rev.wrapping_add(1);
            inner.rev
        };
        self.publish_rev(rev);
    }

    /// Marks that `node_id` started executing tool `name` (sanitized & capped at 64 chars).
    pub fn tool_started(&self, node_id: &str, name: &str) {
        let clean = sanitize_tool_name(name);
        let now = Instant::now();
        let rev = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            let Some(node) = inner.nodes.iter_mut().find(|n| n.id == node_id) else {
                return;
            };
            if node.finished {
                return;
            }
            node.active_tools.clear();
            node.active_tools.push(ActiveTool {
                call_id: None,
                name: clean,
            });
            node.last_activity = now;
            node.sync_tool_step();
            inner.rev = inner.rev.wrapping_add(1);
            inner.rev
        };
        self.publish_rev(rev);
    }

    /// Marks the active tool on `node_id` finished and returns step to `thinking` (or `waiting`).
    pub fn tool_finished(&self, node_id: &str) {
        let now = Instant::now();
        let rev = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            let Some(node) = inner.nodes.iter_mut().find(|n| n.id == node_id) else {
                return;
            };
            if node.finished {
                return;
            }
            node.last_activity = now;
            let had_tool = !node.active_tools.is_empty() || node.current_tool.is_some();
            node.active_tools.clear();
            let prev_step = node.step;
            node.sync_tool_step();
            if !had_tool && prev_step == node.step {
                return;
            }
            inner.rev = inner.rev.wrapping_add(1);
            inner.rev
        };
        self.publish_rev(rev);
    }

    /// Updates tool state from an ACP `ToolCall` event.
    pub fn on_tool_call(&self, node_id: &str, call_id: &str, title: &str, status: &str) {
        let now = Instant::now();
        let terminal = is_terminal_tool_status(status);
        let clean = sanitize_tool_name(title);
        let rev = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            let Some(node) = inner.nodes.iter_mut().find(|n| n.id == node_id) else {
                return;
            };
            if node.finished {
                return;
            }
            node.last_activity = now;
            let prev_tool = node.current_tool.clone();
            let prev_step = node.step;
            if terminal {
                if !call_id.is_empty() {
                    node.active_tools
                        .retain(|t| t.call_id.as_deref() != Some(call_id));
                }
            } else if !call_id.is_empty()
                && let Some(existing) = node
                    .active_tools
                    .iter_mut()
                    .find(|t| t.call_id.as_deref() == Some(call_id))
            {
                existing.name = clean;
            } else {
                node.active_tools.push(ActiveTool {
                    call_id: (!call_id.is_empty()).then(|| call_id.to_string()),
                    name: clean,
                });
            }
            node.sync_tool_step();
            if prev_tool == node.current_tool && prev_step == node.step {
                return;
            }
            inner.rev = inner.rev.wrapping_add(1);
            inner.rev
        };
        self.publish_rev(rev);
    }

    /// Updates tool state from an ACP `ToolUpdate` event.
    pub fn on_tool_update(
        &self,
        node_id: &str,
        call_id: &str,
        title: Option<&str>,
        status: Option<&str>,
    ) {
        let now = Instant::now();
        let terminal = status.is_some_and(is_terminal_tool_status);
        let clean_title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(sanitize_tool_name);
        let rev = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            let Some(node) = inner.nodes.iter_mut().find(|n| n.id == node_id) else {
                return;
            };
            if node.finished {
                return;
            }
            node.last_activity = now;
            let prev_tool = node.current_tool.clone();
            let prev_step = node.step;
            if terminal {
                if !call_id.is_empty() {
                    node.active_tools
                        .retain(|t| t.call_id.as_deref() != Some(call_id));
                } else if let Some(ref name) = clean_title
                    && let Some(pos) = node.active_tools.iter().rposition(|t| t.name == *name)
                {
                    node.active_tools.remove(pos);
                }
                node.sync_tool_step();
            } else if !call_id.is_empty()
                && let Some(existing) = node
                    .active_tools
                    .iter_mut()
                    .find(|t| t.call_id.as_deref() == Some(call_id))
                && let Some(name) = clean_title
            {
                existing.name = name;
                node.sync_tool_step();
            }
            if prev_tool == node.current_tool && prev_step == node.step {
                return;
            }
            inner.rev = inner.rev.wrapping_add(1);
            inner.rev
        };
        self.publish_rev(rev);
    }

    /// Completes a harness MCP tool call from `HarnessToolExecuted`.
    pub fn on_harness_tool_executed(&self, node_id: &str, name: &str) {
        let clean = sanitize_tool_name(name);
        let now = Instant::now();
        let rev = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            let Some(node) = inner.nodes.iter_mut().find(|n| n.id == node_id) else {
                return;
            };
            if node.finished {
                return;
            }
            node.last_activity = now;
            let prev_tool = node.current_tool.clone();
            let prev_step = node.step;
            if let Some(pos) = node.active_tools.iter().rposition(|t| t.name == clean) {
                node.active_tools.remove(pos);
            } else if let Some(pos) = node.active_tools.iter().rposition(|t| t.name == "tool") {
                node.active_tools.remove(pos);
            }
            node.sync_tool_step();
            if prev_tool == node.current_tool && prev_step == node.step {
                return;
            }
            inner.rev = inner.rev.wrapping_add(1);
            inner.rev
        };
        self.publish_rev(rev);
    }

    /// Tracks whether `node_id` is currently waiting on an approval/escalation/stagger gate.
    pub fn on_waiting(&self, node_id: &str, waiting: bool) {
        let now = Instant::now();
        let rev = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            let Some(node) = inner.nodes.iter_mut().find(|n| n.id == node_id) else {
                return;
            };
            if node.finished {
                return;
            }
            let prev_step = node.step;
            if waiting {
                node.waiting_count = node.waiting_count.saturating_add(1);
                node.step = AgentStep::Waiting;
            } else {
                node.waiting_count = node.waiting_count.saturating_sub(1);
                if node.waiting_count == 0 && node.step == AgentStep::Waiting {
                    node.step = if node.current_tool.is_some() {
                        AgentStep::Tool
                    } else {
                        AgentStep::Thinking
                    };
                }
            }
            node.last_activity = now;
            if prev_step == node.step {
                return;
            }
            inner.rev = inner.rev.wrapping_add(1);
            inner.rev
        };
        self.publish_rev(rev);
    }

    /// Records activity without changing the current phase unless `step` was `starting` or
    /// `waiting` (outside an explicit wait gate).
    pub fn activity(&self, node_id: &str) {
        self.touch_activity(node_id, false);
    }

    /// Records chunk/thought streaming activity, moving `starting` into `thinking`.
    pub fn chunk_activity(&self, node_id: &str) {
        self.touch_activity(node_id, true);
    }

    fn touch_activity(&self, node_id: &str, promote_to_thinking: bool) {
        let now = Instant::now();
        let rev = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            let Some(node) = inner.nodes.iter_mut().find(|n| n.id == node_id) else {
                return;
            };
            if node.finished {
                return;
            }
            let was_idle =
                now.saturating_duration_since(node.last_activity) >= ACTIVITY_NOTIFY_MIN_IDLE;
            node.last_activity = now;
            let mut step_changed = false;
            if promote_to_thinking
                && node.current_tool.is_none()
                && node.waiting_count == 0
                && node.step == AgentStep::Starting
            {
                node.step = AgentStep::Thinking;
                step_changed = true;
            }
            if !step_changed && !was_idle {
                return;
            }
            inner.rev = inner.rev.wrapping_add(1);
            inner.rev
        };
        self.publish_rev(rev);
    }

    pub fn finish_ok(&self, node_id: &str) {
        self.finish_inner(node_id, AgentStep::Done);
    }

    pub fn finish_failed(&self, node_id: &str) {
        self.finish_inner(node_id, AgentStep::Failed);
    }

    fn finish_inner(&self, node_id: &str, final_step: AgentStep) {
        let now = Instant::now();
        let rev = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            let Some(idx) = inner.nodes.iter().position(|n| n.id == node_id) else {
                return;
            };
            if inner.nodes[idx].finished {
                return;
            }
            let seq = inner.next_finish_seq;
            inner.next_finish_seq = inner.next_finish_seq.saturating_add(1);
            let node = &mut inner.nodes[idx];
            node.finished = true;
            node.finished_at = Some(now);
            node.finished_seq = Some(seq);
            node.last_activity = now;
            node.active_tools.clear();
            node.current_tool = None;
            node.waiting_count = 0;
            node.step = final_step;
            prune_finished_locked(&mut inner);
            inner.rev = inner.rev.wrapping_add(1);
            inner.rev
        };
        self.publish_rev(rev);
    }

    fn finish_on_drop(&self, node_id: &str) {
        let now = Instant::now();
        let rev = {
            let mut inner = lock_or_recover(&self.inner, "agent_tracker.inner");
            let Some(idx) = inner.nodes.iter().position(|n| n.id == node_id) else {
                return;
            };
            if inner.nodes[idx].finished {
                return;
            }
            let seq = inner.next_finish_seq;
            inner.next_finish_seq = inner.next_finish_seq.saturating_add(1);
            let node = &mut inner.nodes[idx];
            node.finished = true;
            node.finished_at = Some(now);
            node.finished_seq = Some(seq);
            node.last_activity = now;
            node.active_tools.clear();
            node.current_tool = None;
            node.waiting_count = 0;
            if node.step != AgentStep::Failed {
                node.step = AgentStep::Done;
            }
            prune_finished_locked(&mut inner);
            inner.rev = inner.rev.wrapping_add(1);
            inner.rev
        };
        self.publish_rev(rev);
    }

    pub fn snapshot(&self) -> Vec<AgentNode> {
        self.snapshot_at(Instant::now())
    }

    pub fn agents_snapshot(&self) -> AgentsSnapshot {
        self.agents_snapshot_with_rev().1
    }

    pub fn agents_snapshot_with_rev(&self) -> (u64, AgentsSnapshot) {
        let now = Instant::now();
        let inner = lock_or_recover(&self.inner, "agent_tracker.inner");
        let nodes = build_capped_snapshot(&inner, now);
        (
            inner.rev,
            AgentsSnapshot {
                task_id: self.task_id.clone(),
                nodes,
            },
        )
    }

    pub(crate) fn snapshot_at(&self, now: Instant) -> Vec<AgentNode> {
        let inner = lock_or_recover(&self.inner, "agent_tracker.inner");
        build_capped_snapshot(&inner, now)
    }

    fn publish_rev(&self, rev: u64) {
        self.rev_tx.send_if_modified(|cur| {
            if rev > *cur {
                *cur = rev;
                true
            } else {
                false
            }
        });
    }

    pub fn bind_workspace_root(self: &Arc<Self>, root: &Path) -> WorkspaceTrackerBinding {
        bind_workspace_root_internal(self, root)
    }
}

fn prune_finished_locked(inner: &mut TrackerInner) {
    let finished_count = inner
        .nodes
        .iter()
        .filter(|n| n.finished && inner.root_id.as_deref() != Some(n.id.as_str()))
        .count();
    if finished_count <= MAX_FINISHED_AGENT_NODES {
        return;
    }
    let to_drop = finished_count - MAX_FINISHED_AGENT_NODES;
    let mut seqs: Vec<(usize, u64)> = inner
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| n.finished && inner.root_id.as_deref() != Some(n.id.as_str()))
        .map(|(idx, n)| (idx, n.finished_seq.unwrap_or(0)))
        .collect();
    seqs.sort_by_key(|&(_, seq)| seq);
    let drop_set: HashSet<usize> = seqs.into_iter().take(to_drop).map(|(idx, _)| idx).collect();
    let mut idx = 0usize;
    inner.nodes.retain(|_| {
        let keep = !drop_set.contains(&idx);
        idx += 1;
        keep
    });
}

fn build_capped_snapshot(inner: &TrackerInner, now: Instant) -> Vec<AgentNode> {
    if inner.nodes.len() <= MAX_AGENT_NODES {
        return inner.nodes.iter().map(|n| n.to_wire(now)).collect();
    }

    let root_id = inner.root_id.as_deref();
    let mut keep = vec![false; inner.nodes.len()];
    let mut kept = 0usize;

    if let Some(rid) = root_id
        && let Some(pos) = inner.nodes.iter().position(|n| n.id == rid)
    {
        keep[pos] = true;
        kept += 1;
    }

    for (idx, node) in inner.nodes.iter().enumerate() {
        if kept >= MAX_AGENT_NODES {
            break;
        }
        if !keep[idx] && !node.finished {
            keep[idx] = true;
            kept += 1;
        }
    }

    if kept < MAX_AGENT_NODES {
        let mut finished: Vec<(usize, u64)> = inner
            .nodes
            .iter()
            .enumerate()
            .filter(|(idx, n)| !keep[*idx] && n.finished)
            .map(|(idx, n)| (idx, n.finished_seq.unwrap_or(0)))
            .collect();
        finished.sort_by_key(|&(_, seq)| std::cmp::Reverse(seq));
        for (idx, _) in finished.into_iter().take(MAX_AGENT_NODES - kept) {
            keep[idx] = true;
        }
    }

    inner
        .nodes
        .iter()
        .enumerate()
        .filter(|(idx, _)| keep[*idx])
        .map(|(_, node)| node.to_wire(now))
        .collect()
}

/// RAII guard for one tracked agent node; marks the node finished when dropped.
pub struct AgentGuard {
    tracker: Arc<AgentTracker>,
    id: String,
}

impl AgentGuard {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn tracker(&self) -> &Arc<AgentTracker> {
        &self.tracker
    }

    pub fn handle(&self) -> AgentNodeHandle {
        AgentNodeHandle {
            tracker: Arc::clone(&self.tracker),
            id: self.id.clone(),
        }
    }

    pub fn child_context(&self) -> AgentTrackerContext {
        AgentTrackerContext {
            tracker: Arc::clone(&self.tracker),
            parent_id: Some(self.id.clone()),
        }
    }

    pub fn bind_broker_task(&self, broker_task_id: u64) -> BrokerTrackerBinding {
        bind_broker_task(broker_task_id, self.child_context())
    }

    pub fn bind_workspace_root(&self, root: &Path) -> WorkspaceTrackerBinding {
        self.tracker.bind_workspace_root(root)
    }

    pub fn set_session_info(
        &self,
        backend: Option<&str>,
        model: Option<&str>,
        account: Option<Option<&str>>,
    ) {
        self.tracker
            .set_session_info(&self.id, backend, model, account);
    }

    pub fn set_model(&self, model: Option<&str>) {
        self.tracker.set_model(&self.id, model);
    }

    pub fn set_account(&self, account: Option<&str>) {
        self.tracker.set_account(&self.id, account);
    }

    pub fn set_step_starting(&self) {
        self.tracker.set_step(&self.id, AgentStep::Starting);
    }

    pub fn set_step_thinking(&self) {
        self.tracker.set_step(&self.id, AgentStep::Thinking);
    }

    pub fn tool_started(&self, name: &str) {
        self.tracker.tool_started(&self.id, name);
    }

    pub fn tool_finished(&self) {
        self.tracker.tool_finished(&self.id);
    }

    pub fn activity(&self) {
        self.tracker.activity(&self.id);
    }

    pub fn chunk_activity(&self) {
        self.tracker.chunk_activity(&self.id);
    }

    pub fn on_waiting(&self, waiting: bool) {
        self.tracker.on_waiting(&self.id, waiting);
    }

    pub fn waiting_guard(&self) -> WaitingGuard {
        WaitingGuard::new(self.handle())
    }

    pub fn finish_ok(&self) {
        self.tracker.finish_ok(&self.id);
    }

    pub fn finish_failed(&self) {
        self.tracker.finish_failed(&self.id);
    }
}

impl Drop for AgentGuard {
    fn drop(&mut self) {
        self.tracker.finish_on_drop(&self.id);
    }
}

/// Cloneable non-owning handle to a tracked agent node for event pumps and background waiters.
#[derive(Clone)]
pub struct AgentNodeHandle {
    tracker: Arc<AgentTracker>,
    id: String,
}

impl AgentNodeHandle {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn tracker(&self) -> &Arc<AgentTracker> {
        &self.tracker
    }

    pub fn set_model(&self, model: Option<&str>) {
        self.tracker.set_model(&self.id, model);
    }

    pub fn set_account(&self, account: Option<&str>) {
        self.tracker.set_account(&self.id, account);
    }

    pub fn on_tool_call(&self, call_id: &str, title: &str, status: &str) {
        self.tracker.on_tool_call(&self.id, call_id, title, status);
    }

    pub fn on_tool_update(&self, call_id: &str, title: Option<&str>, status: Option<&str>) {
        self.tracker
            .on_tool_update(&self.id, call_id, title, status);
    }

    pub fn on_harness_tool_executed(&self, name: &str) {
        self.tracker.on_harness_tool_executed(&self.id, name);
    }

    pub fn on_status(&self, msg: &str) {
        if let Some(acct) = parse_remote_account_status(msg) {
            self.set_account(acct.as_deref());
        } else if let Some(model) = parse_model_changed_status(msg) {
            self.set_model(Some(&model));
        } else {
            self.activity();
        }
    }

    pub fn on_event(&self, event: &crate::acp::callbacks::HarnessEvent) {
        use crate::acp::callbacks::HarnessEvent;
        match event {
            HarnessEvent::AgentChunk(_) | HarnessEvent::ThoughtChunk(_) => self.chunk_activity(),
            HarnessEvent::ToolCall { id, title, status } => self.on_tool_call(id, title, status),
            HarnessEvent::ToolUpdate {
                id, title, status, ..
            } => self.on_tool_update(id, title.as_deref(), status.as_deref()),
            HarnessEvent::HarnessToolExecuted { name, .. } => self.on_harness_tool_executed(name),
            HarnessEvent::Status(msg) => self.on_status(msg),
            HarnessEvent::BlockedBuiltinTool { .. } | HarnessEvent::Error(_) => self.activity(),
            HarnessEvent::PermissionPrompt(_) => {}
        }
    }

    pub fn activity(&self) {
        self.tracker.activity(&self.id);
    }

    pub fn chunk_activity(&self) {
        self.tracker.chunk_activity(&self.id);
    }

    pub fn on_waiting(&self, waiting: bool) {
        self.tracker.on_waiting(&self.id, waiting);
    }

    pub fn waiting_guard(&self) -> WaitingGuard {
        WaitingGuard::new(self.clone())
    }

    pub fn finish_failed(&self) {
        self.tracker.finish_failed(&self.id);
    }
}

/// RAII guard keeping `step == "waiting"` while an async approval/stagger wait is in flight.
pub struct WaitingGuard {
    node: AgentNodeHandle,
}

impl WaitingGuard {
    fn new(node: AgentNodeHandle) -> Self {
        node.on_waiting(true);
        Self { node }
    }
}

impl Drop for WaitingGuard {
    fn drop(&mut self) {
        self.node.on_waiting(false);
    }
}

/// Task-scoped tracker context linking child subagents to their parent node.
#[derive(Clone)]
pub struct AgentTrackerContext {
    pub tracker: Arc<AgentTracker>,
    pub parent_id: Option<String>,
}

impl AgentTrackerContext {
    pub fn new(tracker: Arc<AgentTracker>, parent_id: Option<String>) -> Self {
        Self { tracker, parent_id }
    }

    pub fn with_root_parent(tracker: Arc<AgentTracker>) -> Self {
        let parent_id = tracker.root_node_id();
        Self { tracker, parent_id }
    }
}

tokio::task_local! {
    static CURRENT_AGENT_TRACKER: Option<AgentTrackerContext>;
}

/// Runs `fut` with `ctx` scoped as the current task's agent tracker context.
pub async fn with_agent_tracker<F: Future>(ctx: Option<AgentTrackerContext>, fut: F) -> F::Output {
    CURRENT_AGENT_TRACKER.scope(ctx, fut).await
}

/// Returns the [`AgentTrackerContext`] scoped for the current task, if any.
pub fn current_agent_tracker() -> Option<AgentTrackerContext> {
    CURRENT_AGENT_TRACKER.try_with(Clone::clone).ok().flatten()
}

static BROKER_TRACKERS: OnceLock<Mutex<HashMap<u64, AgentTrackerContext>>> = OnceLock::new();

fn broker_trackers() -> &'static Mutex<HashMap<u64, AgentTrackerContext>> {
    BROKER_TRACKERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// RAII registration of a broker `task_id` to its tracker node.
pub struct BrokerTrackerBinding {
    task_id: Option<u64>,
}

impl Drop for BrokerTrackerBinding {
    fn drop(&mut self) {
        if let Some(id) = self.task_id {
            lock_or_recover(broker_trackers(), "agent_tracker.broker").remove(&id);
        }
    }
}

pub(crate) fn bind_broker_task(
    broker_task_id: u64,
    ctx: AgentTrackerContext,
) -> BrokerTrackerBinding {
    if broker_task_id == 0 {
        return BrokerTrackerBinding { task_id: None };
    }
    lock_or_recover(broker_trackers(), "agent_tracker.broker").insert(broker_task_id, ctx);
    BrokerTrackerBinding {
        task_id: Some(broker_task_id),
    }
}

pub(crate) fn tracker_for_broker_task(broker_task_id: u64) -> Option<AgentTrackerContext> {
    if broker_task_id == 0 {
        return None;
    }
    lock_or_recover(broker_trackers(), "agent_tracker.broker")
        .get(&broker_task_id)
        .cloned()
}

struct FleetTrackerEntry {
    ctx: AgentTrackerContext,
    workspace_root: Option<PathBuf>,
    seq: u64,
}

static FLEET_TRACKERS: OnceLock<Mutex<HashMap<String, FleetTrackerEntry>>> = OnceLock::new();
static NEXT_REG_SEQ: AtomicU64 = AtomicU64::new(1);

fn fleet_trackers() -> &'static Mutex<HashMap<String, FleetTrackerEntry>> {
    FLEET_TRACKERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// RAII registration of a fleet task id -> root `"manager"` tracker context.
pub struct FleetTrackerBinding {
    fleet_task_id: String,
}

impl Drop for FleetTrackerBinding {
    fn drop(&mut self) {
        lock_or_recover(fleet_trackers(), "agent_tracker.fleet").remove(&self.fleet_task_id);
    }
}

pub fn bind_fleet_task(
    fleet_task_id: impl Into<String>,
    workspace_root: Option<PathBuf>,
    tracker: Arc<AgentTracker>,
) -> FleetTrackerBinding {
    let fleet_task_id = fleet_task_id.into();
    let canon_root = workspace_root.map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    let ctx = AgentTrackerContext::with_root_parent(tracker);
    let seq = NEXT_REG_SEQ.fetch_add(1, Ordering::Relaxed);
    lock_or_recover(fleet_trackers(), "agent_tracker.fleet").insert(
        fleet_task_id.clone(),
        FleetTrackerEntry {
            ctx,
            workspace_root: canon_root,
            seq,
        },
    );
    FleetTrackerBinding { fleet_task_id }
}

pub(crate) fn tracker_for_fleet_task(fleet_task_id: &str) -> Option<AgentTrackerContext> {
    let trimmed = fleet_task_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    lock_or_recover(fleet_trackers(), "agent_tracker.fleet")
        .get(trimmed)
        .map(|entry| entry.ctx.clone())
}

struct WorkspaceTrackerEntry {
    id: u64,
    root: PathBuf,
    tracker: Weak<AgentTracker>,
    seq: u64,
}

static WORKSPACE_TRACKERS: OnceLock<Mutex<Vec<WorkspaceTrackerEntry>>> = OnceLock::new();

fn workspace_trackers() -> &'static Mutex<Vec<WorkspaceTrackerEntry>> {
    WORKSPACE_TRACKERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// RAII registration of a workspace root -> root tracker (for unknown-parent broker runs).
pub struct WorkspaceTrackerBinding {
    id: u64,
}

impl Drop for WorkspaceTrackerBinding {
    fn drop(&mut self) {
        lock_or_recover(workspace_trackers(), "agent_tracker.workspace")
            .retain(|e| e.id != self.id);
    }
}

fn bind_workspace_root_internal(
    tracker: &Arc<AgentTracker>,
    root: &Path,
) -> WorkspaceTrackerBinding {
    let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let id = NEXT_REG_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut list = lock_or_recover(workspace_trackers(), "agent_tracker.workspace");
    list.retain(|e| e.tracker.strong_count() > 0);
    list.push(WorkspaceTrackerEntry {
        id,
        root: canon,
        tracker: Arc::downgrade(tracker),
        seq: id,
    });
    WorkspaceTrackerBinding { id }
}

/// Resolves the caller's tracker context across task-locals, `CallbackHandler` broker tasks, and
/// remote fleet tickets.
pub(crate) fn resolve_caller_tracker(
    remote: Option<&RemoteSubagentTarget>,
) -> Option<AgentTrackerContext> {
    if let Some(ctx) = current_agent_tracker() {
        return Some(ctx);
    }
    if let Some(broker_task_id) = super::subagent_broker::current_task()
        && let Some(ctx) = tracker_for_broker_task(broker_task_id)
    {
        return Some(ctx);
    }
    if let Some(fleet) = remote.and_then(|r| r.fleet.as_ref())
        && let Some(ctx) = tracker_for_fleet_task(&fleet.task_id)
    {
        return Some(ctx);
    }
    None
}

/// Resolves a tracker for a broker-forwarded run whose parent task is unknown, attaching to the
/// matching root tracker's top-level node.
pub(crate) fn tracker_for_unknown_parent(workspace_root: &Path) -> Option<AgentTrackerContext> {
    let canon =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut best: Option<(usize, u64, Arc<AgentTracker>)> = None;

    {
        let fleet = lock_or_recover(fleet_trackers(), "agent_tracker.fleet");
        for entry in fleet.values() {
            if let Some(ref root) = entry.workspace_root
                && canon.starts_with(root)
            {
                let key = (root.as_os_str().len(), entry.seq);
                if best.as_ref().is_none_or(|b| key > (b.0, b.1)) {
                    best = Some((key.0, key.1, Arc::clone(&entry.ctx.tracker)));
                }
            }
        }
    }

    {
        let mut ws = lock_or_recover(workspace_trackers(), "agent_tracker.workspace");
        ws.retain(|e| e.tracker.strong_count() > 0);
        for entry in ws.iter() {
            if canon.starts_with(&entry.root)
                && let Some(tracker) = entry.tracker.upgrade()
            {
                let key = (entry.root.as_os_str().len(), entry.seq);
                if best.as_ref().is_none_or(|b| key > (b.0, b.1)) {
                    best = Some((key.0, key.1, tracker));
                }
            }
        }
    }

    best.map(|(_, _, tracker)| AgentTrackerContext::with_root_parent(tracker))
}

fn is_terminal_tool_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed" | "done" | "failed" | "error" | "cancelled" | "canceled"
    )
}

/// Sanitizes an ACP tool title or name into a canonical short tool name capped at 64 chars.
/// Never keeps paths, arguments, prompts, or whitespace payloads.
pub fn sanitize_tool_name(raw: &str) -> String {
    let mut s = raw.trim();
    for prefix in ["MCP Tool ", "Run ", "run "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start();
            break;
        }
    }

    if let Some(inner) = s
        .strip_prefix("mcp(")
        .and_then(|rest| rest.split(')').next())
        && let Some((_, tool)) = inner.split_once('/')
    {
        s = tool.trim();
    } else {
        for prefix in [
            "mcp__mini-harness__",
            "mcp__mini_harness__",
            "mcp_mini-harness_",
            "mcp_mini_harness_",
            "mini-harness/",
            "mini_harness/",
            "mini-harness:",
            "mini_harness:",
        ] {
            if s.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
            {
                s = s[prefix.len()..].trim_start();
                break;
            }
        }
        if let Some(rest) = s.strip_prefix("mcp__")
            && let Some((_, tool)) = rest.split_once("__")
        {
            s = tool.trim();
        }
    }

    let token_end = s
        .find(|c: char| {
            c.is_whitespace()
                || c.is_control()
                || matches!(
                    c,
                    '(' | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | ':'
                        | ';'
                        | ','
                        | '='
                        | '/'
                        | '\\'
                        | '"'
                        | '\''
                )
        })
        .unwrap_or(s.len());
    let token = &s[..token_end];

    let sanitized: String = token
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(MAX_TOOL_NAME_CHARS)
        .collect();

    if sanitized.is_empty() {
        return "tool".to_string();
    }

    let lower = sanitized.to_ascii_lowercase();
    let candidate = lower.strip_prefix("worker_").unwrap_or(&lower);
    if let Some(canonical) = super::HARNESS_TOOL_NAMES
        .iter()
        .chain(super::EXTRA_TOOL_NAMES.iter())
        .copied()
        .find(|&name| name == candidate)
    {
        return canonical.to_string();
    }

    sanitized
}

/// Extracts an updated account (`Some(Some(new))` or `Some(None)` on clear) from a
/// `CallbackHandler` remote-account status message.
pub fn parse_remote_account_status(msg: &str) -> Option<Option<String>> {
    if let Some(rest) = msg.strip_prefix("Remote account switched from `")
        && let Some((_, after_old)) = rest.split_once("` to `")
        && let Some((new_acct, _)) = after_old.split_once('`')
    {
        let clean = sanitize_short_label(new_acct, MAX_LABEL_CHARS, "");
        return Some((!clean.is_empty()).then_some(clean));
    }
    if msg.starts_with("Remote account `") && msg.ends_with("` cleared") {
        return Some(None);
    }
    None
}

/// Extracts a live model change from a `CallbackHandler` status message.
pub fn parse_model_changed_status(msg: &str) -> Option<String> {
    let raw = msg.strip_prefix("Model changed to ")?;
    sanitize_opt_label(Some(raw), MAX_LABEL_CHARS)
}

fn sanitize_short_label(raw: &str, max_chars: usize, fallback: &str) -> String {
    let clean: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect();
    if clean.is_empty() {
        fallback.to_string()
    } else {
        clean
    }
}

fn sanitize_opt_label(raw: Option<&str>, max_chars: usize) -> Option<String> {
    let raw = raw?;
    let clean: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_child_ids_and_unknown_parent_attach_to_top_level() {
        let tracker = AgentTracker::new("task-1");
        let mgr = tracker.register_manager("middle_manager", "agy", Some("gemini-4"), Some("acc1"));
        assert_eq!(mgr.id(), "manager");

        let sub1 = tracker.register_subagent(Some(mgr.id()), "coder", "claude", None, None);
        assert_eq!(sub1.id(), "sub-1");

        let sub2 = tracker.register_subagent(Some(sub1.id()), "fast", "opencode", None, None);
        assert_eq!(sub2.id(), "sub-2");

        // Unknown parent and None both attach to top-level `"manager"`.
        let _sub3 = tracker.register_subagent(Some("sub-999"), "designer", "agy", None, None);
        let _sub4 = tracker.register_subagent(None, "research", "agy", None, None);

        let snap = tracker.snapshot();
        assert_eq!(snap.len(), 5);
        assert_eq!(snap[0].id, "manager");
        assert_eq!(snap[0].parent_id, None);
        assert_eq!(snap[0].role, "middle_manager");
        assert_eq!(snap[1].id, "sub-1");
        assert_eq!(snap[1].parent_id.as_deref(), Some("manager"));
        assert_eq!(snap[2].id, "sub-2");
        assert_eq!(snap[2].parent_id.as_deref(), Some("sub-1"));
        assert_eq!(snap[3].id, "sub-3");
        assert_eq!(snap[3].parent_id.as_deref(), Some("manager"));
        assert_eq!(snap[4].id, "sub-4");
        assert_eq!(snap[4].parent_id.as_deref(), Some("manager"));
    }

    #[test]
    fn guard_marks_finished_on_drop_and_freezes_elapsed() {
        let tracker = AgentTracker::new("task-drop");
        let mgr = tracker.register_manager("middle_manager", "agy", None, None);
        let t0 = Instant::now();
        {
            let sub = tracker.register_subagent(Some(mgr.id()), "coder", "claude", None, None);
            sub.tool_started("read");
            let running = tracker.snapshot();
            assert!(!running[1].finished);
            assert_eq!(running[1].current_tool.as_deref(), Some("read"));
            assert_eq!(running[1].step.as_deref(), Some(STEP_TOOL));
            std::thread::sleep(Duration::from_millis(15));
        }

        let after_drop = tracker.snapshot();
        assert!(after_drop[1].finished);
        assert_eq!(after_drop[1].current_tool, None);
        assert_eq!(after_drop[1].step.as_deref(), Some(STEP_DONE));
        let frozen_elapsed = after_drop[1].elapsed_ms;
        assert!(frozen_elapsed >= 10, "elapsed={frozen_elapsed}");

        let later = tracker.snapshot_at(t0 + Duration::from_millis(500));
        assert_eq!(later[1].elapsed_ms, frozen_elapsed);
    }

    #[test]
    fn idle_and_elapsed_timing_and_activity_reset() {
        let tracker = AgentTracker::new("task-time");
        let mgr = tracker.register_manager("middle_manager", "agy", None, None);
        let start = Instant::now();
        let snap0 = tracker.snapshot_at(start + Duration::from_millis(120));
        assert!(snap0[0].elapsed_ms >= 120);
        assert!(snap0[0].idle_ms >= 120);

        mgr.activity();
        let snap1 = tracker.snapshot();
        assert!(snap1[0].idle_ms < 50, "idle_ms={}", snap1[0].idle_ms);

        mgr.tool_started("edit");
        assert_eq!(tracker.snapshot()[0].step.as_deref(), Some(STEP_TOOL));
        assert_eq!(tracker.snapshot()[0].current_tool.as_deref(), Some("edit"));
        mgr.tool_finished();
        assert_eq!(tracker.snapshot()[0].current_tool, None);
        assert_eq!(tracker.snapshot()[0].step.as_deref(), Some(STEP_THINKING));
    }

    #[test]
    fn finished_cap_keeps_last_16_and_snapshot_caps_at_max_agent_nodes() {
        let tracker = AgentTracker::new("task-cap");
        let _mgr = tracker.register_manager("middle_manager", "agy", None, None);

        // Register 20 finished subagents; only the last 16 finished subagents are kept + manager.
        for i in 1..=20 {
            let sub = tracker.register_subagent(Some("manager"), "fast", "agy", None, None);
            assert_eq!(sub.id(), format!("sub-{i}"));
        }
        let snap = tracker.snapshot();
        assert_eq!(snap.len(), 1 + MAX_FINISHED_AGENT_NODES);
        assert_eq!(snap[0].id, "manager");
        assert_eq!(snap[1].id, "sub-5");
        assert_eq!(snap[16].id, "sub-20");

        // Now add > MAX_AGENT_NODES active subagents; snapshot must stay <= MAX_AGENT_NODES.
        let mut active = Vec::new();
        for _ in 0..70 {
            active.push(tracker.register_subagent(Some("manager"), "coder", "claude", None, None));
        }
        let big_snap = tracker.snapshot();
        assert_eq!(big_snap.len(), MAX_AGENT_NODES);
        assert_eq!(big_snap[0].id, "manager");
        assert!(big_snap.iter().all(|n| !n.finished));
    }

    #[test]
    fn tool_name_sanitization_and_64_char_cap() {
        assert_eq!(sanitize_tool_name("MCP Tool read"), "read");
        assert_eq!(
            sanitize_tool_name("Run mcp_mini-harness_subagent"),
            "subagent"
        );
        assert_eq!(sanitize_tool_name("mcp__mini-harness__edit"), "edit");
        assert_eq!(sanitize_tool_name("mcp__mini_harness__shell"), "shell");
        assert_eq!(
            sanitize_tool_name("mcp(mini-harness/scope_request)"),
            "scope_request"
        );
        assert_eq!(sanitize_tool_name("Read /home/efe/.env"), "read");
        assert_eq!(sanitize_tool_name("shell: cat .credentials.json"), "shell");
        assert_eq!(sanitize_tool_name("Bash(rm -rf /tmp/x)"), "Bash");
        assert_eq!(sanitize_tool_name("mcp__playwright__navigate"), "navigate");
        assert_eq!(sanitize_tool_name("  \n\t  "), "tool");
        let long = "x".repeat(100);
        assert_eq!(sanitize_tool_name(&long).len(), MAX_TOOL_NAME_CHARS);
    }

    #[test]
    fn session_info_and_failover_account_update() {
        let tracker = AgentTracker::new("task-failover");
        let sub = tracker.register_subagent(None, "coder", "claude", Some("sonnet"), Some("acc-a"));
        sub.set_session_info(Some("agy"), Some("gemini-4"), Some(Some("acc-b")));
        let snap = tracker.snapshot();
        assert_eq!(snap[0].backend, "agy");
        assert_eq!(snap[0].model.as_deref(), Some("gemini-4"));
        assert_eq!(snap[0].account.as_deref(), Some("acc-b"));

        assert_eq!(
            parse_remote_account_status("Remote account switched from `acc-b` to `acc-c` (agy)"),
            Some(Some("acc-c".to_string()))
        );
        assert_eq!(
            parse_remote_account_status("Remote account `acc-c` cleared"),
            Some(None)
        );
    }

    #[tokio::test]
    async fn task_local_broker_and_fleet_context_propagation() {
        let dir = tempfile::tempdir().unwrap();
        let tracker = AgentTracker::new("fleet-task-42");
        let mgr = tracker.register_manager("middle_manager", "agy", None, None);

        assert!(current_agent_tracker().is_none());
        with_agent_tracker(Some(mgr.child_context()), async {
            let cur = current_agent_tracker().unwrap();
            assert_eq!(cur.parent_id.as_deref(), Some("manager"));
            assert_eq!(cur.tracker.task_id(), "fleet-task-42");
        })
        .await;
        assert!(current_agent_tracker().is_none());

        let _fleet_bind = bind_fleet_task(
            "fleet-task-42",
            Some(dir.path().to_path_buf()),
            Arc::clone(&tracker),
        );
        let target = RemoteSubagentTarget {
            fleet: Some(harness_core::fleet::proto::FleetTicket {
                task_id: "fleet-task-42".to_string(),
                ticket: "tk".to_string(),
            }),
            ..Default::default()
        };
        let resolved_mgr = resolve_caller_tracker(Some(&target)).unwrap();
        assert_eq!(resolved_mgr.parent_id.as_deref(), Some("manager"));

        let sub1 = tracker.register_subagent(
            resolved_mgr.parent_id.as_deref(),
            "coder",
            "claude",
            None,
            None,
        );
        let _broker_bind = sub1.bind_broker_task(77);
        let via_broker = tracker_for_broker_task(77).unwrap();
        assert_eq!(via_broker.parent_id.as_deref(), Some("sub-1"));

        let sub_dir = dir.path().join("nested");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let unknown = tracker_for_unknown_parent(&sub_dir).unwrap();
        assert_eq!(unknown.parent_id.as_deref(), Some("manager"));
    }

    #[test]
    fn serde_round_trip_with_missing_optional_fields() {
        let minimal_json = serde_json::json!({
            "task_id": "t-serde",
            "nodes": [
                {
                    "id": "manager",
                    "role": "middle_manager"
                },
                {
                    "id": "sub-1",
                    "parent_id": "manager",
                    "role": "coder",
                    "backend": "claude",
                    "current_tool": "edit",
                    "step": "tool",
                    "finished": false,
                    "elapsed_ms": 42,
                    "idle_ms": 7
                }
            ]
        });
        let parsed: AgentsSnapshot = serde_json::from_value(minimal_json).unwrap();
        assert_eq!(parsed.task_id, "t-serde");
        assert_eq!(parsed.nodes.len(), 2);
        assert_eq!(parsed.nodes[0].id, "manager");
        assert_eq!(parsed.nodes[0].parent_id, None);
        assert_eq!(parsed.nodes[0].backend, "");
        assert_eq!(parsed.nodes[0].model, None);
        assert_eq!(parsed.nodes[0].account, None);
        assert_eq!(parsed.nodes[0].current_tool, None);
        assert_eq!(parsed.nodes[0].step, None);
        assert!(!parsed.nodes[0].finished);
        assert_eq!(parsed.nodes[0].elapsed_ms, 0);
        assert_eq!(parsed.nodes[0].idle_ms, 0);

        let re_encoded = serde_json::to_value(&parsed).unwrap();
        assert!(re_encoded["nodes"][0].get("parent_id").is_none());
        assert!(re_encoded["nodes"][0].get("model").is_none());
        let round_tripped: AgentsSnapshot = serde_json::from_value(re_encoded).unwrap();
        assert_eq!(round_tripped, parsed);
    }
}
