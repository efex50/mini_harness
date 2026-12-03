//! Process-wide token usage / prompt-cache telemetry (C1).
//!
//! Every ACP session records its turns here, split into top-level sessions and subagents, so the
//! REPL `/stats` command and the admin `GET /api/stats` endpoint report the same numbers.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};

use crate::acp::types::{TokenUsage, fmt_tokens};

/// Finished subagent entries kept for per-session reporting; totals are never dropped.
const MAX_ENTRIES: usize = 256;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UsageKind {
    #[default]
    Session,
    Subagent,
}

#[derive(Debug, Clone, Default)]
pub struct UsageEntry {
    pub kind: UsageKind,
    pub backend: String,
    pub model: String,
    pub role: String,
    /// Prompt turns sent to this session (whether or not the agent reported usage).
    pub turns: u64,
    pub total: TokenUsage,
    order: u64,
}

#[derive(Debug, Default)]
struct Inner {
    entries: BTreeMap<String, UsageEntry>,
    session_total: TokenUsage,
    subagent_total: TokenUsage,
    fork_fallbacks: u64,
    forks: u64,
    next_order: u64,
    /// Finished subagent trees by root task id: `(rolled-up usage, task count)` (C13).
    task_trees: BTreeMap<u64, (TokenUsage, usize)>,
}

#[derive(Debug, Default)]
pub struct UsageTracker {
    inner: Mutex<Inner>,
}

fn usage_json(u: &TokenUsage) -> Value {
    json!({
        "input": u.input,
        "output": u.output,
        "cache_read": u.cached_read,
        "cache_write": u.cached_write,
        "cache_hit_pct": u.cache_hit_pct(),
    })
}

/// `in 1.2k · cache read 3.4k · cache write 0 · out 200 · cache hit 74%`.
pub fn format_usage_line(u: &TokenUsage) -> String {
    let hit = u
        .cache_hit_pct()
        .map_or_else(|| "n/a".to_string(), |p| format!("{p:.0}%"));
    format!(
        "in {} · cache read {} · cache write {} · out {} · cache hit {hit}",
        fmt_tokens(u.input),
        fmt_tokens(u.cached_read),
        fmt_tokens(u.cached_write),
        fmt_tokens(u.output),
    )
}

impl UsageTracker {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records one prompt turn of `session_id`; `usage` is `None` when the agent reported none.
    pub fn record_turn(
        &self,
        session_id: &str,
        kind: UsageKind,
        backend: &str,
        model: &str,
        usage: Option<TokenUsage>,
    ) {
        let mut inner = self.lock();
        let order = inner.next_order;
        inner.next_order += 1;
        if let Some(u) = &usage {
            match kind {
                UsageKind::Session => inner.session_total.add(u),
                UsageKind::Subagent => inner.subagent_total.add(u),
            }
        }
        let entry = inner.entries.entry(session_id.to_string()).or_default();
        entry.kind = kind;
        entry.backend = backend.to_string();
        entry.model = model.to_string();
        entry.turns += 1;
        entry.order = order;
        if let Some(u) = &usage {
            entry.total.add(u);
        }
        while inner.entries.len() > MAX_ENTRIES {
            let Some(oldest) = inner
                .entries
                .iter()
                .min_by_key(|(_, e)| e.order)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            inner.entries.remove(&oldest);
        }
    }

    /// Rolled-up usage of one subagent tree. Its turns are already counted per session, so
    /// the totals are left alone.
    pub fn record_task_tree(&self, root: u64, total: TokenUsage, tasks: usize) {
        let mut inner = self.lock();
        inner.task_trees.insert(root, (total, tasks));
        while inner.task_trees.len() > MAX_ENTRIES {
            inner.task_trees.pop_first();
        }
    }

    pub fn task_tree(&self, root: u64) -> Option<(TokenUsage, usize)> {
        self.lock().task_trees.get(&root).copied()
    }

    pub fn set_role(&self, session_id: &str, role: &str) {
        if let Some(e) = self.lock().entries.get_mut(session_id) {
            e.role = role.to_string();
        }
    }

    pub fn record_fork(&self, ok: bool) {
        let mut inner = self.lock();
        if ok {
            inner.forks += 1;
        } else {
            inner.fork_fallbacks += 1;
        }
    }

    pub fn fork_fallbacks(&self) -> u64 {
        self.lock().fork_fallbacks
    }

    pub fn entry(&self, session_id: &str) -> Option<UsageEntry> {
        self.lock().entries.get(session_id).cloned()
    }

    /// JSON document served by `GET /api/stats` (pool occupancy is added by the caller).
    pub fn to_json(&self) -> Value {
        let inner = self.lock();
        let mut total = inner.session_total;
        total.add(&inner.subagent_total);
        let list = |kind: UsageKind| -> Vec<Value> {
            inner
                .entries
                .iter()
                .filter(|(_, e)| e.kind == kind)
                .map(|(id, e)| {
                    let mut v = usage_json(&e.total);
                    v["session_id"] = json!(id);
                    v["backend"] = json!(e.backend);
                    v["model"] = json!(e.model);
                    v["role"] = json!(e.role);
                    v["turns"] = json!(e.turns);
                    v
                })
                .collect()
        };
        let trees: Vec<Value> = inner
            .task_trees
            .iter()
            .map(|(id, (u, tasks))| {
                let mut v = usage_json(u);
                v["task_id"] = json!(id);
                v["tasks"] = json!(tasks);
                v
            })
            .collect();
        json!({
            "task_trees": trees,
            "total": usage_json(&total),
            "session_total": usage_json(&inner.session_total),
            "subagent_total": usage_json(&inner.subagent_total),
            "sessions": list(UsageKind::Session),
            "subagents": list(UsageKind::Subagent),
            "forks": inner.forks,
            "fork_fallbacks": inner.fork_fallbacks,
        })
    }

    /// Lines appended to the REPL `/stats` output.
    pub fn report_lines(&self) -> Vec<String> {
        let inner = self.lock();
        let mut total = inner.session_total;
        total.add(&inner.subagent_total);
        let mut lines = vec![
            format!("sessions:  {}", format_usage_line(&inner.session_total)),
            format!("subagents: {}", format_usage_line(&inner.subagent_total)),
            format!("combined:  {}", format_usage_line(&total)),
        ];
        let mut subs: Vec<(&String, &UsageEntry)> = inner
            .entries
            .iter()
            .filter(|(_, e)| e.kind == UsageKind::Subagent)
            .collect();
        subs.sort_by_key(|(_, e)| e.order);
        for (id, e) in subs.iter().rev().take(10) {
            let role = if e.role.is_empty() { "custom" } else { &e.role };
            lines.push(format!(
                "  {id} {role}/{}:{} turns={} {}",
                e.backend,
                e.model,
                e.turns,
                format_usage_line(&e.total)
            ));
        }
        for (id, (u, tasks)) in inner.task_trees.iter().rev().take(5) {
            if *tasks > 1 {
                lines.push(format!(
                    "  tree #{id}: {tasks} tasks, {}",
                    format_usage_line(u)
                ));
            }
        }
        if inner.forks + inner.fork_fallbacks > 0 {
            lines.push(format!(
                "session forks: {} · fork_fallback: {}",
                inner.forks, inner.fork_fallbacks
            ));
        }
        lines
    }
}

static TRACKER: OnceLock<UsageTracker> = OnceLock::new();

pub fn tracker() -> &'static UsageTracker {
    TRACKER.get_or_init(UsageTracker::default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_splits_sessions_and_subagents_and_counts_turns() {
        let t = UsageTracker::default();
        let u = TokenUsage {
            input: 10,
            output: 5,
            cached_read: 90,
            ..Default::default()
        };
        t.record_turn("main", UsageKind::Session, "claude", "opus", Some(u));
        t.record_turn("w1", UsageKind::Subagent, "agy", "m", Some(u));
        t.record_turn("w1", UsageKind::Subagent, "agy", "m", None);
        t.set_role("w1", "coder");
        assert_eq!(t.entry("w1").unwrap().turns, 2);

        let j = t.to_json();
        assert_eq!(j["total"]["cache_read"], 180);
        assert_eq!(j["subagent_total"]["cache_hit_pct"], 90.0);
        assert_eq!(j["subagents"][0]["role"], "coder");
        assert_eq!(j["subagents"][0]["turns"], 2);
        assert!(t.report_lines().iter().any(|l| l.contains("turns=2")));
    }
}
