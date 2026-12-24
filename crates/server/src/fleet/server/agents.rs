//! Live multi-agent execution tree builder and snapshot sanitizer.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use harness_core::fleet::proto::{AgentNode, AgentsSnapshot, MAX_AGENT_NODES};
use harness_core::fleet::redact::redact_secrets;
use serde::Serialize;
use serde_json::Value;

use super::{AdminCore, FleetState, TaskOwner, now_ms};
use crate::main_agent::workflow::HandoffState;

/// Idle duration threshold after which a non-tool active agent is marked stalled (300 s).
pub const STALL_IDLE_THRESHOLD_MS: u64 = 300 * 1000;
/// Idle duration threshold while a tool is running (1800 s; builds can be silently active).
pub const STALL_TOOL_IDLE_THRESHOLD_MS: u64 = 1800 * 1000;

const MAX_SHORT_STR_CHARS: usize = 64;
const MAX_LONG_STR_CHARS: usize = 128;

#[derive(Debug, Clone)]
pub(super) struct StoredAgentsSnapshot {
    pub(super) nodes: Vec<AgentNode>,
    pub(super) received_at: Instant,
}

/// Availability of live agent tracking for a running worker task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTrackingState {
    Live,
    Unavailable,
}

/// One live agent node inside a worker task tree, with current elapsed/idle and stall status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiveAgentNode {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub role: String,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    pub finished: bool,
    pub elapsed_ms: u64,
    pub idle_ms: u64,
    pub stalled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<LiveAgentNode>,
}

/// Worker task entry inside the live agents tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskAgentsNode {
    pub task_id: String,
    pub worker_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub owner_kind: &'static str,
    pub tracking: AgentTrackingState,
    pub nodes: Vec<LiveAgentNode>,
}

/// Active Main Agent handoff and its currently attached worker task tree (if any).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HandoffAgentsNode {
    pub id: String,
    pub title: String,
    pub state: HandoffState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub workflow: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskAgentsNode>,
}

/// Main Agent root node and its active handoffs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MainAgentNode {
    pub role: &'static str,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub busy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    pub handoffs: Vec<HandoffAgentsNode>,
}

/// Complete live agents view: Main Agent -> active handoffs -> task nodes, plus standalone tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiveAgentsTree {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<MainAgentNode>,
    pub tasks: Vec<TaskAgentsNode>,
}

impl LiveAgentsTree {
    /// Returns true if Main Agent is busy, any handoff is active, or any standalone task is running.
    pub fn has_active_agents(&self) -> bool {
        let main_active = self
            .main
            .as_ref()
            .is_some_and(|m| m.busy || !m.handoffs.is_empty());
        main_active || !self.tasks.is_empty()
    }
}

fn sanitize_text(raw: &str, max_chars: usize) -> String {
    // Keep whitespace controls briefly so multiline PEM blocks redact before collapsing whitespace.
    let pre: String = raw
        .chars()
        .filter(|&c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
        .collect();
    let step1 = redact_secrets(&pre);
    let cleaned: String = step1
        .chars()
        .filter_map(|c| {
            if matches!(c, '\n' | '\r' | '\t') {
                Some(' ')
            } else if c.is_control() {
                None
            } else {
                Some(c)
            }
        })
        .collect();
    let step2 = redact_secrets(cleaned.trim());
    step2.trim().chars().take(max_chars).collect()
}

fn sanitize_opt_text(raw: Option<&str>, max_chars: usize) -> Option<String> {
    raw.map(|s| sanitize_text(s, max_chars))
        .filter(|s| !s.is_empty())
}

fn sanitize_snapshot(snapshot: AgentsSnapshot) -> Option<(String, Vec<AgentNode>)> {
    if snapshot.task_id.trim().is_empty() || snapshot.nodes.len() > MAX_AGENT_NODES {
        return None;
    }
    let mut seen_ids = HashSet::with_capacity(snapshot.nodes.len());
    let mut nodes = Vec::with_capacity(snapshot.nodes.len());
    for node in snapshot.nodes {
        let id = sanitize_text(&node.id, MAX_SHORT_STR_CHARS);
        if id.is_empty() || !seen_ids.insert(id.clone()) {
            continue;
        }
        let parent_id = sanitize_opt_text(node.parent_id.as_deref(), MAX_SHORT_STR_CHARS);
        let role_raw = sanitize_text(&node.role, MAX_SHORT_STR_CHARS);
        let role = if role_raw.is_empty() {
            "agent".to_string()
        } else {
            role_raw
        };
        nodes.push(AgentNode {
            id,
            parent_id,
            role,
            backend: sanitize_text(&node.backend, MAX_SHORT_STR_CHARS),
            model: sanitize_opt_text(node.model.as_deref(), MAX_LONG_STR_CHARS),
            account: sanitize_opt_text(node.account.as_deref(), MAX_LONG_STR_CHARS),
            current_tool: sanitize_opt_text(node.current_tool.as_deref(), MAX_LONG_STR_CHARS),
            step: sanitize_opt_text(node.step.as_deref(), MAX_SHORT_STR_CHARS),
            finished: node.finished,
            elapsed_ms: node.elapsed_ms,
            idle_ms: node.idle_ms,
        });
    }
    Some((snapshot.task_id, nodes))
}

fn owner_kind(owner: TaskOwner) -> &'static str {
    match owner {
        TaskOwner::Admin(_) => "admin",
        TaskOwner::Ctl(_) => "ctl",
    }
}

fn is_tool_running(node: &AgentNode) -> bool {
    node.current_tool.as_deref().is_some_and(|t| !t.is_empty())
        || node.step.as_deref() == Some("tool")
}

fn is_stalled(node: &AgentNode, current_idle_ms: u64) -> bool {
    if node.finished {
        return false;
    }
    let threshold_ms = if is_tool_running(node) {
        STALL_TOOL_IDLE_THRESHOLD_MS
    } else {
        STALL_IDLE_THRESHOLD_MS
    };
    current_idle_ms > threshold_ms
}

fn materialize_node(
    idx: usize,
    nodes: &[AgentNode],
    children_of: &[Vec<usize>],
    since_ms: u64,
) -> LiveAgentNode {
    let n = &nodes[idx];
    let idle_ms = n.idle_ms.saturating_add(since_ms);
    let elapsed_ms = if n.finished {
        n.elapsed_ms
    } else {
        n.elapsed_ms.saturating_add(since_ms)
    };
    let stalled = is_stalled(n, idle_ms);
    let children = children_of[idx]
        .iter()
        .map(|&child_idx| materialize_node(child_idx, nodes, children_of, since_ms))
        .collect();
    LiveAgentNode {
        id: n.id.clone(),
        parent_id: n.parent_id.clone(),
        role: n.role.clone(),
        backend: n.backend.clone(),
        model: n.model.clone(),
        account: n.account.clone(),
        current_tool: n.current_tool.clone(),
        step: n.step.clone(),
        finished: n.finished,
        elapsed_ms,
        idle_ms,
        stalled,
        children,
    }
}

fn build_node_tree(nodes: &[AgentNode], since_ms: u64) -> Vec<LiveAgentNode> {
    if nodes.is_empty() {
        return Vec::new();
    }
    let id_to_idx: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();

    let mut parent_of: Vec<Option<usize>> = vec![None; nodes.len()];
    for (i, node) in nodes.iter().enumerate() {
        let mut cand = node
            .parent_id
            .as_deref()
            .and_then(|pid| id_to_idx.get(pid).copied())
            .filter(|&p| p != i);
        if let Some(start) = cand {
            // Break cycles cleanly by dropping the closing edge so every node renders once.
            let mut cur = Some(start);
            let mut steps = 0usize;
            while let Some(p) = cur {
                if p == i || steps >= nodes.len() {
                    cand = None;
                    break;
                }
                steps += 1;
                cur = parent_of[p];
            }
        }
        parent_of[i] = cand;
    }

    let mut children_of: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    let mut roots: Vec<usize> = Vec::new();
    for (i, parent) in parent_of.iter().enumerate() {
        match parent {
            Some(p) => children_of[*p].push(i),
            None => roots.push(i),
        }
    }
    roots.sort_by_key(|&idx| usize::from(nodes[idx].id != "manager"));

    roots
        .into_iter()
        .map(|idx| materialize_node(idx, nodes, &children_of, since_ms))
        .collect()
}

struct TaskSnapshotRow {
    task_id: String,
    worker_id: String,
    project_id: Option<String>,
    owner: TaskOwner,
    agents: Option<StoredAgentsSnapshot>,
}

fn build_task_node(
    row: TaskSnapshotRow,
    fallback_project_id: Option<&str>,
    now: Instant,
) -> TaskAgentsNode {
    let project_id = sanitize_opt_text(
        row.project_id.as_deref().or(fallback_project_id),
        MAX_LONG_STR_CHARS,
    );
    let (tracking, nodes) = match row.agents.as_ref() {
        Some(snap) => {
            let since_ms =
                u64::try_from(now.saturating_duration_since(snap.received_at).as_millis())
                    .unwrap_or(u64::MAX);
            (
                AgentTrackingState::Live,
                build_node_tree(&snap.nodes, since_ms),
            )
        }
        None => (AgentTrackingState::Unavailable, Vec::new()),
    };
    TaskAgentsNode {
        task_id: sanitize_text(&row.task_id, MAX_SHORT_STR_CHARS),
        worker_id: sanitize_text(&row.worker_id, MAX_LONG_STR_CHARS),
        project_id,
        owner_kind: owner_kind(row.owner),
        tracking,
        nodes,
    }
}

impl FleetState {
    /// Validates, sanitizes, and stores an inbound `fleet/agents` snapshot on a live task
    /// belonging to `(worker_id, conn_id)`. Returns `false` if rejected or task is unknown.
    pub(crate) fn record_agents_snapshot(
        &self,
        worker_id: &str,
        conn_id: u64,
        params: Value,
    ) -> bool {
        let Ok(snapshot) = serde_json::from_value::<AgentsSnapshot>(params) else {
            return false;
        };
        let Some((task_id, nodes)) = sanitize_snapshot(snapshot) else {
            return false;
        };
        let received_at = Instant::now();
        let mut tasks = self.tasks.lock().expect("tasks lock poisoned");
        let Some(entry) = tasks.get_mut(&task_id) else {
            return false;
        };
        if entry.worker_id != worker_id || entry.worker_conn_id != conn_id {
            return false;
        }
        entry.agents = Some(StoredAgentsSnapshot { nodes, received_at });
        true
    }

    /// Builds the live agents tree: Main Agent -> active handoffs -> task nodes, plus standalone tasks.
    pub fn live_agents_tree(&self) -> LiveAgentsTree {
        self.live_agents_tree_at(Instant::now(), now_ms())
    }

    pub(crate) fn live_agents_tree_at(&self, now: Instant, now_unix_ms: u64) -> LiveAgentsTree {
        // Snapshot live task metadata first so we never hold `tasks` across `main_hub` locks.
        let mut task_rows: HashMap<String, TaskSnapshotRow> = {
            let tasks = self.tasks.lock().expect("tasks lock poisoned");
            tasks
                .iter()
                .map(|(task_id, entry)| {
                    (
                        task_id.clone(),
                        TaskSnapshotRow {
                            task_id: task_id.clone(),
                            worker_id: entry.worker_id.clone(),
                            project_id: entry.project_id.clone(),
                            owner: entry.owner,
                            agents: entry.agents.clone(),
                        },
                    )
                })
                .collect()
        };

        let main = self.main_hub().map(|hub| {
            let main_status = hub.status();
            let agent_status = hub.agent().status();
            let mut active_handoffs: Vec<_> = hub
                .list_handoffs()
                .into_iter()
                .filter(|h| !h.state.is_terminal())
                .collect();
            active_handoffs.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));

            let handoffs = active_handoffs
                .into_iter()
                .map(|h| {
                    let task = hub
                        .active_handoff_task(&h.id)
                        .and_then(|active| task_rows.remove(&active.task_id))
                        .map(|row| build_task_node(row, h.project_id.as_deref(), now));
                    HandoffAgentsNode {
                        id: sanitize_text(&h.id, MAX_SHORT_STR_CHARS),
                        title: sanitize_text(&h.title, MAX_LONG_STR_CHARS),
                        state: h.state,
                        project_id: sanitize_opt_text(h.project_id.as_deref(), MAX_LONG_STR_CHARS),
                        workflow: sanitize_text(&h.workflow, MAX_SHORT_STR_CHARS),
                        task,
                    }
                })
                .collect();

            let elapsed_ms = if main_status.busy {
                agent_status
                    .turn_started_at_ms
                    .map(|started| now_unix_ms.saturating_sub(started))
            } else {
                None
            };

            MainAgentNode {
                role: "main",
                backend: sanitize_text(&main_status.backend, MAX_SHORT_STR_CHARS),
                model: sanitize_opt_text(main_status.model.as_deref(), MAX_LONG_STR_CHARS),
                busy: main_status.busy,
                elapsed_ms,
                handoffs,
            }
        });

        let mut remaining: Vec<TaskSnapshotRow> = task_rows.into_values().collect();
        remaining.sort_by(|a, b| {
            a.project_id
                .cmp(&b.project_id)
                .then_with(|| a.task_id.cmp(&b.task_id))
        });
        let tasks = remaining
            .into_iter()
            .map(|row| build_task_node(row, None, now))
            .collect();

        LiveAgentsTree { main, tasks }
    }
}

impl AdminCore {
    /// Returns the live multi-agent tree across the Main Agent, active handoffs, and tasks.
    pub fn live_agents_tree(&self) -> LiveAgentsTree {
        self.fleet.live_agents_tree()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::time::Duration;

    use harness_core::fleet::proto::FleetServerConfig;
    use harness_core::sync::lock_or_recover;
    use serde_json::json;
    use tokio::sync::{Notify, mpsc, oneshot};

    use super::*;
    use crate::admin::agent::AdminAgentConfig;
    use crate::config::BackendPreset;
    use crate::fleet::server::TaskEntry;
    use crate::main_agent::workflow::Handoff;
    use crate::main_agent::{ActiveHandoffTask, MainAgentHub, MainAgentOptions};
    use crate::provision::Origin;
    use workflow_core::Outcome;

    fn insert_task_with_agents(
        state: &FleetState,
        task_id: &str,
        worker_id: &str,
        conn_id: u64,
        owner: TaskOwner,
        project_id: Option<&str>,
    ) {
        let (events_tx, _events_rx) = mpsc::channel(4);
        let (done_tx, _done_rx) = oneshot::channel();
        state.tasks.lock().unwrap().insert(
            task_id.to_string(),
            TaskEntry {
                worker_id: worker_id.to_string(),
                worker_conn_id: conn_id,
                token_id: "tok".to_string(),
                token_name: "tok".to_string(),
                ticket: "tick".to_string(),
                owner,
                first_slot: None,
                acp_count: Arc::new(AtomicUsize::new(0)),
                slot_freed: Arc::new(Notify::new()),
                acp_kills: Vec::new(),
                events: events_tx,
                done: Some(done_tx),
                dropped: Arc::new(AtomicU64::new(0)),
                project_id: project_id.map(str::to_string),
                agents: None,
            },
        );
    }

    fn mk_node(id: &str, parent_id: Option<&str>, role: &str) -> AgentNode {
        AgentNode {
            id: id.to_string(),
            parent_id: parent_id.map(str::to_string),
            role: role.to_string(),
            backend: "claude".to_string(),
            model: Some("sonnet-4".to_string()),
            account: Some("acct-1".to_string()),
            current_tool: None,
            step: Some("thinking".to_string()),
            finished: false,
            elapsed_ms: 10_000,
            idle_ms: 1_000,
        }
    }

    #[test]
    fn sanitize_strips_controls_redacts_secrets_and_caps_lengths() {
        let long_150 = "x".repeat(150);
        let snap = AgentsSnapshot {
            task_id: "t-1".into(),
            nodes: vec![AgentNode {
                id: format!("sub-1\x00\x1b[31m{}", "a".repeat(80)),
                parent_id: Some("manager\n\r\t".into()),
                role: "coder\x07 mht_deadbeef00112233445566778899aabb".into(),
                backend: "Bearer super_secret_token_value".into(),
                model: Some(format!("ghp_secret1234567890abcdef {long_150}")),
                account: Some(format!("token=my_secret_value {long_150}")),
                current_tool: Some(format!("shell\n\x00 {long_150}")),
                step: Some("tool\r\n".into()),
                finished: false,
                elapsed_ms: 500,
                idle_ms: 100,
            }],
        };

        let (tid, nodes) = sanitize_snapshot(snap).expect("valid snapshot");
        assert_eq!(tid, "t-1");
        assert_eq!(nodes.len(), 1);
        let n = &nodes[0];
        assert_eq!(n.id.chars().count(), MAX_SHORT_STR_CHARS);
        assert!(!n.id.chars().any(char::is_control));
        assert_eq!(n.parent_id.as_deref(), Some("manager"));
        assert!(!n.role.contains("mht_"));
        assert!(n.role.contains("[REDACTED]"));
        assert!(!n.role.chars().any(char::is_control));
        assert!(!n.backend.contains("super_secret_token_value"));
        assert!(n.backend.contains("[REDACTED]"));
        let model = n.model.as_deref().unwrap();
        assert!(!model.contains("ghp_"));
        assert!(model.contains("[REDACTED]"));
        assert_eq!(model.chars().count(), MAX_LONG_STR_CHARS);
        let account = n.account.as_deref().unwrap();
        assert!(!account.contains("my_secret_value"));
        assert_eq!(account.chars().count(), MAX_LONG_STR_CHARS);
        let tool = n.current_tool.as_deref().unwrap();
        assert!(!tool.chars().any(char::is_control));
        assert_eq!(tool.chars().count(), MAX_LONG_STR_CHARS);
        assert_eq!(n.step.as_deref(), Some("tool"));
    }

    #[test]
    fn record_snapshot_rejects_wrong_worker_wrong_conn_and_oversize() {
        let state = FleetState::new(FleetServerConfig::default(), None);
        insert_task_with_agents(&state, "t-1", "w-1", 10, TaskOwner::Admin(1), None);

        let payload = json!(AgentsSnapshot {
            task_id: "t-1".into(),
            nodes: vec![mk_node("manager", None, "manager")],
        });

        // Different worker_id -> rejected.
        assert!(!state.record_agents_snapshot("w-other", 10, payload.clone()));
        // Same worker_id, stale/wrong conn_id -> rejected.
        assert!(!state.record_agents_snapshot("w-1", 99, payload.clone()));
        // Unknown task_id -> rejected.
        assert!(!state.record_agents_snapshot(
            "w-1",
            10,
            json!(AgentsSnapshot {
                task_id: "t-missing".into(),
                nodes: vec![mk_node("manager", None, "manager")],
            })
        ));
        // Over MAX_AGENT_NODES -> rejected.
        let too_many: Vec<AgentNode> = (0..=MAX_AGENT_NODES)
            .map(|i| mk_node(&format!("sub-{i}"), Some("manager"), "coder"))
            .collect();
        assert!(!state.record_agents_snapshot(
            "w-1",
            10,
            json!(AgentsSnapshot {
                task_id: "t-1".into(),
                nodes: too_many,
            })
        ));
        assert!(
            state
                .tasks
                .lock()
                .unwrap()
                .get("t-1")
                .unwrap()
                .agents
                .is_none(),
            "rejected snapshots must not populate task entry"
        );

        // Matching (worker_id, conn_id) -> accepted, and finishes clean it up.
        assert!(state.record_agents_snapshot("w-1", 10, payload));
        assert!(
            state
                .tasks
                .lock()
                .unwrap()
                .get("t-1")
                .unwrap()
                .agents
                .is_some()
        );
        assert!(state.finish_task("t-1"));
        assert!(!state.tasks.lock().unwrap().contains_key("t-1"));
    }

    #[test]
    fn stall_thresholds_respect_tool_running_and_finished_state() {
        let now = Instant::now();
        let received_at = now - Duration::from_secs(10);

        let snap = StoredAgentsSnapshot {
            received_at,
            nodes: vec![
                // 290_000 + 10_000 = 300_000 -> NOT stalled (strict > 300s)
                AgentNode {
                    idle_ms: 290_000,
                    elapsed_ms: 50_000,
                    ..mk_node("n-boundary", None, "coder")
                },
                // 290_001 + 10_000 = 300_001 -> stalled (> 300s)
                AgentNode {
                    idle_ms: 290_001,
                    elapsed_ms: 50_000,
                    ..mk_node("n-stalled", None, "coder")
                },
                // Tool running: 1_790_000 + 10_000 = 1_800_000 -> NOT stalled (<= 1800s)
                AgentNode {
                    idle_ms: 1_790_000,
                    elapsed_ms: 1_800_000,
                    current_tool: Some("shell".into()),
                    step: Some("tool".into()),
                    ..mk_node("n-tool-ok", None, "coder")
                },
                // Tool running: 1_790_001 + 10_000 = 1_800_001 -> stalled (> 1800s)
                AgentNode {
                    idle_ms: 1_790_001,
                    elapsed_ms: 1_800_000,
                    current_tool: Some("shell".into()),
                    step: Some("tool".into()),
                    ..mk_node("n-tool-stalled", None, "coder")
                },
                // Finished: never stalled, elapsed frozen at reported duration
                AgentNode {
                    idle_ms: 5_000_000,
                    elapsed_ms: 42_000,
                    finished: true,
                    step: Some("done".into()),
                    ..mk_node("n-done", None, "fast")
                },
            ],
        };

        let since_ms = 10_000;
        let tree = build_node_tree(&snap.nodes, since_ms);
        let by_id = |id: &str| tree.iter().find(|n| n.id == id).unwrap();

        let b = by_id("n-boundary");
        assert_eq!(b.idle_ms, 300_000);
        assert_eq!(b.elapsed_ms, 60_000);
        assert!(!b.stalled);

        let s = by_id("n-stalled");
        assert_eq!(s.idle_ms, 300_001);
        assert_eq!(s.elapsed_ms, 60_000);
        assert!(s.stalled);

        let tok = by_id("n-tool-ok");
        assert_eq!(tok.idle_ms, 1_800_000);
        assert!(!tok.stalled);

        let ts = by_id("n-tool-stalled");
        assert_eq!(ts.idle_ms, 1_800_001);
        assert!(ts.stalled);

        let d = by_id("n-done");
        assert_eq!(d.idle_ms, 5_010_000);
        assert_eq!(d.elapsed_ms, 42_000);
        assert!(!d.stalled);
    }

    #[test]
    fn tree_builder_breaks_cycles_and_promotes_orphans() {
        let nodes = vec![
            mk_node("a", Some("b"), "coder"),
            mk_node("b", Some("a"), "designer"),
            mk_node("orphan", Some("missing"), "fast"),
        ];
        let tree = build_node_tree(&nodes, 0);
        // "orphan" and broken-cycle root ("b") are roots, "a" is child of "b".
        assert_eq!(tree.len(), 2);
        let b = tree.iter().find(|n| n.id == "b").unwrap();
        assert_eq!(b.children.len(), 1);
        assert_eq!(b.children[0].id, "a");
        assert!(tree.iter().any(|n| n.id == "orphan"));
    }

    #[tokio::test]
    async fn live_agents_tree_merges_main_handoffs_subagents_and_standalone_tasks() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let dir = tempfile::tempdir().unwrap();
        let main = MainAgentHub::new(
            state.admin_core(),
            AdminAgentConfig {
                default_backend: BackendPreset::Claude,
                fleet_addr: "127.0.0.1:1".into(),
                ..Default::default()
            },
            MainAgentOptions {
                root: Some(dir.path().join("main")),
                ..Default::default()
            },
        )
        .unwrap();
        state.set_main_hub(Arc::clone(&main));
        main.agent().set_busy_for_test(true);

        let origin = Origin {
            frontend: "web".into(),
            principal_id: "adm".into(),
            level: crate::fleet::tokens::AdminLevel::Admin,
        };
        {
            let mut hmap = main.handoffs.lock().unwrap();
            hmap.insert(
                "h-active".into(),
                Handoff {
                    id: "h-active".into(),
                    workflow: "direct".into(),
                    project_id: Some("proj-a".into()),
                    title: "Implement live tree".into(),
                    panel: None,
                    state: HandoffState::Running,
                    workflow_state: json!({}),
                    outcome: None,
                    asks: Vec::new(),
                    outstanding: Vec::new(),
                    origin: origin.clone(),
                    reply_chat_id: None,
                    last_report_changed_files: Vec::new(),
                    timeout_secs: None,
                    created_at: 100,
                    updated_at: 100,
                },
            );
            hmap.insert(
                "h-done".into(),
                Handoff {
                    id: "h-done".into(),
                    workflow: "direct".into(),
                    project_id: Some("proj-a".into()),
                    title: "Already finished".into(),
                    panel: None,
                    state: HandoffState::Done,
                    workflow_state: json!({}),
                    outcome: Some(Outcome::Completed {
                        summary: "ok".into(),
                    }),
                    asks: Vec::new(),
                    outstanding: Vec::new(),
                    origin,
                    reply_chat_id: None,
                    last_report_changed_files: Vec::new(),
                    timeout_secs: None,
                    created_at: 50,
                    updated_at: 90,
                },
            );
        }

        // Handoff task with live snapshot (manager -> sub-1).
        insert_task_with_agents(
            &state,
            "t-handoff",
            "w-1",
            1,
            TaskOwner::Admin(0),
            Some("proj-a"),
        );
        lock_or_recover(&main.handoff_tasks, "handoff_tasks").insert(
            "h-active".into(),
            ActiveHandoffTask {
                worker_id: "w-1".into(),
                task_id: "t-handoff".into(),
            },
        );
        assert!(state.record_agents_snapshot(
            "w-1",
            1,
            json!(AgentsSnapshot {
                task_id: "t-handoff".into(),
                nodes: vec![
                    mk_node("sub-1", Some("manager"), "coder"),
                    mk_node("manager", None, "manager"),
                ],
            }),
        ));

        // Standalone Telegram project turn without snapshot (old worker -> tracking unavailable).
        insert_task_with_agents(
            &state,
            "t-tg-old",
            "w-old",
            2,
            TaskOwner::Admin(0),
            Some("proj-tg"),
        );
        // Standalone admin run without project.
        insert_task_with_agents(&state, "t-admin", "w-2", 3, TaskOwner::Admin(7), None);
        assert!(state.record_agents_snapshot(
            "w-2",
            3,
            json!(AgentsSnapshot {
                task_id: "t-admin".into(),
                nodes: vec![mk_node("manager", None, "manager")],
            }),
        ));

        let tree = state.live_agents_tree();
        assert!(tree.has_active_agents());
        let main_node = tree.main.expect("main node present");
        assert_eq!(main_node.role, "main");
        assert_eq!(main_node.backend, "claude");
        assert!(main_node.busy);
        assert_eq!(main_node.handoffs.len(), 1);
        assert_eq!(main_node.handoffs[0].id, "h-active");
        assert_eq!(main_node.handoffs[0].state, HandoffState::Running);

        let htask = main_node.handoffs[0].task.as_ref().expect("mapped task");
        assert_eq!(htask.task_id, "t-handoff");
        assert_eq!(htask.tracking, AgentTrackingState::Live);
        assert_eq!(htask.nodes.len(), 1);
        assert_eq!(htask.nodes[0].id, "manager");
        assert_eq!(htask.nodes[0].children.len(), 1);
        assert_eq!(htask.nodes[0].children[0].id, "sub-1");

        // Standalone tasks exclude t-handoff and include both t-tg-old and t-admin.
        assert_eq!(tree.tasks.len(), 2);
        let admin_t = tree.tasks.iter().find(|t| t.task_id == "t-admin").unwrap();
        assert_eq!(admin_t.project_id, None);
        assert_eq!(admin_t.tracking, AgentTrackingState::Live);
        assert_eq!(admin_t.nodes.len(), 1);

        let tg_t = tree.tasks.iter().find(|t| t.task_id == "t-tg-old").unwrap();
        assert_eq!(tg_t.project_id.as_deref(), Some("proj-tg"));
        assert_eq!(tg_t.tracking, AgentTrackingState::Unavailable);
        assert!(tg_t.nodes.is_empty());
    }
}
