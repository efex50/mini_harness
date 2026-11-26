//! Subagent infrastructure for cache/cost friendliness:
//!
//! * [`Pool`] keeps finished subagent ACP sessions alive for a short idle TTL so that a
//!   `resume_session` follow-up can reuse the live process instead of respawning and replaying
//!   history (TODO C6).
//! * [`StaggerGate`] delays additional background subagents that share backend/model/cwd until
//!   the first one has produced output, so the provider prompt cache is warm (TODO C7).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use crate::acp::AcpSession;
use crate::acp::callbacks::HarnessEvent;

/// Maximum number of idle sessions kept in the pool.
pub const POOL_MAX_IDLE: usize = 4;
/// How long a follower waits for the leader's first output chunk.
pub const STAGGER_TIMEOUT: Duration = Duration::from_secs(20);
/// A gate older than this no longer describes a warm cache and is replaced.
pub const STAGGER_GATE_FRESH: Duration = Duration::from_secs(300);

pub trait Closeable {
    fn close(self) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

struct Entry<T> {
    id: u64,
    key: String,
    value: T,
    since: Instant,
}

struct PoolInner<T> {
    entries: Mutex<Vec<Entry<T>>>,
    next_id: AtomicU64,
    max: usize,
}

pub struct Pool<T> {
    inner: Arc<PoolInner<T>>,
}

impl<T: Closeable + Send + 'static> Pool<T> {
    pub fn new(max: usize) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                entries: Mutex::new(Vec::new()),
                next_id: AtomicU64::new(1),
                max,
            }),
        }
    }

    pub fn len(&self) -> usize {
        self.inner.entries.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Stores `value` under `key`; evicted values (same key, over cap) are closed. A `ttl` of
    /// zero closes the value immediately. A reaper task closes it after `ttl` if still idle.
    pub async fn put(&self, key: String, value: T, ttl: Duration) {
        if ttl.is_zero() {
            value.close().await;
            return;
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut evicted: Vec<T> = Vec::new();
        {
            let mut entries = self.inner.entries.lock().unwrap();
            let mut i = 0;
            while i < entries.len() {
                if entries[i].key == key {
                    evicted.push(entries.remove(i).value);
                } else {
                    i += 1;
                }
            }
            entries.push(Entry {
                id,
                key,
                value,
                since: Instant::now(),
            });
            while entries.len() > self.inner.max {
                let oldest = entries
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, e)| e.since)
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                evicted.push(entries.remove(oldest).value);
            }
        }
        for v in evicted {
            v.close().await;
        }
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            let expired = {
                let mut entries = inner.entries.lock().unwrap();
                entries
                    .iter()
                    .position(|e| e.id == id)
                    .map(|pos| entries.remove(pos).value)
            };
            if let Some(v) = expired {
                v.close().await;
            }
        });
    }

    /// Removes and returns the idle value stored under `key`.
    pub fn take(&self, key: &str) -> Option<T> {
        let mut entries = self.inner.entries.lock().unwrap();
        let pos = entries.iter().position(|e| e.key == key)?;
        Some(entries.remove(pos).value)
    }

    /// Closes every idle value (harness shutdown).
    pub async fn shutdown_all(&self) {
        let all: Vec<T> = {
            let mut entries = self.inner.entries.lock().unwrap();
            entries.drain(..).map(|e| e.value).collect()
        };
        for v in all {
            v.close().await;
        }
    }
}

/// A live subagent session plus its event channel, parked between turns.
pub struct PooledSession {
    pub session: AcpSession,
    pub events: mpsc::UnboundedReceiver<HarnessEvent>,
}

impl Closeable for PooledSession {
    fn close(mut self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            self.session.shutdown().await;
        })
    }
}

static SESSION_POOL: OnceLock<Pool<PooledSession>> = OnceLock::new();

pub fn session_pool() -> &'static Pool<PooledSession> {
    SESSION_POOL.get_or_init(|| Pool::new(POOL_MAX_IDLE))
}

/// Closes all pooled subagent processes. Call once on harness exit.
pub async fn shutdown_session_pool() {
    if let Some(pool) = SESSION_POOL.get() {
        pool.shutdown_all().await;
    }
}

/// Everything that makes a live session unsuitable for another run must be part of the key.
#[allow(clippy::too_many_arguments)]
pub fn pool_key(
    backend: &str,
    model: Option<&str>,
    reasoning: Option<&str>,
    cwd: &std::path::Path,
    permission: &str,
    allow_agent_tools: bool,
    advisor: &str,
    session_id: &str,
) -> String {
    format!(
        "{backend}|{}|{}|{}|{permission}|{allow_agent_tools}|{advisor}|{session_id}",
        model.unwrap_or(""),
        reasoning.unwrap_or(""),
        cwd.display()
    )
}

// ---------------------------------------------------------------- stagger

/// Signals "the first agent output chunk of the leader arrived" (or the leader finished).
pub struct StaggerGate {
    created: Instant,
    tx: watch::Sender<bool>,
}

impl StaggerGate {
    fn new() -> Arc<Self> {
        let (tx, _rx) = watch::channel(false);
        Arc::new(Self {
            created: Instant::now(),
            tx,
        })
    }

    pub fn signal(&self) {
        self.tx.send_replace(true);
    }

    pub fn is_signaled(&self) -> bool {
        *self.tx.borrow()
    }

    /// Waits until signaled or `timeout` elapses. Returns true if signaled.
    pub async fn wait(&self, timeout: Duration) -> bool {
        let mut rx = self.tx.subscribe();
        tokio::time::timeout(timeout, rx.wait_for(|v| *v))
            .await
            .is_ok_and(|r| r.is_ok())
    }
}

/// Signals the gate when dropped, so followers are released even if the leader fails or is aborted.
pub struct GateGuard(pub Arc<StaggerGate>);

impl Drop for GateGuard {
    fn drop(&mut self) {
        self.0.signal();
    }
}

pub enum StaggerRole {
    /// First launch for this key: signal the gate on first output.
    Leader(Arc<StaggerGate>),
    /// A leader is still warming the cache: wait on its gate before launching.
    Follower(Arc<StaggerGate>),
    /// Cache already warm (or gate stale and replaced by a signaled one): launch immediately.
    Immediate,
}

#[derive(Default)]
pub struct StaggerRegistry {
    gates: Mutex<HashMap<String, Arc<StaggerGate>>>,
}

impl StaggerRegistry {
    pub fn register(&self, key: &str) -> StaggerRole {
        let mut gates = self.gates.lock().unwrap();
        if let Some(g) = gates.get(key)
            && g.created.elapsed() < STAGGER_GATE_FRESH
        {
            return if g.is_signaled() {
                StaggerRole::Immediate
            } else {
                StaggerRole::Follower(Arc::clone(g))
            };
        }
        let gate = StaggerGate::new();
        gates.insert(key.to_string(), Arc::clone(&gate));
        StaggerRole::Leader(gate)
    }
}

static STAGGER: OnceLock<StaggerRegistry> = OnceLock::new();

pub fn stagger_registry() -> &'static StaggerRegistry {
    STAGGER.get_or_init(StaggerRegistry::default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Dummy(Arc<AtomicUsize>);
    impl Closeable for Dummy {
        fn close(self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::SeqCst);
            })
        }
    }

    #[tokio::test]
    async fn pool_take_returns_and_removes() {
        let closed = Arc::new(AtomicUsize::new(0));
        let pool = Pool::new(4);
        pool.put("a".into(), Dummy(closed.clone()), Duration::from_secs(60))
            .await;
        assert_eq!(pool.len(), 1);
        assert!(pool.take("missing").is_none());
        assert!(pool.take("a").is_some());
        assert!(pool.is_empty());
        assert_eq!(closed.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn pool_evicts_oldest_over_cap_and_same_key() {
        let closed = Arc::new(AtomicUsize::new(0));
        let pool = Pool::new(2);
        for k in ["a", "b", "c"] {
            pool.put(k.into(), Dummy(closed.clone()), Duration::from_secs(60))
                .await;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(pool.len(), 2);
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert!(pool.take("a").is_none(), "oldest evicted");
        pool.put("b".into(), Dummy(closed.clone()), Duration::from_secs(60))
            .await;
        assert_eq!(
            closed.load(Ordering::SeqCst),
            2,
            "same-key replacement closes old"
        );
        pool.shutdown_all().await;
        assert!(pool.is_empty());
        assert_eq!(closed.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn pool_ttl_zero_closes_immediately_and_ttl_reaps() {
        let closed = Arc::new(AtomicUsize::new(0));
        let pool = Pool::new(4);
        pool.put("z".into(), Dummy(closed.clone()), Duration::ZERO)
            .await;
        assert!(pool.is_empty());
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        pool.put("r".into(), Dummy(closed.clone()), Duration::from_millis(30))
            .await;
        assert_eq!(pool.len(), 1);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(pool.is_empty());
        assert_eq!(closed.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn stagger_follower_released_on_signal_and_timeout() {
        let reg = StaggerRegistry::default();
        let StaggerRole::Leader(gate) = reg.register("k") else {
            panic!("first is leader")
        };
        let StaggerRole::Follower(fg) = reg.register("k") else {
            panic!("second is follower")
        };
        assert!(
            !fg.wait(Duration::from_millis(30)).await,
            "times out unsignaled"
        );
        let g2 = Arc::clone(&gate);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            g2.signal();
        });
        assert!(fg.wait(Duration::from_secs(5)).await);
        assert!(matches!(reg.register("k"), StaggerRole::Immediate));
        assert!(matches!(reg.register("other"), StaggerRole::Leader(_)));
    }

    #[tokio::test]
    async fn gate_guard_signals_on_drop() {
        let reg = StaggerRegistry::default();
        let StaggerRole::Leader(gate) = reg.register("k") else {
            panic!()
        };
        drop(GateGuard(Arc::clone(&gate)));
        assert!(gate.is_signaled());
    }
}
