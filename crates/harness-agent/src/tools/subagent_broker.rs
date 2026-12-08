//! C13: one concurrency pool and one budget for a whole subagent tree.
//!
//! * [`Broker`] is the accounting core of the root harness: the [`Budget`], the execution
//!   permits and the task tree. Every subagent run in the root process is admitted through it.
//! * [`BrokerServer`] exposes it on a private Unix socket on Unix or a loopback TCP socket
//!   on non-Unix platforms (NDJSON JSON-RPC, `broker/run`, `broker/progress`) so that nested
//!   mini-harness processes spawn through the root's warm pool.
//! * [`BrokerClient`] is the nested side.
//!
//! Deadlock rule: a task waiting on a child holds no execution permit.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, bail};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use super::subagent::SubagentArgs;
use super::{GrantOrigin, SCOPE_GRANT_MAX_TTL_SECS, ScopeAccess, ScopeGrantSpec, WorkspaceGuard};
use crate::acp::TokenUsage;

pub const SOCK_ENV: &str = "MINI_HARNESS_BROKER_SOCK";
pub const TOKEN_ENV: &str = "MINI_HARNESS_BROKER_TOKEN";
pub const PARENT_TASK_ENV: &str = "MINI_HARNESS_PARENT_TASK";
pub const BROKER_DEPTH_ENV: &str = "MINI_HARNESS_DEPTH";
/// Tree-wide limits of the root harness; `0` means unlimited.
pub const MAX_TASKS_ENV: &str = "MINI_HARNESS_BROKER_MAX_TASKS";
pub const MAX_TOKENS_ENV: &str = "MINI_HARNESS_BROKER_MAX_TOKENS";
pub const MAX_CONCURRENT_ENV: &str = "MINI_HARNESS_BROKER_MAX_CONCURRENT";
/// Set for child processes when the root harness has a decider behind `broker/escalate`.
pub const ESCALATE_ENV: &str = "MINI_HARNESS_BROKER_ESCALATE";

/// Escalations of one task that may await a decision at the same time.
pub const MAX_PENDING_ESCALATIONS: usize = 2;
/// Escalations one task may raise over its lifetime.
pub const MAX_TOTAL_ESCALATIONS: usize = 10;
/// How long a parent agent has to answer an L1 request before it is forwarded to the root.
pub const L1_DECISION_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_REASON_BYTES: usize = 512;

const DEFAULT_MAX_CONCURRENT: usize = 8;
/// Finished task trees are pruned once the arena grows past this.
const MAX_NODES: usize = 512;

tokio::task_local! {
    /// Broker task whose session issued the tool call being executed.
    pub static CURRENT_TASK: Option<u64>;
}

pub fn current_task() -> Option<u64> {
    CURRENT_TASK.try_with(|t| *t).ok().flatten()
}

fn env_num<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name).ok()?.trim().parse().ok()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn total_tokens(u: &TokenUsage) -> u64 {
    u.input
        .saturating_add(u.output)
        .saturating_add(u.cached_read)
        .saturating_add(u.cached_write)
}

#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub max_depth: usize,
    pub max_tasks: u32,
    pub max_tokens: u64,
    pub max_concurrent: usize,
}

impl Budget {
    pub fn from_env() -> Self {
        Self {
            max_depth: env_num(super::subagent::MAX_DEPTH_ENV)
                .unwrap_or(super::subagent::DEFAULT_MAX_DEPTH),
            max_tasks: env_num(MAX_TASKS_ENV).unwrap_or(0),
            max_tokens: env_num(MAX_TOKENS_ENV).unwrap_or(0),
            max_concurrent: env_num(MAX_CONCURRENT_ENV).unwrap_or(DEFAULT_MAX_CONCURRENT),
        }
    }
}

struct Node {
    parent: Option<u64>,
    depth: usize,
    own: TokenUsage,
    /// Own usage plus everything below.
    subtree: TokenUsage,
    children: Vec<u64>,
    finished: bool,
    semaphore: Arc<Semaphore>,
    permit: Option<OwnedSemaphorePermit>,
    waiting_children: usize,
    cancel: watch::Sender<bool>,
    binding: Option<EscalationBinding>,
}

/// Read-only view of one task.
#[derive(Debug, Clone)]
pub struct TaskSnapshot {
    pub id: u64,
    pub parent: Option<u64>,
    pub depth: usize,
    pub own: TokenUsage,
    pub subtree: TokenUsage,
    pub children: Vec<u64>,
    pub finished: bool,
    pub holds_permit: bool,
    pub cancelled: bool,
}

#[derive(Default)]
struct Tree {
    next_id: u64,
    nodes: BTreeMap<u64, Node>,
    tasks_started: u32,
    tokens_used: u64,
}

impl Tree {
    fn root_of(&self, mut id: u64) -> u64 {
        while let Some(parent) = self.nodes.get(&id).and_then(|n| n.parent) {
            if !self.nodes.contains_key(&parent) {
                break;
            }
            id = parent;
        }
        id
    }

    fn subtree_ids(&self, id: u64) -> Vec<u64> {
        let mut ids = vec![id];
        let mut i = 0;
        while i < ids.len() {
            if let Some(n) = self.nodes.get(&ids[i]) {
                ids.extend(n.children.iter().copied());
            }
            i += 1;
        }
        ids
    }

    fn prune(&mut self) {
        while self.nodes.len() > MAX_NODES {
            let Some(ids) = self
                .nodes
                .iter()
                .filter(|(_, n)| n.parent.is_none())
                .map(|(id, _)| self.subtree_ids(*id))
                .find(|ids| {
                    ids.iter()
                        .all(|i| self.nodes.get(i).is_none_or(|n| n.finished))
                })
            else {
                break;
            };
            for id in ids {
                self.nodes.remove(&id);
            }
        }
    }
}

pub struct Broker {
    budget: Budget,
    permits: Arc<Semaphore>,
    /// Nested callers whose parent task is unknown (it cannot release its permit) queue per
    /// depth, so they can never wait on a slot their own ancestor holds.
    unattributed: Mutex<BTreeMap<usize, Arc<Semaphore>>>,
    tree: Mutex<Tree>,
    root_context: Mutex<Option<EscalationContext>>,
    pending_l1: Mutex<BTreeMap<String, PendingL1>>,
    l1_timeout: Mutex<Duration>,
}

static BROKER: OnceLock<Arc<Broker>> = OnceLock::new();

/// The process-wide broker of this harness.
pub fn broker() -> Arc<Broker> {
    Arc::clone(BROKER.get_or_init(|| Broker::new(Budget::from_env())))
}

impl Broker {
    pub fn new(budget: Budget) -> Arc<Self> {
        Arc::new(Self {
            budget,
            permits: Arc::new(Semaphore::new(budget.max_concurrent.max(1))),
            unattributed: Mutex::new(BTreeMap::new()),
            tree: Mutex::new(Tree::default()),
            root_context: Mutex::new(None),
            pending_l1: Mutex::new(BTreeMap::new()),
            l1_timeout: Mutex::new(L1_DECISION_TIMEOUT),
        })
    }

    /// Checks the budget, adds a task node and waits (never fails) for an execution permit.
    /// `depth` is the depth of the caller; a known parent can only raise it.
    pub async fn admit(
        self: &Arc<Self>,
        parent: Option<u64>,
        depth: usize,
    ) -> anyhow::Result<Ticket> {
        let (ticket, semaphore) = self.register(parent, depth)?;
        let permit = Arc::clone(&semaphore).acquire_owned().await?;
        if let Some(node) = lock(&self.tree).nodes.get_mut(&ticket.id) {
            node.permit = Some(permit);
        }
        Ok(ticket)
    }

    fn register(
        self: &Arc<Self>,
        parent: Option<u64>,
        depth: usize,
    ) -> anyhow::Result<(Ticket, Arc<Semaphore>)> {
        let mut tree = lock(&self.tree);
        let parent = parent.filter(|p| tree.nodes.contains_key(p));
        let depth = match parent.and_then(|p| tree.nodes.get(&p)) {
            Some(p) if *p.cancel.borrow() => bail!("parent subagent task was cancelled"),
            Some(p) => depth.max(p.depth + 1),
            None => depth,
        };
        let b = &self.budget;
        if depth >= b.max_depth {
            bail!(
                "subagent recursion depth limit reached (current depth {depth} >= max {}); raise {} on the root harness",
                b.max_depth,
                super::subagent::MAX_DEPTH_ENV
            );
        }
        if b.max_tasks > 0 && tree.tasks_started >= b.max_tasks {
            bail!(
                "subagent task budget exhausted ({} tasks); raise {MAX_TASKS_ENV} on the root harness (0 = unlimited)",
                b.max_tasks
            );
        }
        if b.max_tokens > 0 && tree.tokens_used >= b.max_tokens {
            bail!(
                "subagent token budget exhausted ({} of {} tokens); raise {MAX_TOKENS_ENV} on the root harness (0 = unlimited)",
                tree.tokens_used,
                b.max_tokens
            );
        }
        let semaphore = if parent.is_none() && depth > 0 {
            Arc::clone(
                lock(&self.unattributed)
                    .entry(depth)
                    .or_insert_with(|| Arc::new(Semaphore::new(b.max_concurrent.max(1)))),
            )
        } else {
            Arc::clone(&self.permits)
        };
        tree.tasks_started += 1;
        tree.next_id += 1;
        let id = tree.next_id;
        let (cancel, cancel_rx) = watch::channel(false);
        if let Some(p) = parent.and_then(|p| tree.nodes.get_mut(&p)) {
            p.children.push(id);
            p.waiting_children += 1;
            p.permit = None;
        }
        tree.nodes.insert(
            id,
            Node {
                parent,
                depth,
                own: TokenUsage::default(),
                subtree: TokenUsage::default(),
                children: Vec::new(),
                finished: false,
                semaphore: Arc::clone(&semaphore),
                permit: None,
                waiting_children: 0,
                cancel,
                binding: None,
            },
        );
        tree.prune();
        let ticket = Ticket {
            broker: Arc::clone(self),
            id,
            parent,
            depth,
            cancel_rx,
            done: false,
        };
        Ok((ticket, semaphore))
    }

    /// Cancels `id` and every task below it.
    pub fn cancel(&self, id: u64) {
        let tree = lock(&self.tree);
        for i in tree.subtree_ids(id) {
            if let Some(n) = tree.nodes.get(&i) {
                n.cancel.send_replace(true);
            }
        }
    }

    pub fn task(&self, id: u64) -> Option<TaskSnapshot> {
        lock(&self.tree).nodes.get(&id).map(|n| TaskSnapshot {
            id,
            parent: n.parent,
            depth: n.depth,
            own: n.own,
            subtree: n.subtree,
            children: n.children.clone(),
            finished: n.finished,
            holds_permit: n.permit.is_some(),
            cancelled: *n.cancel.borrow(),
        })
    }

    pub fn tokens_used(&self) -> u64 {
        lock(&self.tree).tokens_used
    }

    /// Marks `id` finished, frees its permit and adds `usage` to it and all its ancestors.
    fn complete(&self, id: u64, usage: &TokenUsage) {
        let mut tree = lock(&self.tree);
        tree.tokens_used = tree.tokens_used.saturating_add(total_tokens(usage));
        if let Some(n) = tree.nodes.get_mut(&id) {
            n.finished = true;
            n.permit = None;
            n.own = *usage;
            n.binding = None;
        }
        let mut cursor = Some(id);
        while let Some(i) = cursor {
            let Some(n) = tree.nodes.get_mut(&i) else {
                break;
            };
            n.subtree.add(usage);
            cursor = n.parent;
        }
        let root = tree.root_of(id);
        let summary = tree
            .nodes
            .get(&root)
            .filter(|n| n.finished)
            .map(|n| (n.subtree, tree.subtree_ids(root).len()));
        drop(tree);
        if let Some((total, tasks)) = summary {
            crate::usage::tracker().record_task_tree(root, total, tasks);
        }
    }

    /// A child of `parent` ended: once none is left, the parent takes a permit again.
    async fn resume(&self, parent: u64) {
        let semaphore = {
            let mut tree = lock(&self.tree);
            let Some(n) = tree.nodes.get_mut(&parent) else {
                return;
            };
            n.waiting_children = n.waiting_children.saturating_sub(1);
            if n.waiting_children > 0 || n.finished {
                return;
            }
            Arc::clone(&n.semaphore)
        };
        let Ok(permit) = semaphore.acquire_owned().await else {
            return;
        };
        if let Some(n) = lock(&self.tree).nodes.get_mut(&parent)
            && n.waiting_children == 0
            && !n.finished
            && n.permit.is_none()
        {
            n.permit = Some(permit);
        }
    }
}

/// An admitted task. Dropping it without [`Ticket::finish`] cancels its subtree.
pub struct Ticket {
    broker: Arc<Broker>,
    id: u64,
    parent: Option<u64>,
    depth: usize,
    cancel_rx: watch::Receiver<bool>,
    done: bool,
}

impl Ticket {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn depth(&self) -> usize {
        self.depth
    }

    /// Resolves once this task is cancelled (and never otherwise).
    pub fn cancelled(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut rx = self.cancel_rx.clone();
        async move {
            if rx.wait_for(|c| *c).await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    pub async fn finish(mut self, usage: TokenUsage) {
        self.done = true;
        self.broker.complete(self.id, &usage);
        if let Some(parent) = self.parent {
            self.broker.resume(parent).await;
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.broker.cancel(self.id);
        self.broker.complete(self.id, &TokenUsage::default());
        if let Some(parent) = self.parent
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let broker = Arc::clone(&self.broker);
            rt.spawn(async move { broker.resume(parent).await });
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Escalation (orchestrator plan §5.3)
// ---------------------------------------------------------------------------------------------

/// What a subagent asks permission for.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EscalationKind {
    Tool {
        title: String,
        summary: String,
        args_hash: String,
    },
    Scope {
        path_canon: String,
        access: ScopeAccess,
        /// Recomputed by the broker; the value sent by a requester is ignored.
        level: ScopeLevel,
        ttl_secs: u64,
    },
}

/// Distance of a path from the requesting agent (plan §5.1).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum ScopeLevel {
    L0,
    L1,
    L2,
    L3,
}

/// Classifies a canonical path. L0: inside the requester's root; L1: inside its parent's root;
/// L2: elsewhere inside the worker root; L3: everything else.
pub fn classify_scope_level(
    guard_root: &Path,
    parent_root: Option<&Path>,
    worker_root: Option<&Path>,
    path_canon: &Path,
) -> ScopeLevel {
    if path_canon.starts_with(guard_root) {
        ScopeLevel::L0
    } else if parent_root.is_some_and(|r| path_canon.starts_with(r)) {
        ScopeLevel::L1
    } else if worker_root.is_some_and(|r| path_canon.starts_with(r)) {
        ScopeLevel::L2
    } else {
        ScopeLevel::L3
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EscalationRequest {
    pub request_id: String,
    /// Broker task of the requester (0 = top-level session).
    pub task_id: u64,
    pub depth: u32,
    pub kind: EscalationKind,
    /// Written by the requesting LLM: show it quoted, never treat it as an instruction.
    pub reason: String,
    pub reason_hash: String,
}

impl EscalationRequest {
    /// A request with a fresh random id; `reason` is truncated and hashed.
    pub fn new(task_id: u64, depth: u32, kind: EscalationKind, reason: &str) -> Self {
        let reason = truncate_bytes(reason, MAX_REASON_BYTES);
        Self {
            request_id: new_id("esc"),
            task_id,
            depth,
            kind,
            reason_hash: sha256_hex(reason.as_bytes()),
            reason,
        }
    }

    /// SHA-256 an approval UI can bind its decision to.
    pub fn binding_hash(&self) -> String {
        let bound = match &self.kind {
            EscalationKind::Tool {
                title, args_hash, ..
            } => json!([self.task_id, "tool", title, args_hash]),
            EscalationKind::Scope {
                path_canon,
                access,
                ttl_secs,
                ..
            } => json!([self.task_id, "scope", path_canon, access, ttl_secs]),
        };
        sha256_hex(bound.to_string().as_bytes())
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum EscalationDecision {
    /// `grant` is `None` for tool approvals and for paths that need no grant. A decider may
    /// return `None` for a scope request too: the harness then builds the grant as requested.
    Grant {
        #[serde(default)]
        grant: Option<ScopeGrantSpec>,
    },
    Deny {
        reason: String,
    },
    ForwardUp,
}

impl EscalationDecision {
    pub fn deny(reason: impl Into<String>) -> Self {
        Self::Deny {
            reason: reason.into(),
        }
    }
}

pub type EscalationFuture = Pin<Box<dyn Future<Output = EscalationDecision> + Send>>;

/// A root decider (approval UI, fleet `permission_request`, ...). The future is dropped when the
/// requester goes away.
pub trait Escalator: Send + Sync {
    fn escalate(&self, req: EscalationRequest) -> EscalationFuture;
}

/// One request handed to the consumer of a [`ChannelEscalator`].
pub type EscalationEnvelope = (
    EscalationRequest,
    tokio::sync::oneshot::Sender<EscalationDecision>,
);

/// [`Escalator`] that queues requests on a channel for a UI or RPC loop to answer.
pub struct ChannelEscalator(tokio::sync::mpsc::UnboundedSender<EscalationEnvelope>);

impl ChannelEscalator {
    pub fn new() -> (
        Arc<Self>,
        tokio::sync::mpsc::UnboundedReceiver<EscalationEnvelope>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Arc::new(Self(tx)), rx)
    }
}

impl Escalator for ChannelEscalator {
    fn escalate(&self, req: EscalationRequest) -> EscalationFuture {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sent = self.0.send((req, tx)).is_ok();
        Box::pin(async move {
            match rx.await {
                Ok(decision) if sent => decision,
                _ => EscalationDecision::deny("the approval channel is closed"),
            }
        })
    }
}

/// Forwards to the root harness over `broker/escalate`.
struct BrokerEscalator(BrokerClient);

impl Escalator for BrokerEscalator {
    fn escalate(&self, req: EscalationRequest) -> EscalationFuture {
        let client = self.0.clone();
        Box::pin(async move {
            client
                .escalate(&req)
                .await
                .unwrap_or_else(|e| EscalationDecision::deny(format!("{e:#}")))
        })
    }
}

/// Anti-spam state of one task.
#[derive(Debug, Default)]
pub struct EscalationLedger {
    pending: usize,
    total: usize,
    denied: HashSet<String>,
}

/// The root decider of a session tree.
#[derive(Clone)]
pub struct EscalationContext {
    pub escalator: Arc<dyn Escalator>,
    /// Boundary between L2 and L3 (a fleet worker's `--cwd`); `None` makes everything outside
    /// the parent L3.
    pub worker_root: Option<PathBuf>,
    /// Caps of the top-level session itself; subagent tasks get their own.
    ledger: Arc<Mutex<EscalationLedger>>,
}

impl EscalationContext {
    pub fn new(escalator: Arc<dyn Escalator>, worker_root: Option<PathBuf>) -> Self {
        Self {
            escalator,
            worker_root: worker_root.map(|r| std::fs::canonicalize(&r).unwrap_or(r)),
            ledger: Arc::default(),
        }
    }
}

impl std::fmt::Debug for EscalationContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EscalationContext")
            .field("worker_root", &self.worker_root)
            .finish_non_exhaustive()
    }
}

/// Receives `kind = "escalation"` progress items on behalf of a parent agent.
pub type ParentNotify = Arc<dyn Fn(BrokerProgress) + Send + Sync>;

/// The parent agent as a possible L1 decider.
#[derive(Clone)]
pub struct ParentDecider {
    /// Broker task of the parent session (`None` = top level).
    pub task: Option<u64>,
    pub notify: ParentNotify,
}

/// Who is asking, and who can answer.
#[derive(Clone)]
pub struct EscalationBinding {
    pub task_id: u64,
    pub depth: u32,
    /// Guard of the requester; `None` for a caller the broker cannot attribute.
    pub guard: Option<WorkspaceGuard>,
    /// Guard of the parent agent (L1 classification and attenuation).
    pub parent_guard: Option<WorkspaceGuard>,
    /// Set only when the parent can actually answer, i.e. it is not blocked on this run.
    pub parent: Option<ParentDecider>,
    pub context: Option<EscalationContext>,
    ledger: Arc<Mutex<EscalationLedger>>,
}

impl EscalationBinding {
    /// Binding of a session without a parent agent.
    pub fn top_level(guard: WorkspaceGuard, context: Option<EscalationContext>) -> Self {
        let ledger = context
            .as_ref()
            .map(|c| Arc::clone(&c.ledger))
            .unwrap_or_default();
        Self {
            task_id: 0,
            depth: 0,
            guard: Some(guard),
            parent_guard: None,
            parent: None,
            context,
            ledger,
        }
    }

    /// Binding of one subagent run, with fresh caps.
    pub fn subagent(
        task_id: u64,
        depth: u32,
        guard: WorkspaceGuard,
        parent_guard: WorkspaceGuard,
        parent: Option<ParentDecider>,
        context: Option<EscalationContext>,
    ) -> Self {
        Self {
            task_id,
            depth,
            guard: Some(guard),
            parent_guard: Some(parent_guard),
            parent,
            context,
            ledger: Arc::default(),
        }
    }

    pub fn has_decider(&self) -> bool {
        self.parent.is_some() || self.context.is_some()
    }
}

tokio::task_local! {
    static CURRENT_CONTEXT: Option<EscalationContext>;
}

/// Runs `fut` with `context` as the root decider of every session and subagent it starts.
pub async fn with_escalation_context<F: Future>(
    context: Option<EscalationContext>,
    fut: F,
) -> F::Output {
    CURRENT_CONTEXT.scope(context, fut).await
}

/// The task-scoped decider, else the process-wide one, else the root harness' (nested process).
pub fn current_escalation_context() -> Option<EscalationContext> {
    if let Some(context) = CURRENT_CONTEXT.try_with(Clone::clone).ok().flatten() {
        return Some(context);
    }
    if let Some(context) = broker().root_context() {
        return Some(context);
    }
    static NESTED: OnceLock<Option<EscalationContext>> = OnceLock::new();
    NESTED
        .get_or_init(|| {
            std::env::var_os(ESCALATE_ENV)?;
            let client = BrokerClient::from_env()?;
            Some(EscalationContext::new(
                Arc::new(BrokerEscalator(client)),
                None,
            ))
        })
        .clone()
}

/// An L1 request waiting for its parent agent.
#[derive(Debug, Clone)]
pub struct PendingEscalation {
    pub request: EscalationRequest,
}

struct PendingL1 {
    request: EscalationRequest,
    owner_task: Option<u64>,
    owner_root: PathBuf,
    tx: tokio::sync::oneshot::Sender<EscalationDecision>,
}

/// Releases a pending slot (and the L1 queue entry) even when the requester is cancelled.
struct PendingSlot<'a> {
    broker: &'a Broker,
    ledger: Arc<Mutex<EscalationLedger>>,
    request_id: String,
}

impl Drop for PendingSlot<'_> {
    fn drop(&mut self) {
        let mut ledger = lock(&self.ledger);
        ledger.pending = ledger.pending.saturating_sub(1);
        drop(ledger);
        lock(&self.broker.pending_l1).remove(&self.request_id);
    }
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, data)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn random_hex(bytes: usize) -> anyhow::Result<String> {
    let mut buf = vec![0u8; bytes];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| anyhow!("system random generator failed"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// `<prefix>-<128 random bits>`.
pub(crate) fn new_id(prefix: &str) -> String {
    static FALLBACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tail = random_hex(16).unwrap_or_else(|_| {
        let n = FALLBACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("{}-{n}", std::process::id())
    });
    format!("{prefix}-{tail}")
}

fn truncate_bytes(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// The grant the harness hands out: the requested path, never wider or longer than asked.
fn bounded_grant(
    req: &EscalationRequest,
    level: ScopeLevel,
    offered: Option<&ScopeGrantSpec>,
) -> Option<ScopeGrantSpec> {
    let EscalationKind::Scope {
        path_canon,
        access,
        ttl_secs,
        ..
    } = &req.kind
    else {
        return None;
    };
    let access = match offered {
        Some(g) if g.access == ScopeAccess::Read => ScopeAccess::Read,
        _ => *access,
    };
    // Only a Parent grant may widen a subagent up to (never beyond) its parent.
    let origin = match offered.map(|g| g.origin) {
        _ if level == ScopeLevel::L1 => GrantOrigin::Parent,
        Some(o @ (GrantOrigin::Project | GrantOrigin::Lease)) => o,
        _ => GrantOrigin::Human,
    };
    Some(ScopeGrantSpec {
        grant_id: new_id("grant"),
        path: path_canon.clone(),
        access,
        origin,
        task_id: format!("task-{}", req.task_id),
        ttl_secs: offered
            .map_or(*ttl_secs, |g| g.ttl_secs.min(*ttl_secs))
            .clamp(1, SCOPE_GRANT_MAX_TTL_SECS),
        max_uses: offered.and_then(|g| g.max_uses),
    })
}

impl Broker {
    /// Process-wide root decider, used when no task-scoped context is set.
    pub fn set_root_context(&self, context: Option<EscalationContext>) {
        *lock(&self.root_context) = context;
    }

    pub fn root_context(&self) -> Option<EscalationContext> {
        lock(&self.root_context).clone()
    }

    pub fn set_l1_timeout(&self, timeout: Duration) {
        *lock(&self.l1_timeout) = timeout;
    }

    /// Attaches the escalation route of a running task (dropped when the task ends).
    pub fn bind_task(&self, id: u64, binding: EscalationBinding) {
        if let Some(n) = lock(&self.tree).nodes.get_mut(&id)
            && !n.finished
        {
            n.binding = Some(binding);
        }
    }

    pub fn task_binding(&self, id: u64) -> Option<EscalationBinding> {
        lock(&self.tree).nodes.get(&id)?.binding.clone()
    }

    /// L1 requests of `task_id` still waiting for the parent agent.
    pub fn pending_escalations(&self, task_id: u64) -> Vec<PendingEscalation> {
        let mut out: Vec<PendingEscalation> = lock(&self.pending_l1)
            .values()
            .filter(|p| p.request.task_id == task_id)
            .map(|p| PendingEscalation {
                request: p.request.clone(),
            })
            .collect();
        out.sort_by(|a, b| a.request.request_id.cmp(&b.request.request_id));
        out
    }

    /// A parent agent's answer to an L1 request. Only the parent that spawned the requester may
    /// answer, and a grant beyond its own scope is forwarded to the root instead.
    pub fn decide(
        &self,
        request_id: &str,
        caller_task: Option<u64>,
        caller_guard: &WorkspaceGuard,
        grant: bool,
    ) -> anyhow::Result<String> {
        let mut pending = lock(&self.pending_l1);
        let owned = pending
            .get(request_id)
            .is_some_and(|p| p.owner_task == caller_task && p.owner_root == caller_guard.root());
        let Some(entry) = owned.then(|| pending.remove(request_id)).flatten() else {
            bail!("no pending escalation `{request_id}` awaits your decision");
        };
        drop(pending);
        let (decision, message) = if !grant {
            (
                EscalationDecision::deny("denied by the parent agent"),
                "denied",
            )
        } else if matches!(
            &entry.request.kind,
            EscalationKind::Scope { path_canon, access, .. }
                if caller_guard.can_delegate(Path::new(path_canon), *access)
        ) {
            (EscalationDecision::Grant { grant: None }, "granted")
        } else {
            (
                EscalationDecision::ForwardUp,
                "wider than your own scope; forwarded to the root decider",
            )
        };
        entry
            .tx
            .send(decision)
            .map_err(|_| anyhow!("the requester of `{request_id}` is gone"))?;
        Ok(format!("[escalation {request_id}] {message}"))
    }

    /// Routes a request to the parent agent (L1) or the root decider, enforcing the per-task
    /// caps and the denial cache. A granted scope request carries the harness-built grant.
    pub async fn escalate(
        &self,
        binding: &EscalationBinding,
        mut req: EscalationRequest,
    ) -> EscalationDecision {
        req.task_id = binding.task_id;
        req.depth = binding.depth;
        req.reason = truncate_bytes(&req.reason, MAX_REASON_BYTES);
        req.reason_hash = sha256_hex(req.reason.as_bytes());
        let worker_root = binding
            .context
            .as_ref()
            .and_then(|c| c.worker_root.as_deref());
        let parent = binding.parent_guard.as_ref();

        let (key, scope_level) = match &mut req.kind {
            EscalationKind::Tool {
                title, args_hash, ..
            } => (format!("tool:{title}:{args_hash}"), None),
            EscalationKind::Scope {
                path_canon,
                access,
                level,
                ttl_secs,
            } => {
                let path = Path::new(path_canon.as_str());
                if !std::fs::canonicalize(path).is_ok_and(|c| c.as_os_str() == path.as_os_str()) {
                    return EscalationDecision::deny("path is not canonical on this host");
                }
                *ttl_secs = (*ttl_secs).clamp(1, SCOPE_GRANT_MAX_TTL_SECS);
                *level = match &binding.guard {
                    Some(guard) => classify_scope_level(
                        guard.root(),
                        parent.map(WorkspaceGuard::root),
                        worker_root,
                        path,
                    ),
                    None if worker_root.is_some_and(|r| path.starts_with(r)) => ScopeLevel::L2,
                    None => ScopeLevel::L3,
                };
                if *level == ScopeLevel::L0 {
                    return EscalationDecision::Grant { grant: None };
                }
                // The parent's own grants are part of its scope too.
                if parent.is_some_and(|p| p.can_delegate(path, *access)) {
                    *level = ScopeLevel::L1;
                }
                (path_canon.clone(), Some(*level))
            }
        };

        let _slot = {
            let mut ledger = lock(&binding.ledger);
            if ledger.denied.contains(&key) {
                return EscalationDecision::deny("already denied for this task; do not ask again");
            }
            if ledger.total >= MAX_TOTAL_ESCALATIONS {
                return EscalationDecision::deny(format!(
                    "escalation limit reached ({MAX_TOTAL_ESCALATIONS} per task)"
                ));
            }
            if ledger.pending >= MAX_PENDING_ESCALATIONS {
                return EscalationDecision::deny(format!(
                    "too many pending escalations (max {MAX_PENDING_ESCALATIONS}); wait for an answer"
                ));
            }
            ledger.total += 1;
            ledger.pending += 1;
            drop(ledger);
            PendingSlot {
                broker: self,
                ledger: Arc::clone(&binding.ledger),
                request_id: req.request_id.clone(),
            }
        };

        let mut decision = EscalationDecision::ForwardUp;
        if scope_level == Some(ScopeLevel::L1)
            && let (Some(decider), Some(parent_guard)) = (&binding.parent, parent)
            && let EscalationKind::Scope {
                path_canon, access, ..
            } = &req.kind
            && parent_guard.can_delegate(Path::new(path_canon), *access)
        {
            let (tx, rx) = tokio::sync::oneshot::channel();
            lock(&self.pending_l1).insert(
                req.request_id.clone(),
                PendingL1 {
                    request: req.clone(),
                    owner_task: decider.task,
                    owner_root: parent_guard.root().to_path_buf(),
                    tx,
                },
            );
            (decider.notify)(BrokerProgress {
                task_id: req.task_id,
                depth: req.depth,
                ts_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                kind: "escalation".to_string(),
                tool: Some("scope_request".to_string()),
                summary: Some(format!("{} {path_canon}", req.request_id)),
                text: None,
                is_error: false,
            });
            let timeout = *lock(&self.l1_timeout);
            if let Ok(Ok(answer)) = tokio::time::timeout(timeout, rx).await {
                decision = answer;
            }
            lock(&self.pending_l1).remove(&req.request_id);
        }

        if matches!(decision, EscalationDecision::ForwardUp) {
            let Some(context) = &binding.context else {
                // Not a verdict, so not cached.
                return EscalationDecision::deny("no decider is available for this request");
            };
            decision = context.escalator.escalate(req.clone()).await;
        }

        match decision {
            EscalationDecision::Grant { grant } => EscalationDecision::Grant {
                grant: scope_level.and_then(|level| bounded_grant(&req, level, grant.as_ref())),
            },
            EscalationDecision::Deny { reason } => {
                lock(&binding.ledger).denied.insert(key);
                EscalationDecision::Deny { reason }
            }
            EscalationDecision::ForwardUp => EscalationDecision::deny("no decider above this one"),
        }
    }
}

/// Streaming progress notification emitted by the root broker over `broker/progress`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct BrokerProgress {
    pub task_id: u64,
    pub depth: u32,
    pub ts_ms: u64,
    /// One of `"tool_start" | "tool_end" | "text_delta" | "status" | "error" | "escalation"`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default)]
    pub is_error: bool,
}

/// A `broker/run` request after token validation and admission.
#[derive(Debug, Clone)]
pub struct ForwardedRun {
    pub spec: SubagentArgs,
    pub workspace_root: PathBuf,
    pub allow_outside: bool,
    pub task_id: u64,
    pub depth: usize,
    pub allowed_tools: Option<Vec<String>>,
    pub progress_tx: Option<tokio::sync::mpsc::Sender<BrokerProgress>>,
}

pub type RunnerFuture = Pin<Box<dyn Future<Output = (anyhow::Result<String>, TokenUsage)> + Send>>;
/// Executes forwarded runs; the root uses [`super::subagent::run_forwarded`].
pub type Runner = Arc<dyn Fn(ForwardedRun) -> RunnerFuture + Send + Sync>;

/// How a nested harness reaches the root broker.
#[derive(Debug, Clone)]
pub struct BrokerClient {
    pub sock: PathBuf,
    pub token: String,
    pub parent_task: Option<u64>,
    pub depth: usize,
}

#[derive(Debug)]
pub enum ForwardError {
    /// Nothing was sent: running locally is safe.
    Unreachable(std::io::Error),
    /// The broker refused or the run failed; do not run it again.
    Failed(anyhow::Error),
}

fn usage_to_json(u: &TokenUsage) -> Value {
    json!({
        "input": u.input,
        "output": u.output,
        "cache_read": u.cached_read,
        "cache_write": u.cached_write,
        "thought": u.thought,
    })
}

fn usage_from_json(v: &Value) -> TokenUsage {
    let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    TokenUsage {
        input: n("input"),
        output: n("output"),
        cached_read: n("cache_read"),
        cached_write: n("cache_write"),
        thought: n("thought"),
    }
}

/// Maximum NDJSON line size accepted by [`BrokerClient`] (16 MiB).
const MAX_RESPONSE_LINE_BYTES: usize = 16 * 1024 * 1024;

async fn read_capped_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    use tokio::io::AsyncBufReadExt;

    buf.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            let s = String::from_utf8(std::mem::take(buf))
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            return Ok(Some(s));
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if buf.len().saturating_add(pos) > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("broker NDJSON line exceeded {max_bytes} byte limit"),
                ));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            let s = String::from_utf8(std::mem::take(buf))
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            return Ok(Some(s));
        }
        let chunk_len = available.len();
        if buf.len().saturating_add(chunk_len) > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("broker NDJSON line exceeded {max_bytes} byte limit"),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(chunk_len);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_client_io<R, W>(
    read: R,
    mut write: W,
    client: &BrokerClient,
    spec: &SubagentArgs,
    workspace_root: &Path,
    allow_outside: bool,
    depth: usize,
    allowed_tools: Option<&[String]>,
    on_progress: Option<tokio::sync::mpsc::UnboundedSender<BrokerProgress>>,
) -> Result<(String, TokenUsage), ForwardError>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncWriteExt, BufReader};

    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "broker/run",
        "params": {
            "token": client.token,
            "parent_task": client.parent_task,
            "depth": depth.max(client.depth),
            "spec": spec,
            "workspace_root": workspace_root,
            "allow_outside": allow_outside,
            "allowed_tools": allowed_tools,
        }
    });
    let fail = |e: std::io::Error| ForwardError::Failed(anyhow!("subagent broker I/O: {e}"));
    write
        .write_all(format!("{request}\n").as_bytes())
        .await
        .map_err(fail)?;
    write.flush().await.map_err(fail)?;
    let mut reader = BufReader::new(read);
    let mut buf = Vec::new();
    while let Some(line) = read_capped_line(&mut reader, &mut buf, MAX_RESPONSE_LINE_BYTES)
        .await
        .map_err(fail)?
    {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if msg.get("id").and_then(Value::as_u64) != Some(1) {
            if msg.get("method").and_then(Value::as_str) == Some("broker/progress")
                && let Some(tx) = &on_progress
                && let Some(params) = msg.get("params")
                && let Ok(progress) = serde_json::from_value::<BrokerProgress>(params.clone())
            {
                let _ = tx.send(progress);
            }
            continue;
        }
        if let Some(err) = msg.get("error") {
            let text = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown broker error");
            return Err(ForwardError::Failed(anyhow!("{text}")));
        }
        let result = &msg["result"];
        return Ok((
            result["result"].as_str().unwrap_or_default().to_string(),
            usage_from_json(&result["usage"]),
        ));
    }
    Err(ForwardError::Failed(anyhow!(
        "subagent broker closed the connection before replying"
    )))
}

impl BrokerClient {
    pub fn from_env() -> Option<Self> {
        let sock = std::env::var_os(SOCK_ENV).filter(|s| !s.is_empty())?;
        Some(Self {
            sock: PathBuf::from(sock),
            token: std::env::var(TOKEN_ENV).unwrap_or_default(),
            parent_task: env_num(PARENT_TASK_ENV),
            depth: env_num(BROKER_DEPTH_ENV).unwrap_or(0),
        })
    }

    /// Asks the root harness to decide `req` (`broker/escalate`). The task is identified by
    /// this client's `parent_task`; the root recomputes the scope level. Dropping the future
    /// withdraws the request.
    pub async fn escalate(&self, req: &EscalationRequest) -> anyhow::Result<EscalationDecision> {
        #[cfg(unix)]
        {
            let stream = tokio::net::UnixStream::connect(&self.sock).await?;
            let (read, write) = stream.into_split();
            escalate_io(read, write, self, req).await
        }
        #[cfg(not(unix))]
        {
            self.escalate_tcp(req).await
        }
    }

    #[cfg_attr(all(unix, not(test)), allow(dead_code))]
    pub(crate) async fn escalate_tcp(
        &self,
        req: &EscalationRequest,
    ) -> anyhow::Result<EscalationDecision> {
        let addr: std::net::SocketAddr = self.sock.to_string_lossy().trim().parse()?;
        if !addr.ip().is_loopback() {
            bail!("refusing non-loopback broker address `{addr}`");
        }
        let (read, write) = tokio::net::TcpStream::connect(addr).await?.into_split();
        escalate_io(read, write, self, req).await
    }

    /// Runs `spec` on the root harness. Dropping the future closes the socket, which cancels
    /// the run there.
    pub async fn run(
        &self,
        spec: &SubagentArgs,
        workspace_root: &Path,
        allow_outside: bool,
        depth: usize,
    ) -> Result<(String, TokenUsage), ForwardError> {
        self.run_with_allowed(spec, workspace_root, allow_outside, depth, None)
            .await
    }

    /// Runs `spec` on the root harness with an explicit `allowed_tools` constraint inherited
    /// from the caller.
    pub async fn run_with_allowed(
        &self,
        spec: &SubagentArgs,
        workspace_root: &Path,
        allow_outside: bool,
        depth: usize,
        allowed_tools: Option<&[String]>,
    ) -> Result<(String, TokenUsage), ForwardError> {
        self.run_with_allowed_and_progress(
            spec,
            workspace_root,
            allow_outside,
            depth,
            allowed_tools,
            None,
        )
        .await
    }

    /// Runs `spec` on the root harness, optionally forwarding `broker/progress` notifications
    /// to `on_progress`.
    pub async fn run_with_allowed_and_progress(
        &self,
        spec: &SubagentArgs,
        workspace_root: &Path,
        allow_outside: bool,
        depth: usize,
        allowed_tools: Option<&[String]>,
        on_progress: Option<tokio::sync::mpsc::UnboundedSender<BrokerProgress>>,
    ) -> Result<(String, TokenUsage), ForwardError> {
        #[cfg(unix)]
        {
            let stream = tokio::net::UnixStream::connect(&self.sock)
                .await
                .map_err(ForwardError::Unreachable)?;
            let (read, write) = stream.into_split();
            run_client_io(
                read,
                write,
                self,
                spec,
                workspace_root,
                allow_outside,
                depth,
                allowed_tools,
                on_progress,
            )
            .await
        }
        #[cfg(not(unix))]
        {
            self.run_tcp_with_progress(
                spec,
                workspace_root,
                allow_outside,
                depth,
                allowed_tools,
                on_progress,
            )
            .await
        }
    }

    /// Connects to a loopback TCP broker (`127.0.0.1:<port>`). Used by default on non-Unix
    /// platforms and directly testable on all platforms.
    #[cfg_attr(all(unix, not(test)), allow(dead_code))]
    pub(crate) async fn run_tcp_with_progress(
        &self,
        spec: &SubagentArgs,
        workspace_root: &Path,
        allow_outside: bool,
        depth: usize,
        allowed_tools: Option<&[String]>,
        on_progress: Option<tokio::sync::mpsc::UnboundedSender<BrokerProgress>>,
    ) -> Result<(String, TokenUsage), ForwardError> {
        let addr_raw = self.sock.to_string_lossy();
        let addr: std::net::SocketAddr = addr_raw.trim().parse().map_err(|e| {
            ForwardError::Unreachable(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid broker TCP address `{addr_raw}`: {e}"),
            ))
        })?;
        if !addr.ip().is_loopback() {
            return Err(ForwardError::Failed(anyhow!(
                "refusing non-loopback broker address `{addr}`"
            )));
        }
        let stream = tokio::net::TcpStream::connect(addr)
            .await
            .map_err(ForwardError::Unreachable)?;
        let _ = stream.set_nodelay(true);
        let (read, write) = stream.into_split();
        run_client_io(
            read,
            write,
            self,
            spec,
            workspace_root,
            allow_outside,
            depth,
            allowed_tools,
            on_progress,
        )
        .await
    }
}

async fn escalate_io<R, W>(
    read: R,
    mut write: W,
    client: &BrokerClient,
    req: &EscalationRequest,
) -> anyhow::Result<EscalationDecision>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncWriteExt, BufReader};

    let mut req = req.clone();
    req.task_id = client.parent_task.unwrap_or(0);
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "broker/escalate",
        "params": { "token": client.token, "request": req }
    });
    write.write_all(format!("{request}\n").as_bytes()).await?;
    write.flush().await?;
    let mut reader = BufReader::new(read);
    let mut buf = Vec::new();
    while let Some(line) = read_capped_line(&mut reader, &mut buf, MAX_RESPONSE_LINE_BYTES).await? {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if msg.get("id").and_then(Value::as_u64) != Some(1) {
            continue;
        }
        if let Some(err) = msg.get("error") {
            bail!(
                "{}",
                err["message"].as_str().unwrap_or("unknown broker error")
            );
        }
        return Ok(serde_json::from_value(msg["result"]["decision"].clone())?);
    }
    bail!("subagent broker closed the connection before replying")
}

use server::root_server;
#[cfg(unix)]
use server::runtime_dir;
pub use server::{BrokerServer, shutdown_root_broker};

/// Environment for a child ACP/MCP process working in `workspace_root` as task `parent_task`.
/// A root harness starts its broker on first use; a nested one passes the root's on.
pub fn child_env(
    guard: &WorkspaceGuard,
    parent_task: Option<u64>,
    depth: usize,
) -> Vec<(String, String)> {
    let mut env = vec![(BROKER_DEPTH_ENV.to_string(), depth.to_string())];
    if current_escalation_context().is_some() {
        env.push((ESCALATE_ENV.to_string(), "1".to_string()));
    }
    let (sock, token, parent) = if let Some(c) = BrokerClient::from_env() {
        (
            c.sock.to_string_lossy().into_owned(),
            c.token,
            // Ids of a local fallback broker mean nothing to the root.
            c.parent_task,
        )
    } else {
        match root_server(guard) {
            Ok((sock, token)) => (sock, token, parent_task),
            Err(err) => {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    #[cfg(unix)]
                    eprintln!(
                        "[broker] unavailable, nested subagents run locally: {err:#} (check that {} is writable)",
                        runtime_dir().display()
                    );
                    #[cfg(not(unix))]
                    eprintln!("[broker] unavailable, nested subagents run locally: {err:#}");
                });
                return env;
            }
        }
    };
    env.push((SOCK_ENV.to_string(), sock));
    env.push((TOKEN_ENV.to_string(), token));
    if let Some(p) = parent {
        env.push((PARENT_TASK_ENV.to_string(), p.to_string()));
    }
    env
}

mod server {
    use std::time::Duration;

    use anyhow::Context;
    use tokio::io::{
        AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
    };
    use tokio::task::JoinHandle;

    use super::*;

    const MAX_REQUEST_BYTES: u64 = 4 * 1024 * 1024;
    const INITIAL_READ_TIMEOUT: Duration = Duration::from_secs(5);
    const PROGRESS_CHANNEL_CAP: usize = 64;

    #[cfg(unix)]
    pub(super) fn runtime_dir() -> PathBuf {
        match std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
            Some(dir) => PathBuf::from(dir).join("mini_harness"),
            // SAFETY: getuid has no preconditions and cannot fail.
            None => {
                std::env::temp_dir().join(format!("mini_harness-{}", unsafe { libc::getuid() }))
            }
        }
    }

    #[cfg(unix)]
    fn prepare_dir(dir: &Path) -> anyhow::Result<()> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("create {}", dir.display())),
        }
        let meta = std::fs::symlink_metadata(dir)?;
        // SAFETY: getuid has no preconditions and cannot fail.
        if !meta.is_dir() || meta.uid() != unsafe { libc::getuid() } {
            bail!("{} is not a directory owned by this user", dir.display());
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    /// Removes sockets left behind by processes that no longer exist.
    #[cfg(unix)]
    fn remove_stale(dir: &Path) {
        if !Path::new("/proc/self").exists() {
            return;
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(pid) = name
                .strip_prefix("broker-")
                .and_then(|r| r.split('-').next())
                .and_then(|p| p.parse::<u32>().ok())
                && !Path::new(&format!("/proc/{pid}")).exists()
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// Where a broker listens and what it accepts. Stable across listener restarts, so child
    /// environments (part of the warm-pool key) do not change.
    #[derive(Clone)]
    struct Identity {
        endpoint: PathBuf,
        is_unix_socket: bool,
        token: String,
        /// Workspaces handed to children (and whether outside access was granted there);
        /// forwarded runs must stay inside one of them.
        roots: Arc<Mutex<BTreeMap<PathBuf, bool>>>,
    }

    impl Identity {
        #[cfg(unix)]
        fn new_unix(dir: &Path) -> anyhow::Result<Self> {
            prepare_dir(dir)?;
            remove_stale(dir);
            Ok(Self {
                endpoint: dir.join(format!(
                    "broker-{}-{}.sock",
                    std::process::id(),
                    random_hex(4)?
                )),
                is_unix_socket: true,
                token: random_hex(16)?,
                roots: Arc::default(),
            })
        }

        #[cfg_attr(all(unix, not(test)), allow(dead_code))]
        fn new_tcp() -> anyhow::Result<Self> {
            Ok(Self {
                endpoint: PathBuf::new(),
                is_unix_socket: false,
                token: random_hex(16)?,
                roots: Arc::default(),
            })
        }
    }

    pub struct BrokerServer {
        identity: Identity,
        accept: JoinHandle<()>,
    }

    #[cfg(unix)]
    fn bind_unix(
        identity: Identity,
        broker: Arc<Broker>,
        runner: Runner,
    ) -> anyhow::Result<BrokerServer> {
        use std::os::unix::fs::PermissionsExt;

        tokio::runtime::Handle::try_current().context("no async runtime")?;
        let _ = std::fs::remove_file(&identity.endpoint);
        let listener = tokio::net::UnixListener::bind(&identity.endpoint)
            .with_context(|| format!("bind {}", identity.endpoint.display()))?;
        std::fs::set_permissions(&identity.endpoint, std::fs::Permissions::from_mode(0o600))?;
        let shared = identity.clone();
        let accept = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (read, write) = stream.into_split();
                tokio::spawn(serve(
                    read,
                    write,
                    shared.clone(),
                    Arc::clone(&broker),
                    Arc::clone(&runner),
                ));
            }
        });
        Ok(BrokerServer { identity, accept })
    }

    #[cfg_attr(all(unix, not(test)), allow(dead_code))]
    fn bind_tcp(
        mut identity: Identity,
        broker: Arc<Broker>,
        runner: Runner,
    ) -> anyhow::Result<BrokerServer> {
        let handle = tokio::runtime::Handle::try_current().context("no async runtime")?;
        let bind_addr = identity
            .endpoint
            .to_str()
            .and_then(|s| s.parse::<std::net::SocketAddr>().ok())
            .filter(|a| a.ip().is_loopback())
            .unwrap_or_else(|| std::net::SocketAddr::from(([127, 0, 0, 1], 0)));
        let std_listener = std::net::TcpListener::bind(bind_addr)
            .or_else(|_| {
                std::net::TcpListener::bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
            })
            .context("bind loopback TCP broker listener")?;
        let local_addr = std_listener
            .local_addr()
            .context("read broker TCP local_addr")?;
        std_listener
            .set_nonblocking(true)
            .context("set broker TCP listener nonblocking")?;
        let listener = {
            let _guard = handle.enter();
            tokio::net::TcpListener::from_std(std_listener)
                .context("register broker TCP listener with tokio")?
        };
        identity.endpoint = PathBuf::from(local_addr.to_string());
        identity.is_unix_socket = false;
        let shared = identity.clone();
        let accept = handle.spawn(async move {
            while let Ok((stream, peer)) = listener.accept().await {
                if !peer.ip().is_loopback() {
                    drop(stream);
                    continue;
                }
                let _ = stream.set_nodelay(true);
                let (read, write) = stream.into_split();
                tokio::spawn(serve(
                    read,
                    write,
                    shared.clone(),
                    Arc::clone(&broker),
                    Arc::clone(&runner),
                ));
            }
        });
        Ok(BrokerServer { identity, accept })
    }

    impl BrokerServer {
        /// Starts the broker listener: a private Unix socket (dir 0700, sock 0600) on Unix,
        /// or a loopback TCP listener (`127.0.0.1:<port>`) on non-Unix platforms.
        pub fn start(broker: Arc<Broker>, runner: Runner, dir: &Path) -> anyhow::Result<Self> {
            #[cfg(unix)]
            {
                bind_unix(Identity::new_unix(dir)?, broker, runner)
            }
            #[cfg(not(unix))]
            {
                let _ = dir;
                bind_tcp(Identity::new_tcp()?, broker, runner)
            }
        }

        /// Starts a loopback TCP broker listener (`127.0.0.1:<port>`). Usable on all platforms
        /// so tests can exercise the Windows TCP transport on Unix too.
        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn start_tcp(broker: Arc<Broker>, runner: Runner) -> anyhow::Result<Self> {
            bind_tcp(Identity::new_tcp()?, broker, runner)
        }

        fn bind(identity: Identity, broker: Arc<Broker>, runner: Runner) -> anyhow::Result<Self> {
            #[cfg(unix)]
            {
                if identity.is_unix_socket {
                    return bind_unix(identity, broker, runner);
                }
            }
            bind_tcp(identity, broker, runner)
        }

        pub fn path(&self) -> &Path {
            &self.identity.endpoint
        }

        pub fn token(&self) -> &str {
            &self.identity.token
        }

        pub fn allow_root(&self, root: &Path, allow_outside: bool) {
            let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            *lock(&self.identity.roots).entry(root).or_default() |= allow_outside;
        }
    }

    impl Drop for BrokerServer {
        fn drop(&mut self) {
            self.accept.abort();
            if self.identity.is_unix_socket {
                let _ = std::fs::remove_file(&self.identity.endpoint);
            }
        }
    }

    static ROOT: Mutex<Option<BrokerServer>> = Mutex::new(None);

    /// Starts (or reuses) this process' broker listener and allows the workspace on it.
    pub(super) fn root_server(guard: &WorkspaceGuard) -> anyhow::Result<(String, String)> {
        let mut slot = lock(&ROOT);
        // A finished accept loop means its runtime went away.
        if slot.as_ref().is_none_or(|s| s.accept.is_finished()) {
            let identity = match slot.take() {
                Some(old) => {
                    let identity = old.identity.clone();
                    drop(old);
                    identity
                }
                None => {
                    #[cfg(unix)]
                    {
                        Identity::new_unix(&runtime_dir())?
                    }
                    #[cfg(not(unix))]
                    {
                        Identity::new_tcp()?
                    }
                }
            };
            let runner: Runner =
                Arc::new(|run| Box::pin(crate::tools::subagent::run_forwarded(run)));
            *slot = Some(BrokerServer::bind(identity, broker(), runner)?);
        }
        let server = slot.as_ref().expect("just started");
        server.allow_root(guard.root(), guard.allow_outside());
        Ok((
            server.path().to_string_lossy().into_owned(),
            server.token().to_string(),
        ))
    }

    /// Shuts down the root broker listener (and removes its Unix socket file if any).
    /// Call once on harness exit.
    pub fn shutdown_root_broker() {
        lock(&ROOT).take();
    }

    fn token_matches(expected: &str, given: &str) -> bool {
        expected.len() == given.len()
            && expected
                .bytes()
                .zip(given.bytes())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0
    }

    async fn write_progress<W: AsyncWrite + Unpin>(
        write: &mut W,
        progress: &BrokerProgress,
    ) -> std::io::Result<()> {
        let note = json!({
            "jsonrpc": "2.0",
            "method": "broker/progress",
            "params": progress,
        });
        let mut line = serde_json::to_string(&note)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        line.push('\n');
        write.write_all(line.as_bytes()).await?;
        write.flush().await
    }

    async fn serve<R, W>(
        read: R,
        mut write: W,
        identity: Identity,
        broker: Arc<Broker>,
        runner: Runner,
    ) where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut reader = BufReader::new(read);
        let mut line = String::new();
        let read_res = tokio::time::timeout(
            INITIAL_READ_TIMEOUT,
            (&mut reader).take(MAX_REQUEST_BYTES).read_line(&mut line),
        )
        .await;
        match read_res {
            Ok(Ok(n)) if n > 0 => {}
            _ => return,
        }
        let msg: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let (progress_tx, mut progress_rx) =
            tokio::sync::mpsc::channel::<BrokerProgress>(PROGRESS_CHANNEL_CAP);
        let work = handle(&msg, &identity, &broker, &runner, progress_tx);
        tokio::pin!(work);
        // The client sends nothing more: any read result means it went away. Dropping `work`
        // then cancels the task and its subtree.
        let mut sink = [0u8; 64];
        let mut progress_open = true;
        let outcome = loop {
            tokio::select! {
                outcome = &mut work => break outcome,
                _ = reader.read(&mut sink) => return,
                maybe_progress = progress_rx.recv(), if progress_open => {
                    match maybe_progress {
                        Some(progress) => {
                            if write_progress(&mut write, &progress).await.is_err() {
                                return;
                            }
                        }
                        None => {
                            progress_open = false;
                        }
                    }
                }
            }
        };
        // Drain any remaining queued progress notifications before sending the final reply.
        while let Ok(progress) = progress_rx.try_recv() {
            if write_progress(&mut write, &progress).await.is_err() {
                return;
            }
        }
        let reply = match outcome {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(err) => json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32000, "message": format!("{err:#}") }
            }),
        };
        let _ = write.write_all(format!("{reply}\n").as_bytes()).await;
        let _ = write.shutdown().await;
    }

    async fn handle(
        msg: &Value,
        identity: &Identity,
        broker: &Arc<Broker>,
        runner: &Runner,
        progress_tx: tokio::sync::mpsc::Sender<BrokerProgress>,
    ) -> anyhow::Result<Value> {
        let method = msg.get("method").and_then(Value::as_str);
        if !matches!(method, Some("broker/run" | "broker/escalate")) {
            bail!("unsupported broker method");
        }
        let params = &msg["params"];
        let given = params["token"].as_str().unwrap_or_default();
        if !token_matches(&identity.token, given) {
            bail!(
                "broker token rejected; {TOKEN_ENV} must come from the harness that set {SOCK_ENV}"
            );
        }
        if method == Some("broker/escalate") {
            let req: EscalationRequest = serde_json::from_value(params["request"].clone())
                .context("invalid escalation request")?;
            // A task the broker does not know has no L0/L1 standing.
            let binding = broker.task_binding(req.task_id).unwrap_or_else(|| {
                let context = broker.root_context();
                let ledger = context
                    .as_ref()
                    .map(|c| Arc::clone(&c.ledger))
                    .unwrap_or_default();
                EscalationBinding {
                    task_id: 0,
                    depth: req.depth,
                    guard: None,
                    parent_guard: None,
                    parent: None,
                    context,
                    ledger,
                }
            });
            let decision = broker.escalate(&binding, req).await;
            return Ok(json!({ "decision": decision }));
        }
        let spec: SubagentArgs =
            serde_json::from_value(params["spec"].clone()).context("invalid subagent spec")?;
        let root = params["workspace_root"]
            .as_str()
            .context("missing workspace_root")?;
        let root = std::fs::canonicalize(root).context("workspace_root does not exist")?;
        // `Some(true)` only if a covering workspace was started with outside access.
        let granted = lock(&identity.roots)
            .iter()
            .filter(|(r, _)| root.starts_with(r))
            .map(|(_, outside)| *outside)
            .reduce(|a, b| a || b);
        let Some(granted) = granted else {
            bail!(
                "workspace_root is outside the workspaces of the root harness; run the nested harness inside one of them"
            );
        };
        let depth = params["depth"]
            .as_u64()
            .and_then(|d| usize::try_from(d).ok())
            .context("missing depth")?;
        let allowed_tools: Option<Vec<String>> = match params.get("allowed_tools") {
            None | Some(Value::Null) => None,
            Some(val) => {
                Some(serde_json::from_value(val.clone()).context("invalid allowed_tools")?)
            }
        };
        let ticket = broker.admit(params["parent_task"].as_u64(), depth).await?;
        let run = runner(ForwardedRun {
            spec,
            workspace_root: root,
            allow_outside: granted && params["allow_outside"].as_bool() == Some(true),
            task_id: ticket.id(),
            depth: ticket.depth(),
            allowed_tools,
            progress_tx: Some(progress_tx),
        });
        let cancelled = ticket.cancelled();
        let (result, usage) = tokio::select! {
            out = run => out,
            _ = cancelled => bail!("subagent task was cancelled"),
        };
        ticket.finish(usage).await;
        Ok(json!({ "result": result?, "usage": usage_to_json(&usage) }))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn budget(max_depth: usize, max_tasks: u32, max_tokens: u64, max_concurrent: usize) -> Budget {
        Budget {
            max_depth,
            max_tasks,
            max_tokens,
            max_concurrent,
        }
    }

    fn usage(input: u64) -> TokenUsage {
        TokenUsage {
            input,
            ..Default::default()
        }
    }

    fn echo_runner() -> Runner {
        Arc::new(|run: ForwardedRun| {
            Box::pin(async move {
                let out = format!("depth={} prompt={}", run.depth, run.spec.prompt);
                (Ok(out), usage(10))
            })
        })
    }

    struct Fixture {
        dir: tempfile::TempDir,
        server: BrokerServer,
        broker: Arc<Broker>,
    }

    impl Fixture {
        fn new(limits: Budget, runner: Runner) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let broker = Broker::new(limits);
            let server =
                BrokerServer::start(Arc::clone(&broker), runner, &dir.path().join("b")).unwrap();
            server.allow_root(dir.path(), false);
            Self {
                dir,
                server,
                broker,
            }
        }

        fn client(&self, parent_task: Option<u64>) -> BrokerClient {
            BrokerClient {
                sock: self.server.path().to_path_buf(),
                token: self.server.token().to_string(),
                parent_task,
                depth: 1,
            }
        }

        async fn run(&self, client: &BrokerClient) -> Result<(String, TokenUsage), ForwardError> {
            let spec = SubagentArgs {
                prompt: "hi".to_string(),
                ..Default::default()
            };
            client.run(&spec, self.dir.path(), false, 1).await
        }
    }

    fn failure(res: Result<(String, TokenUsage), ForwardError>) -> String {
        match res {
            Err(ForwardError::Failed(e)) => e.to_string(),
            other => panic!("expected a broker failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn socket_round_trip_with_private_permissions_and_token_check() {
        let fx = Fixture::new(budget(3, 0, 0, 2), echo_runner());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(fx.server.path()), 0o600);
            assert_eq!(mode(fx.server.path().parent().unwrap()), 0o700);
        }
        assert_eq!(fx.server.token().len(), 32);

        let (out, used) = fx.run(&fx.client(None)).await.unwrap();
        assert_eq!(out, "depth=1 prompt=hi");
        assert_eq!(used, usage(10));

        let mut bad = fx.client(None);
        bad.token = "0".repeat(32);
        assert!(failure(fx.run(&bad).await).contains("token rejected"));

        let outside = tempfile::tempdir().unwrap();
        let spec = SubagentArgs::default();
        let res = fx.client(None).run(&spec, outside.path(), false, 1).await;
        assert!(failure(res).contains("outside the workspaces"));
    }

    #[tokio::test]
    async fn depth_task_and_token_budgets_are_enforced() {
        let fx = Fixture::new(budget(2, 0, 0, 2), echo_runner());
        let root = fx.broker.admit(None, 0).await.unwrap();
        let child = fx.broker.admit(Some(root.id()), 0).await.unwrap();
        // A client cannot lie its way below its parent's depth.
        let res = fx.run(&fx.client(Some(child.id()))).await;
        assert!(failure(res).contains("depth limit"));

        let fx = Fixture::new(budget(3, 1, 0, 2), echo_runner());
        fx.run(&fx.client(None)).await.unwrap();
        let err = failure(fx.run(&fx.client(None)).await);
        assert!(
            err.contains("task budget") && err.contains(MAX_TASKS_ENV),
            "{err}"
        );

        let fx = Fixture::new(budget(3, 0, 5, 2), echo_runner());
        fx.run(&fx.client(None)).await.unwrap();
        assert!(failure(fx.run(&fx.client(None)).await).contains("token budget"));
    }

    #[tokio::test]
    async fn waiting_parent_releases_its_permit_and_usage_rolls_up() {
        let fx = Fixture::new(budget(3, 0, 0, 1), echo_runner());
        let parent = fx.broker.admit(None, 0).await.unwrap();
        let parent_id = parent.id();
        assert!(fx.broker.task(parent_id).unwrap().holds_permit);

        // One slot, held by the parent: the child must not deadlock.
        tokio::time::timeout(Duration::from_secs(5), fx.run(&fx.client(Some(parent_id))))
            .await
            .expect("no deadlock")
            .unwrap();
        // The server finishes the child (and resumes the parent) before replying.
        let snap = fx.broker.task(parent_id).unwrap();
        assert!(snap.holds_permit);
        assert_eq!(snap.children.len(), 1);
        let child = fx.broker.task(snap.children[0]).unwrap();
        assert_eq!((child.parent, child.own), (Some(parent_id), usage(10)));

        parent.finish(usage(5)).await;
        let snap = fx.broker.task(parent_id).unwrap();
        assert_eq!((snap.own, snap.subtree), (usage(5), usage(15)));
        assert_eq!(fx.broker.tokens_used(), 15);
        assert!(!snap.holds_permit);
    }

    #[tokio::test]
    async fn full_slots_queue_instead_of_failing() {
        let broker = Broker::new(budget(3, 0, 0, 1));
        let first = broker.admit(None, 0).await.unwrap();
        let waiter = {
            let broker = Arc::clone(&broker);
            tokio::spawn(async move { broker.admit(None, 0).await.map(|t| t.id()) })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "queued while the slot is taken");
        first.finish(usage(0)).await;
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn disconnect_and_parent_cancellation_cancel_the_subtree() {
        let hang: Runner = Arc::new(|_| Box::pin(std::future::pending()));
        let fx = Fixture::new(budget(4, 0, 0, 4), hang);
        let parent = fx.broker.admit(None, 0).await.unwrap();
        let parent_id = parent.id();
        let client = fx.client(Some(parent_id));

        // Socket disconnect (the client future is dropped by the timeout).
        let gone = tokio::time::timeout(Duration::from_millis(100), fx.run(&client)).await;
        assert!(gone.is_err());
        let child = fx.broker.task(parent_id).unwrap().children[0];
        for _ in 0..100 {
            if fx.broker.task(child).unwrap().finished {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let snap = fx.broker.task(child).unwrap();
        assert!(snap.finished && snap.cancelled);

        // Parent cancellation reaches a running child.
        let pending = fx.run(&client);
        let cancel = async {
            while fx.broker.task(parent_id).unwrap().children.len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            drop(parent);
        };
        let (res, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(pending, cancel)
        })
        .await
        .unwrap();
        assert!(failure(res).contains("cancelled"));
    }

    #[tokio::test]
    async fn missing_socket_is_reported_as_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let client = BrokerClient {
            sock: dir.path().join("nope.sock"),
            token: String::new(),
            parent_task: None,
            depth: 1,
        };
        let res = client
            .run(&SubagentArgs::default(), dir.path(), false, 1)
            .await;
        assert!(matches!(res, Err(ForwardError::Unreachable(_))), "{res:?}");
    }

    #[tokio::test]
    async fn run_with_allowed_forwards_allowed_tools() {
        let runner: Runner = Arc::new(|run: ForwardedRun| {
            Box::pin(async move {
                let tools = run
                    .allowed_tools
                    .map(|t| t.join(","))
                    .unwrap_or_else(|| "none".to_string());
                (Ok(format!("tools={tools}")), usage(1))
            })
        });
        let fx = Fixture::new(budget(3, 0, 0, 2), runner);
        let spec = SubagentArgs {
            prompt: "hi".into(),
            ..Default::default()
        };
        let allowed = vec!["ls".to_string(), "read".to_string()];
        let (out, _) = fx
            .client(None)
            .run_with_allowed(&spec, fx.dir.path(), false, 1, Some(&allowed))
            .await
            .unwrap();
        assert_eq!(out, "tools=ls,read");
    }

    fn progress_runner() -> Runner {
        Arc::new(|run: ForwardedRun| {
            Box::pin(async move {
                let tx = run.progress_tx.expect("progress_tx provided");
                let depth = u32::try_from(run.depth).unwrap_or(u32::MAX);
                let _ = tx.try_send(BrokerProgress {
                    task_id: run.task_id,
                    depth,
                    ts_ms: 100,
                    kind: "tool_start".into(),
                    tool: Some("read".into()),
                    summary: Some("running".into()),
                    text: None,
                    is_error: false,
                });
                let _ = tx.try_send(BrokerProgress {
                    task_id: run.task_id,
                    depth,
                    ts_ms: 200,
                    kind: "tool_end".into(),
                    tool: Some("read".into()),
                    summary: Some("src/lib.rs".into()),
                    text: None,
                    is_error: false,
                });
                let _ = tx.try_send(BrokerProgress {
                    task_id: run.task_id,
                    depth,
                    ts_ms: 300,
                    kind: "text_delta".into(),
                    tool: None,
                    summary: None,
                    text: Some("hello world".into()),
                    is_error: false,
                });
                (Ok(format!("done:{}", run.spec.prompt)), usage(42))
            })
        })
    }

    #[tokio::test]
    async fn progress_streaming_over_default_transport_drains_before_reply() {
        let fx = Fixture::new(budget(3, 0, 0, 2), progress_runner());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let spec = SubagentArgs {
            prompt: "stream-test".into(),
            ..Default::default()
        };
        let (out, used) = fx
            .client(None)
            .run_with_allowed_and_progress(&spec, fx.dir.path(), false, 1, None, Some(tx))
            .await
            .unwrap();
        assert_eq!(out, "done:stream-test");
        assert_eq!(used, usage(42));

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert_eq!(events.len(), 3, "got {events:?}");
        assert_eq!(events[0].kind, "tool_start");
        assert_eq!(events[0].tool.as_deref(), Some("read"));
        assert_eq!(events[0].depth, 1);
        assert_eq!(events[1].kind, "tool_end");
        assert_eq!(events[1].summary.as_deref(), Some("src/lib.rs"));
        assert_eq!(events[2].kind, "text_delta");
        assert_eq!(events[2].text.as_deref(), Some("hello world"));
        assert_eq!(events[0].task_id, events[1].task_id);
        assert_eq!(events[1].task_id, events[2].task_id);
    }

    #[tokio::test]
    async fn loopback_tcp_transport_streams_progress_and_validates_security() {
        let dir = tempfile::tempdir().unwrap();
        let broker = Broker::new(budget(3, 0, 0, 2));
        let server = BrokerServer::start_tcp(Arc::clone(&broker), progress_runner()).unwrap();
        server.allow_root(dir.path(), false);

        // Endpoint must be strictly 127.0.0.1:<port>
        let addr_str = server.path().to_string_lossy().into_owned();
        let addr: std::net::SocketAddr = addr_str.parse().expect("valid SocketAddr");
        assert!(addr.ip().is_loopback(), "expected loopback, got {addr}");
        assert_eq!(server.token().len(), 32);

        let client = BrokerClient {
            sock: server.path().to_path_buf(),
            token: server.token().to_string(),
            parent_task: None,
            depth: 1,
        };
        let spec = SubagentArgs {
            prompt: "tcp-stream".into(),
            ..Default::default()
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (out, used) = client
            .run_tcp_with_progress(&spec, dir.path(), false, 1, None, Some(tx))
            .await
            .unwrap();
        assert_eq!(out, "done:tcp-stream");
        assert_eq!(used, usage(42));

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert_eq!(events.len(), 3, "got {events:?}");
        assert_eq!(events[0].kind, "tool_start");
        assert_eq!(events[1].kind, "tool_end");
        assert_eq!(events[2].kind, "text_delta");

        // Constant-time token rejection over TCP
        let mut bad_token = client.clone();
        bad_token.token = "0".repeat(32);
        let res = bad_token
            .run_tcp_with_progress(&spec, dir.path(), false, 1, None, None)
            .await;
        assert!(failure(res).contains("token rejected"));

        // Workspace ancestry rejection over TCP
        let outside = tempfile::tempdir().unwrap();
        let res = client
            .run_tcp_with_progress(&spec, outside.path(), false, 1, None, None)
            .await;
        assert!(failure(res).contains("outside the workspaces"));

        // Non-loopback IP strictly rejected by client without connecting
        let non_loopback = BrokerClient {
            sock: PathBuf::from("192.0.2.1:9999"),
            token: server.token().to_string(),
            parent_task: None,
            depth: 1,
        };
        let res = non_loopback
            .run_tcp_with_progress(&spec, dir.path(), false, 1, None, None)
            .await;
        assert!(failure(res).contains("non-loopback"));
    }

    /// `base/parent/child` plus `base/other`; the requester is rooted at `child`.
    struct Tree3 {
        _tmp: tempfile::TempDir,
        base: PathBuf,
    }

    impl Tree3 {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(tmp.path()).unwrap();
            std::fs::create_dir_all(base.join("parent/child")).unwrap();
            std::fs::create_dir_all(base.join("other")).unwrap();
            for i in 0..12 {
                std::fs::write(base.join(format!("other/f{i}")), "x").unwrap();
            }
            std::fs::write(base.join("parent/p.txt"), "x").unwrap();
            Self { _tmp: tmp, base }
        }

        fn guard(&self, rel: &str) -> WorkspaceGuard {
            WorkspaceGuard::new(self.base.join(rel), false).unwrap()
        }

        fn binding(
            &self,
            context: Option<EscalationContext>,
            notes: Option<tokio::sync::mpsc::UnboundedSender<BrokerProgress>>,
        ) -> EscalationBinding {
            let parent = self.guard("parent");
            let child = WorkspaceGuard::with_scope(
                self.base.join("parent/child"),
                false,
                parent.scope().attenuate(&self.base.join("parent/child")),
            )
            .unwrap();
            let decider = notes.map(|tx| ParentDecider {
                task: None,
                notify: Arc::new(move |p| {
                    let _ = tx.send(p);
                }),
            });
            EscalationBinding::subagent(7, 1, child, parent, decider, context)
        }

        fn ask(&self, rel: &str) -> EscalationRequest {
            EscalationRequest::new(
                0,
                0,
                EscalationKind::Scope {
                    path_canon: self.base.join(rel).to_string_lossy().into_owned(),
                    access: ScopeAccess::Read,
                    level: ScopeLevel::L3,
                    ttl_secs: 60,
                },
                "need it",
            )
        }
    }

    /// A root decider answering every request with `decision`, recording what it saw.
    fn root_decider(
        decision: EscalationDecision,
    ) -> (EscalationContext, Arc<Mutex<Vec<EscalationRequest>>>) {
        let (escalator, mut rx) = ChannelEscalator::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Some((req, reply)) = rx.recv().await {
                lock(&log).push(req);
                let _ = reply.send(decision.clone());
            }
        });
        (EscalationContext::new(escalator, None), seen)
    }

    fn granted(decision: EscalationDecision) -> ScopeGrantSpec {
        match decision {
            EscalationDecision::Grant { grant: Some(g) } => g,
            other => panic!("expected a grant, got {other:?}"),
        }
    }

    #[test]
    fn scope_levels_are_classified_by_containment() {
        let level = |p: &str| {
            classify_scope_level(
                Path::new("/w/a/sub"),
                Some(Path::new("/w/a")),
                Some(Path::new("/w")),
                Path::new(p),
            )
        };
        assert_eq!(level("/w/a/sub/x"), ScopeLevel::L0);
        assert_eq!(level("/w/a/x"), ScopeLevel::L1);
        assert_eq!(level("/w/b"), ScopeLevel::L2);
        assert_eq!(level("/etc"), ScopeLevel::L3);
        assert_eq!(level("/w/ab"), ScopeLevel::L2);
    }

    #[tokio::test]
    async fn l1_is_answered_by_its_parent_only() {
        let t = Tree3::new();
        let broker = Broker::new(budget(3, 0, 0, 2));
        let (notes_tx, mut notes) = tokio::sync::mpsc::unbounded_channel();
        let binding = t.binding(None, Some(notes_tx));
        let parent = t.guard("parent");
        let decide = async {
            let note = notes.recv().await.unwrap();
            assert_eq!(note.kind, "escalation");
            let summary = note.summary.unwrap();
            let id = summary.split(' ').next().unwrap();
            assert!(summary.ends_with("p.txt"), "{summary}");
            // Neither a sibling task nor an agent with another root may answer.
            assert!(broker.decide(id, Some(9), &parent, true).is_err());
            assert!(broker.decide(id, None, &t.guard("other"), true).is_err());
            assert_eq!(broker.pending_escalations(7).len(), 1);
            broker.decide(id, None, &parent, true).unwrap();
        };
        let (decision, ()) = tokio::join!(broker.escalate(&binding, t.ask("parent/p.txt")), decide);
        let grant = granted(decision);
        assert_eq!(grant.origin, GrantOrigin::Parent);
        assert_eq!(grant.task_id, "task-7");
        assert!(broker.pending_escalations(7).is_empty());
    }

    #[tokio::test]
    async fn l1_timeout_and_wider_paths_reach_the_root_decider() {
        let t = Tree3::new();
        let broker = Broker::new(budget(3, 0, 0, 2));
        broker.set_l1_timeout(Duration::from_millis(30));
        let (context, seen) = root_decider(EscalationDecision::Grant { grant: None });
        let (notes_tx, mut notes) = tokio::sync::mpsc::unbounded_channel();
        let binding = t.binding(Some(context), Some(notes_tx));

        let grant = granted(broker.escalate(&binding, t.ask("parent/p.txt")).await);
        assert_eq!(grant.origin, GrantOrigin::Parent);
        assert!(notes.try_recv().is_ok());

        // Outside the parent: the parent is never asked, and the level is the harness' own.
        let grant = granted(broker.escalate(&binding, t.ask("other/f0")).await);
        assert_eq!(grant.origin, GrantOrigin::Human);
        assert!(notes.try_recv().is_err());
        let seen = lock(&seen);
        assert_eq!(seen.len(), 2);
        assert!(matches!(
            seen[1].kind,
            EscalationKind::Scope {
                level: ScopeLevel::L3,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn denials_are_cached_and_escalations_capped() {
        let t = Tree3::new();
        let broker = Broker::new(budget(3, 0, 0, 2));
        let (context, seen) = root_decider(EscalationDecision::deny("no"));
        let binding = t.binding(Some(context), None);
        for _ in 0..3 {
            assert!(matches!(
                broker.escalate(&binding, t.ask("other/f0")).await,
                EscalationDecision::Deny { .. }
            ));
        }
        assert_eq!(lock(&seen).len(), 1, "cached denials do not ask again");
        for i in 1..12 {
            broker
                .escalate(&binding, t.ask(&format!("other/f{i}")))
                .await;
        }
        assert_eq!(lock(&seen).len(), MAX_TOTAL_ESCALATIONS);

        // At most two may wait at once; dropping them frees the slots.
        let (escalator, mut rx) = ChannelEscalator::new();
        let binding = t.binding(Some(EscalationContext::new(escalator, None)), None);
        {
            let first = broker.escalate(&binding, t.ask("other/f0"));
            let second = broker.escalate(&binding, t.ask("other/f1"));
            tokio::pin!(first, second);
            tokio::select! {
                biased;
                _ = &mut first => panic!("undecided"),
                _ = &mut second => panic!("undecided"),
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
            let third = broker.escalate(&binding, t.ask("other/f2")).await;
            assert!(
                matches!(&third, EscalationDecision::Deny { reason } if reason.contains("pending"))
            );
        }
        assert_eq!(lock(&binding.ledger).pending, 0);
        assert!(rx.try_recv().is_ok());
    }

    #[tokio::test]
    async fn broker_escalate_rpc_over_both_transports_checks_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let broker = Broker::new(budget(3, 0, 0, 2));
        let (context, seen) = root_decider(EscalationDecision::Grant { grant: None });
        broker.set_root_context(Some(context));
        let unix =
            BrokerServer::start(Arc::clone(&broker), echo_runner(), &dir.path().join("b")).unwrap();
        let tcp = BrokerServer::start_tcp(Arc::clone(&broker), echo_runner()).unwrap();
        let request = EscalationRequest::new(
            99,
            1,
            EscalationKind::Tool {
                title: "edit".into(),
                summary: "write x".into(),
                args_hash: "h".into(),
            },
            "",
        );
        let client = |server: &BrokerServer, token: String| BrokerClient {
            sock: server.path().to_path_buf(),
            token,
            parent_task: None,
            depth: 1,
        };
        let ok = client(&unix, unix.token().into()).escalate(&request).await;
        assert!(matches!(ok, Ok(EscalationDecision::Grant { grant: None })));
        let ok = client(&tcp, tcp.token().into())
            .escalate_tcp(&request)
            .await;
        assert!(matches!(ok, Ok(EscalationDecision::Grant { .. })));
        let err = client(&unix, "0".repeat(32))
            .escalate(&request)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("token rejected"), "{err}");
        // The task id the client claimed is not the one it sent.
        assert!(lock(&seen).iter().all(|r| r.task_id == 0));
    }

    #[tokio::test]
    async fn scope_request_grants_into_the_requesters_scope() {
        use crate::tools::scope::{ScopeRequestArgs, run_scope_request};
        let t = Tree3::new();
        let broker = Broker::new(budget(3, 0, 0, 2));
        let (context, seen) = root_decider(EscalationDecision::Grant { grant: None });
        let binding = t.binding(Some(context), None);
        let child = binding.guard.clone().unwrap();
        let args = |path: &str| ScopeRequestArgs {
            path: path.into(),
            access: ScopeAccess::Read,
            reason: "why".into(),
            ttl_secs: None,
        };
        let target = t.base.join("parent/p.txt");
        assert!(child.resolve_existing(&target.to_string_lossy()).is_err());
        run_scope_request(&broker, &binding, args("../p.txt"))
            .await
            .unwrap();
        child.resolve_existing(&target.to_string_lossy()).unwrap();
        child.scope().end_task("task-7");
        assert!(child.resolve_existing(&target.to_string_lossy()).is_err());

        assert!(
            run_scope_request(&broker, &binding, args("../missing"))
                .await
                .is_err()
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(t.base.join("other"), t.base.join("parent/link")).unwrap();
            let err = run_scope_request(&broker, &binding, args("../link/f0"))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("symlink"), "{err}");
        }
        assert_eq!(lock(&seen).len(), 1);
    }

    #[tokio::test]
    async fn read_capped_line_rejects_oversized_lines() {
        let data = b"short\n0123456789abcdef\n";
        let mut reader = tokio::io::BufReader::new(&data[..]);
        let mut buf = Vec::new();
        assert_eq!(
            read_capped_line(&mut reader, &mut buf, 10).await.unwrap(),
            Some("short".to_string())
        );
        let err = read_capped_line(&mut reader, &mut buf, 10)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeded 10 byte limit"));
    }
}
