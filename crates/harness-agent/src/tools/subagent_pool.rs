//! Subagent infrastructure for cache/cost friendliness:
//!
//! * [`ProcPool`] keeps ACP processes warm across tasks and shares each between several
//!   sessions, so a new task only needs `session/new` (TODO C11/C12).
//! * [`Pool`] keeps finished subagent ACP sessions alive for a short idle TTL so that a
//!   `resume_session` follow-up can reuse the live process instead of respawning and replaying
//!   history (TODO C6).
//! * [`StaggerGate`] delays additional background subagents that share backend/model/cwd until
//!   the first one has produced output, so the provider prompt cache is warm (TODO C7).

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use crate::acp::AcpSession;
use crate::acp::callbacks::HarnessEvent;
use crate::acp::process::AcpProcess;

/// Maximum number of idle sessions kept in the pool.
pub const POOL_MAX_IDLE: usize = 4;
/// How long a follower waits for the leader's first output chunk.
pub const STAGGER_TIMEOUT: Duration = Duration::from_secs(20);
/// A gate older than this no longer describes a warm cache and is replaced.
pub const STAGGER_GATE_FRESH: Duration = Duration::from_secs(300);

pub type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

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
        harness_core::sync::lock_or_recover(&self.inner.entries, "subagent-pool").len()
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
            let mut entries =
                harness_core::sync::lock_or_recover(&self.inner.entries, "subagent-pool");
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
                let mut entries =
                    harness_core::sync::lock_or_recover(&inner.entries, "subagent-pool");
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
        let mut entries = harness_core::sync::lock_or_recover(&self.inner.entries, "subagent-pool");
        let pos = entries.iter().position(|e| e.key == key)?;
        Some(entries.remove(pos).value)
    }

    /// Closes every idle value (harness shutdown).
    pub async fn shutdown_all(&self) {
        let all: Vec<T> = {
            let mut entries =
                harness_core::sync::lock_or_recover(&self.inner.entries, "subagent-pool");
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
    super::subagent_broker::shutdown_root_broker();
    if let Some(pool) = SESSION_POOL.get() {
        pool.shutdown_all().await;
    }
    if let Some(pool) = PROCESS_POOL.get() {
        pool.shutdown_all().await;
    }
}

// ---------------------------------------------------------------- warm processes

/// A process the [`ProcPool`] can keep warm.
pub trait Warm: Send + Sync + 'static {
    fn is_alive(&self) -> bool;
    fn kill(self: Arc<Self>) -> BoxFuture;
}

/// Everything fixed at process level; the session id is deliberately not part of it.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct PoolKey {
    pub backend: String,
    pub model: String,
    pub reasoning: Option<String>,
    /// Canonicalized working directory.
    pub cwd: PathBuf,
    pub permission: String,
    /// Pinned account; warm processes never cross accounts.
    pub account: Option<String>,
    /// Command line, extra env, tool policy.
    pub cfg_hash: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct PoolLimits {
    /// Concurrent sessions per process.
    pub session_cap: usize,
    /// Warm processes kept by the pool.
    pub max_pool: usize,
    /// Recycle a process after it served this many sessions.
    pub max_served: u32,
    /// Kill a process idle for this long.
    pub idle_ttl: Duration,
}

struct ProcEntry<P> {
    id: u64,
    key: PoolKey,
    proc: Arc<P>,
    limits: PoolLimits,
    active: usize,
    parked: usize,
    served: u32,
    last_idle: Instant,
    draining: bool,
}

impl<P: Warm> ProcEntry<P> {
    fn unused(&self) -> bool {
        self.active == 0 && self.parked == 0
    }

    fn expired(&self) -> bool {
        self.unused()
            && (self.draining
                || !self.proc.is_alive()
                || self.last_idle.elapsed() >= self.limits.idle_ttl)
    }
}

struct ProcInner<P> {
    entries: Mutex<Vec<ProcEntry<P>>>,
    key_locks: Mutex<HashMap<PoolKey, Arc<tokio::sync::Mutex<()>>>>,
    next_id: AtomicU64,
}

impl<P: Warm> ProcInner<P> {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<ProcEntry<P>>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn take_expired(&self, entries: &mut Vec<ProcEntry<P>>) -> Vec<Arc<P>> {
        let mut dead = Vec::new();
        let mut i = 0;
        while i < entries.len() {
            if entries[i].expired() {
                dead.push(entries.remove(i).proc);
            } else {
                i += 1;
            }
        }
        dead
    }
}

fn kill_detached<P: Warm>(procs: Vec<Arc<P>>) {
    // Without a runtime, dropping the last handle kills the child (`kill_on_drop`).
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        for p in procs {
            rt.spawn(p.kill());
        }
    }
}

/// Occupancy of one warm process (no paths: this is served by the admin API).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ProcOccupancy {
    pub backend: String,
    pub model: String,
    pub active_sessions: usize,
    pub parked_sessions: usize,
    pub session_cap: usize,
    pub sessions_served: u32,
    pub draining: bool,
}

pub struct ProcPool<P> {
    inner: Arc<ProcInner<P>>,
}

impl<P: Warm> Default for ProcPool<P> {
    fn default() -> Self {
        Self {
            inner: Arc::new(ProcInner {
                entries: Mutex::new(Vec::new()),
                key_locks: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(1),
            }),
        }
    }
}

impl<P: Warm> ProcPool<P> {
    /// Lock held while spawning for `key`, so parallel launches share the new process.
    pub fn key_lock(&self, key: &PoolKey) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .inner
            .key_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(locks.entry(key.clone()).or_default())
    }

    /// Leases a session slot on a warm process: the fullest one with a free slot, so that the
    /// others can go idle and be reaped.
    pub fn acquire(&self, key: &PoolKey) -> Option<Lease<P>> {
        let mut entries = self.inner.lock();
        let dead = self.inner.take_expired(&mut entries);
        let lease = entries
            .iter_mut()
            .filter(|e| {
                e.key == *key && !e.draining && e.active < e.limits.session_cap && e.proc.is_alive()
            })
            .max_by_key(|e| (e.active, std::cmp::Reverse(e.id)))
            .map(|e| {
                e.active += 1;
                e.served += 1;
                e.draining |= e.served >= e.limits.max_served;
                Lease {
                    pool: Arc::clone(&self.inner),
                    id: e.id,
                    proc: Arc::clone(&e.proc),
                    released: false,
                }
            });
        drop(entries);
        kill_detached(dead);
        lease
    }

    /// Adds a freshly spawned process and leases its first slot. When the pool is full of busy
    /// processes the new one is not kept after use.
    pub fn insert(&self, key: PoolKey, proc: Arc<P>, limits: PoolLimits) -> Lease<P> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut entries = self.inner.lock();
        let mut dead = self.inner.take_expired(&mut entries);
        while entries.len() >= limits.max_pool {
            let Some(oldest) = entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.unused())
                .min_by_key(|(_, e)| e.last_idle)
                .map(|(i, _)| i)
            else {
                break;
            };
            dead.push(entries.remove(oldest).proc);
        }
        let draining =
            entries.len() >= limits.max_pool || limits.idle_ttl.is_zero() || limits.max_served <= 1;
        entries.push(ProcEntry {
            id,
            key,
            proc: Arc::clone(&proc),
            limits,
            active: 1,
            parked: 0,
            served: 1,
            last_idle: Instant::now(),
            draining,
        });
        drop(entries);
        kill_detached(dead);
        Lease {
            pool: Arc::clone(&self.inner),
            id,
            proc,
            released: false,
        }
    }

    /// Kills idle-expired and dead processes.
    pub fn reap(&self) {
        let dead = self.inner.take_expired(&mut self.inner.lock());
        kill_detached(dead);
    }

    pub fn len(&self) -> usize {
        self.inner.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn occupancy(&self) -> Vec<ProcOccupancy> {
        self.inner
            .lock()
            .iter()
            .map(|e| ProcOccupancy {
                backend: e.key.backend.clone(),
                model: e.key.model.clone(),
                active_sessions: e.active,
                parked_sessions: e.parked,
                session_cap: e.limits.session_cap,
                sessions_served: e.served,
                draining: e.draining,
            })
            .collect()
    }

    pub async fn shutdown_all(&self) {
        let all: Vec<Arc<P>> = self.inner.lock().drain(..).map(|e| e.proc).collect();
        for p in all {
            p.kill().await;
        }
    }
}

/// Updates an entry after a slot or parked ticket went away; returns a process to kill.
fn settle<P: Warm>(
    pool: &Arc<ProcInner<P>>,
    id: u64,
    update: impl FnOnce(&mut ProcEntry<P>),
) -> Option<Arc<P>> {
    let mut entries = pool.lock();
    let pos = entries.iter().position(|e| e.id == id)?;
    let entry = &mut entries[pos];
    update(entry);
    if !entry.unused() {
        return None;
    }
    entry.last_idle = Instant::now();
    if entry.draining || !entry.proc.is_alive() {
        return Some(entries.remove(pos).proc);
    }
    let ttl = entry.limits.idle_ttl;
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let weak = Arc::downgrade(pool);
        rt.spawn(async move {
            tokio::time::sleep(ttl).await;
            if let Some(inner) = weak.upgrade() {
                ProcPool { inner }.reap();
            }
        });
    }
    None
}

/// One session slot on a warm process; dropping it frees the slot and keeps the process warm.
pub struct Lease<P: Warm> {
    pool: Arc<ProcInner<P>>,
    id: u64,
    proc: Arc<P>,
    released: bool,
}

impl<P: Warm> Lease<P> {
    pub fn proc(&self) -> &Arc<P> {
        &self.proc
    }

    /// Takes no further sessions and kills the process once the last one is gone.
    pub fn discard(&self) {
        if let Some(e) = self.pool.lock().iter_mut().find(|e| e.id == self.id) {
            e.draining = true;
        }
    }

    /// Frees the slot but keeps the process alive for a later resume of this session.
    pub fn park(mut self) -> Parked<P> {
        self.released = true;
        if let Some(e) = self.pool.lock().iter_mut().find(|e| e.id == self.id) {
            e.active = e.active.saturating_sub(1);
            e.parked += 1;
        }
        Parked {
            pool: Arc::clone(&self.pool),
            id: self.id,
            proc: Arc::clone(&self.proc),
            released: false,
        }
    }

    /// Releases the slot and waits for the process to die if it is not to be reused.
    pub async fn release(mut self) {
        if let Some(proc) = self.free_slot() {
            proc.kill().await;
        }
    }

    fn free_slot(&mut self) -> Option<Arc<P>> {
        if std::mem::replace(&mut self.released, true) {
            return None;
        }
        settle(&self.pool, self.id, |e| {
            e.active = e.active.saturating_sub(1)
        })
    }
}

impl<P: Warm> Drop for Lease<P> {
    fn drop(&mut self) {
        if let Some(proc) = self.free_slot() {
            kill_detached(vec![proc]);
        }
    }
}

/// A parked session's claim on its process (holds no slot).
pub struct Parked<P: Warm> {
    pool: Arc<ProcInner<P>>,
    id: u64,
    proc: Arc<P>,
    released: bool,
}

impl<P: Warm> Parked<P> {
    /// Re-takes a slot; `None` when the process is gone or already at its session cap.
    pub fn unpark(mut self) -> Option<Lease<P>> {
        let mut entries = self.pool.lock();
        let entry = entries.iter_mut().find(|e| e.id == self.id)?;
        if entry.active >= entry.limits.session_cap || !entry.proc.is_alive() {
            return None;
        }
        entry.parked = entry.parked.saturating_sub(1);
        entry.active += 1;
        drop(entries);
        self.released = true;
        Some(Lease {
            pool: Arc::clone(&self.pool),
            id: self.id,
            proc: Arc::clone(&self.proc),
            released: false,
        })
    }
}

impl<P: Warm> Drop for Parked<P> {
    fn drop(&mut self) {
        if !self.released
            && let Some(proc) = settle(&self.pool, self.id, |e| {
                e.parked = e.parked.saturating_sub(1)
            })
        {
            kill_detached(vec![proc]);
        }
    }
}

static PROCESS_POOL: OnceLock<ProcPool<AcpProcess>> = OnceLock::new();

pub fn process_pool() -> &'static ProcPool<AcpProcess> {
    PROCESS_POOL.get_or_init(ProcPool::default)
}

/// Warm-process and parked-session occupancy for `/stats` and the admin API.
pub fn occupancy_json() -> serde_json::Value {
    let processes = PROCESS_POOL
        .get()
        .map(ProcPool::occupancy)
        .unwrap_or_default();
    serde_json::json!({
        "processes": processes.len(),
        "active_sessions": processes.iter().map(|p| p.active_sessions).sum::<usize>(),
        "parked_sessions": SESSION_POOL.get().map_or(0, Pool::len),
        "entries": processes,
    })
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
    allowed_tools: Option<&[String]>,
    advisor: &str,
    session_id: &str,
) -> String {
    let tools_part = match allowed_tools {
        None => "*".to_string(),
        Some(list) => {
            let normalized: Vec<String> = list
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            super::HARNESS_TOOL_NAMES
                .iter()
                .copied()
                .filter(|name| normalized.iter().any(|n| n == name))
                .collect::<Vec<_>>()
                .join(",")
        }
    };
    format!(
        "{backend}|{}|{}|{}|{permission}|{allow_agent_tools}|{tools_part}|{advisor}|{session_id}",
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
        let mut gates = harness_core::sync::lock_or_recover(&self.gates, "subagent-stagger");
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

    #[derive(Default)]
    struct FakeProc {
        dead: std::sync::atomic::AtomicBool,
        killed: AtomicUsize,
    }

    impl Warm for FakeProc {
        fn is_alive(&self) -> bool {
            !self.dead.load(Ordering::SeqCst)
        }
        fn kill(self: Arc<Self>) -> BoxFuture {
            Box::pin(async move {
                self.killed.fetch_add(1, Ordering::SeqCst);
                self.dead.store(true, Ordering::SeqCst);
            })
        }
    }

    fn key(model: &str) -> PoolKey {
        PoolKey {
            backend: "claude".into(),
            model: model.into(),
            reasoning: None,
            cwd: PathBuf::from("/w"),
            permission: "auto-read".into(),
            account: None,
            cfg_hash: 1,
        }
    }

    fn limits(session_cap: usize) -> PoolLimits {
        PoolLimits {
            session_cap,
            max_pool: 4,
            max_served: 100,
            idle_ttl: Duration::from_secs(60),
        }
    }

    #[tokio::test]
    async fn warm_process_is_reused_across_tasks() {
        let pool = ProcPool::default();
        assert!(pool.acquire(&key("a")).is_none());
        let proc = Arc::new(FakeProc::default());
        let first = pool.insert(key("a"), proc.clone(), limits(1));
        first.release().await;
        let second = pool.acquire(&key("a")).expect("warm process reused");
        assert!(Arc::ptr_eq(second.proc(), &proc));
        assert!(pool.acquire(&key("b")).is_none(), "other model, other key");
        assert_eq!(proc.killed.load(Ordering::SeqCst), 0);
        assert_eq!(pool.occupancy()[0].sessions_served, 2);
    }

    #[tokio::test]
    async fn session_slots_are_capped_per_process_and_drop_frees_them() {
        let pool = ProcPool::default();
        let proc = Arc::new(FakeProc::default());
        let a = pool.insert(key("a"), proc.clone(), limits(2));
        let b = pool.acquire(&key("a")).unwrap();
        assert!(pool.acquire(&key("a")).is_none(), "cap reached");
        assert_eq!(pool.occupancy()[0].active_sessions, 2);
        drop(b);
        assert_eq!(pool.occupancy()[0].active_sessions, 1);
        let c = pool.acquire(&key("a")).expect("slot freed by drop");
        drop((a, c));
        assert_eq!(pool.len(), 1, "idle process stays warm");
        assert_eq!(proc.killed.load(Ordering::SeqCst), 0);
        pool.shutdown_all().await;
        assert_eq!(proc.killed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn parked_session_holds_no_slot_and_unpark_respects_cap() {
        let pool = ProcPool::default();
        let proc = Arc::new(FakeProc::default());
        let parked = pool.insert(key("a"), proc.clone(), limits(1)).park();
        let busy = pool.acquire(&key("a")).expect("parked frees the slot");
        assert!(parked.unpark().is_none(), "cap taken: caller falls back");
        let parked = busy.park();
        let lease = parked.unpark().expect("slot free again");
        assert_eq!(pool.occupancy()[0].parked_sessions, 0);
        drop(lease);
    }

    #[tokio::test]
    async fn recycling_discard_death_and_idle_reaping() {
        let pool = ProcPool::default();
        // max_sessions_served: the process drains after its second session.
        let proc = Arc::new(FakeProc::default());
        let mut lim = limits(1);
        lim.max_served = 2;
        pool.insert(key("a"), proc.clone(), lim).release().await;
        pool.acquire(&key("a")).unwrap().release().await;
        assert_eq!(proc.killed.load(Ordering::SeqCst), 1);
        assert!(pool.is_empty());

        // discard (timeout / error) kills on last release.
        let bad = Arc::new(FakeProc::default());
        let lease = pool.insert(key("a"), bad.clone(), limits(1));
        lease.discard();
        lease.release().await;
        assert_eq!(bad.killed.load(Ordering::SeqCst), 1);

        // A crashed process is never handed out again.
        let crashed = Arc::new(FakeProc::default());
        drop(pool.insert(key("a"), crashed.clone(), limits(1)));
        crashed.dead.store(true, Ordering::SeqCst);
        assert!(pool.acquire(&key("a")).is_none());

        // Idle TTL.
        let idle = Arc::new(FakeProc::default());
        let mut lim = limits(1);
        lim.idle_ttl = Duration::from_millis(20);
        drop(pool.insert(key("a"), idle.clone(), lim));
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(pool.is_empty());
        assert_eq!(idle.killed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn max_pool_size_evicts_idle_processes_first() {
        let pool = ProcPool::default();
        let mut lim = limits(1);
        lim.max_pool = 1;
        let old = Arc::new(FakeProc::default());
        drop(pool.insert(key("a"), old.clone(), lim));
        let busy = Arc::new(FakeProc::default());
        let held = pool.insert(key("b"), busy.clone(), lim);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(old.killed.load(Ordering::SeqCst), 1);
        let extra = Arc::new(FakeProc::default());
        pool.insert(key("c"), extra.clone(), lim).release().await;
        assert_eq!(extra.killed.load(Ordering::SeqCst), 1, "overflow not kept");
        drop(held);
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

    #[test]
    fn pool_key_separates_toolsets_and_canonicalizes_order() {
        let cwd = std::path::Path::new("/w");
        let k_none = pool_key(
            "claude",
            None,
            None,
            cwd,
            "auto-read",
            false,
            None,
            "",
            "s1",
        );
        let k_empty = pool_key(
            "claude",
            None,
            None,
            cwd,
            "auto-read",
            false,
            Some(&[]),
            "",
            "s1",
        );
        let ro_a = vec!["read".to_string(), "ls".to_string()];
        let ro_b = vec!["ls".to_string(), "read".to_string()];
        let k_ro_a = pool_key(
            "claude",
            None,
            None,
            cwd,
            "auto-read",
            false,
            Some(&ro_a),
            "",
            "s1",
        );
        let k_ro_b = pool_key(
            "claude",
            None,
            None,
            cwd,
            "auto-read",
            false,
            Some(&ro_b),
            "",
            "s1",
        );
        assert_ne!(k_none, k_empty);
        assert_ne!(k_none, k_ro_a);
        assert_ne!(k_empty, k_ro_a);
        assert_eq!(k_ro_a, k_ro_b);
    }
}
