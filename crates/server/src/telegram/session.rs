//! Isolated Telegram `AdminAgent` session pool (`max_sessions = 2`, 15 min idle TTL).
//!
//! Security guarantees:
//! - Every pooled session is constructed via [`AdminAgent::new_for_telegram`], which disables
//!   token creation/rotation, disables auto-approve setting mutation, and fails closed on
//!   `emit_secret`.
//! - Sessions ONLY subscribe to redacted `events_tx` (NEVER `admin_events_tx`).
//! - Busy chats receive an explicit [`SessionPoolError::Busy`] instead of hidden unbounded queueing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::admin::agent::{AdminAgent, AdminAgentConfig};
use crate::fleet::AdminCore;

pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(15 * 60);

/// Unique session key per chat (and optional forum topic thread).
pub type ChatKey = (i64, Option<i64>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPoolError {
    /// This chat already has an active turn running.
    ChatBusy,
    /// Pool is at `max_sessions` and every session is currently busy.
    PoolFullBusy,
}

impl std::fmt::Display for SessionPoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionPoolError::ChatBusy => {
                write!(f, "This chat already has an active agent turn running.")
            }
            SessionPoolError::PoolFullBusy => {
                write!(
                    f,
                    "All Telegram agent sessions are currently busy; please wait or cancel an active turn."
                )
            }
        }
    }
}

struct PooledSession {
    agent: Arc<AdminAgent>,
    last_used: Instant,
}

pub struct SessionPool {
    core: AdminCore,
    base_cfg: AdminAgentConfig,
    max_sessions: AtomicUsize,
    idle_ttl: Duration,
    sessions: Mutex<HashMap<ChatKey, PooledSession>>,
}

impl SessionPool {
    pub fn new(core: AdminCore, base_cfg: AdminAgentConfig, max_sessions: usize) -> Self {
        Self {
            core,
            base_cfg,
            max_sessions: AtomicUsize::new(max_sessions.max(1)),
            idle_ttl: DEFAULT_IDLE_TTL,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_max_sessions(&self, max_sessions: usize) {
        self.max_sessions
            .store(max_sessions.max(1), Ordering::SeqCst);
    }

    pub fn max_sessions(&self) -> usize {
        self.max_sessions.load(Ordering::SeqCst)
    }

    pub fn active_count(&self) -> usize {
        self.sessions
            .lock()
            .expect("session pool lock poisoned")
            .len()
    }

    /// Returns the existing session for `key` or allocates a new Telegram-safe `AdminAgent`.
    /// Evicts idle sessions older than `idle_ttl` (or LRU idle session when full).
    pub async fn acquire_for_turn(
        &self,
        key: ChatKey,
    ) -> Result<Arc<AdminAgent>, SessionPoolError> {
        let now = Instant::now();
        let (result, evicted) = {
            let mut map = self.sessions.lock().expect("session pool lock poisoned");
            let mut evicted: Vec<Arc<AdminAgent>> = Vec::new();

            // 1. Evict idle sessions older than idle_ttl.
            let expired_keys: Vec<ChatKey> = map
                .iter()
                .filter_map(|(k, entry)| {
                    if !entry.agent.status().busy
                        && now.saturating_duration_since(entry.last_used) >= self.idle_ttl
                    {
                        Some(*k)
                    } else {
                        None
                    }
                })
                .collect();
            for k in expired_keys {
                if let Some(entry) = map.remove(&k) {
                    evicted.push(entry.agent);
                }
            }

            // 2. Reuse existing session for this chat if present.
            if let Some(entry) = map.get_mut(&key) {
                if entry.agent.status().busy {
                    (Err(SessionPoolError::ChatBusy), evicted)
                } else {
                    entry.last_used = now;
                    (Ok(Arc::clone(&entry.agent)), evicted)
                }
            } else {
                // 3. Enforce max_sessions by evicting least-recently-used idle session if needed.
                let limit = self.max_sessions.load(Ordering::SeqCst).max(1);
                while map.len() >= limit {
                    let lru_idle = map
                        .iter()
                        .filter(|(_, e)| !e.agent.status().busy)
                        .min_by_key(|(_, e)| e.last_used)
                        .map(|(k, _)| *k);
                    if let Some(evict_key) = lru_idle {
                        if let Some(entry) = map.remove(&evict_key) {
                            evicted.push(entry.agent);
                        }
                    } else {
                        break;
                    }
                }
                if map.len() >= limit {
                    (Err(SessionPoolError::PoolFullBusy), evicted)
                } else {
                    let agent =
                        AdminAgent::new_for_telegram(self.core.clone(), self.base_cfg.clone());
                    map.insert(
                        key,
                        PooledSession {
                            agent: Arc::clone(&agent),
                            last_used: now,
                        },
                    );
                    (Ok(agent), evicted)
                }
            }
        };

        for old in evicted {
            let _ = old.reset().await;
        }
        result
    }

    /// Returns the existing pooled `AdminAgent` for `key`, if any.
    pub fn get(&self, key: ChatKey) -> Option<Arc<AdminAgent>> {
        self.sessions
            .lock()
            .expect("session pool lock poisoned")
            .get(&key)
            .map(|e| Arc::clone(&e.agent))
    }

    /// Enqueues a `Queued` or `Steer` message into the inbox of a busy chat session.
    pub fn enqueue_for_busy_chat(
        &self,
        key: ChatKey,
        from: &str,
        kind: harness_core::inbox::InboxKind,
        text: &str,
    ) -> Result<(u64, usize), String> {
        let agent = self
            .get(key)
            .ok_or_else(|| "no active session for this chat".to_string())?;
        if !agent.status().busy {
            return Err("session is not busy".to_string());
        }
        let inbox = agent.inbox();
        let msg = inbox.push(from, kind, text).map_err(|e| e.to_string())?;
        Ok((msg.id, inbox.len()))
    }

    /// Promotes all `Queued` messages in the chat session's inbox to `Steer`, returning them
    /// in FIFO order. Returns an empty `Vec` when no session exists or nothing is queued.
    pub fn promote_queued_for_chat(&self, key: ChatKey) -> Vec<harness_core::inbox::InboxMessage> {
        let Some(agent) = self.get(key) else {
            return Vec::new();
        };
        agent.inbox().promote_queued_where(|_| true)
    }

    /// Cancels an active turn for `key`, returning `true` if a session existed.
    pub async fn cancel(&self, key: ChatKey) -> bool {
        let agent = {
            let map = self.sessions.lock().expect("session pool lock poisoned");
            map.get(&key).map(|e| Arc::clone(&e.agent))
        };
        if let Some(agent) = agent {
            let _ = agent.cancel().await;
            true
        } else {
            false
        }
    }

    /// Returns all currently pooled `AdminAgent` instances.
    pub fn agents(&self) -> Vec<Arc<AdminAgent>> {
        self.sessions
            .lock()
            .expect("session pool lock poisoned")
            .values()
            .map(|e| Arc::clone(&e.agent))
            .collect()
    }

    /// Shuts down and clears all pooled sessions.
    pub async fn shutdown(&self) {
        let drained: Vec<Arc<AdminAgent>> = {
            let mut map = self.sessions.lock().expect("session pool lock poisoned");
            map.drain().map(|(_, e)| e.agent).collect()
        };
        for agent in drained {
            let _ = agent.reset().await;
        }
    }
}
