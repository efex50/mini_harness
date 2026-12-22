use harness_core::net_policy::{NetPolicy, PodmanPolicy};

use super::*;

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
    /// Isolated browser access. A distinct variant so that no agent-chosen tool title can pass
    /// for it (or turn its approval into another permission).
    Browser { ttl_secs: u64, max_actions: u32 },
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
            EscalationKind::Browser {
                ttl_secs,
                max_actions,
            } => json!([self.task_id, "browser", ttl_secs, max_actions]),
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

/// Who produced the verdict of [`Broker::escalate_with_origin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationDecider {
    /// The parent agent that spawned the requester (`task` is `None` for a top-level parent).
    Parent { task: Option<u64> },
    /// The root decider of the session tree (the human approval route).
    Root,
    /// The harness itself (caps, denial cache, no decider); nobody was asked.
    Harness,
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

/// Receives requests queued by a [`ChannelEscalator`].
pub struct EscalationReceiver(tokio::sync::mpsc::UnboundedReceiver<EscalationEnvelope>);

impl EscalationReceiver {
    /// Receives the next request and its reply handle, or `None` once the channel is closed and drained.
    pub async fn recv(&mut self) -> Option<(EscalationRequest, EscalationReply)> {
        self.0
            .recv()
            .await
            .map(|(request, reply)| (request, EscalationReply(reply)))
    }
}

/// Sends a decision back to the requester.
pub struct EscalationReply(tokio::sync::oneshot::Sender<EscalationDecision>);

impl EscalationReply {
    /// Sends the decision, returning it if the requester has gone away.
    pub fn send(self, decision: EscalationDecision) -> Result<(), EscalationDecision> {
        self.0.send(decision)
    }

    /// Waits until the requester is no longer listening for a decision.
    pub async fn closed(&mut self) {
        self.0.closed().await;
    }
}

/// [`Escalator`] that queues requests on a channel for a UI or RPC loop to answer.
pub struct ChannelEscalator(pub(super) tokio::sync::mpsc::UnboundedSender<EscalationEnvelope>);

impl ChannelEscalator {
    pub fn new() -> (
        Arc<Self>,
        tokio::sync::mpsc::UnboundedReceiver<EscalationEnvelope>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Arc::new(Self(tx)), rx)
    }

    /// Creates an escalator and a handle for receiving its requests.
    pub fn with_receiver() -> (Arc<Self>, EscalationReceiver) {
        let (escalator, receiver) = Self::new();
        (escalator, EscalationReceiver(receiver))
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
pub(super) struct BrokerEscalator(pub(super) BrokerClient);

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
    pub(super) pending: usize,
    pub(super) total: usize,
    pub(super) denied: HashSet<String>,
}

/// The root decider of a session tree.
#[derive(Clone)]
pub struct EscalationContext {
    pub escalator: Arc<dyn Escalator>,
    /// Boundary between L2 and L3 (a fleet worker's `--cwd`); `None` makes everything outside
    /// the parent L3.
    pub worker_root: Option<PathBuf>,
    /// Caps of the top-level session itself; subagent tasks get their own.
    pub(super) ledger: Arc<Mutex<EscalationLedger>>,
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
    /// Bug sink of a subagent task, lent to runs forwarded by its nested harness.
    pub bug_sink: Option<Arc<dyn crate::tools::BugSink>>,
    pub(super) ledger: Arc<Mutex<EscalationLedger>>,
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
            bug_sink: None,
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
            bug_sink: None,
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

pub(super) struct PendingL1 {
    pub(super) request: EscalationRequest,
    pub(super) owner_task: Option<u64>,
    pub(super) owner_root: PathBuf,
    pub(super) tx: tokio::sync::oneshot::Sender<EscalationDecision>,
}

/// Releases a pending slot (and the L1 queue entry) even when the requester is cancelled.
pub(super) struct PendingSlot<'a> {
    pub(super) broker: &'a Broker,
    pub(super) ledger: Arc<Mutex<EscalationLedger>>,
    pub(super) request_id: String,
}

impl Drop for PendingSlot<'_> {
    fn drop(&mut self) {
        let mut ledger = lock(&self.ledger);
        ledger.pending = ledger.pending.saturating_sub(1);
        drop(ledger);
        lock(&self.broker.pending_l1).remove(&self.request_id);
    }
}

/// Whether the human-set policies of `guard` leave room for a browser at all.
fn browser_ceiling_open(guard: &WorkspaceGuard) -> bool {
    guard.scope().net_policy() != NetPolicy::Off
        && guard.scope().podman_policy() != PodmanPolicy::Off
}

/// A parent agent may only pass on a browser that the human already enabled outright. Under
/// `ask` its approval would be an agent approving what only a human may.
fn browser_parent_may_approve(guard: &WorkspaceGuard) -> bool {
    guard.scope().net_policy() == NetPolicy::On && guard.scope().podman_policy() == PodmanPolicy::On
}

/// The grant the harness hands out: the requested path, never wider or longer than asked.
pub(super) fn bounded_grant(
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
    /// answer, and a grant beyond its own scope (or any browser grant without an `on` / `on`
    /// policy) is forwarded to the root instead.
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
        } else if matches!(entry.request.kind, EscalationKind::Browser { .. }) {
            // A parent may only approve within its own human-set ceiling.
            if browser_parent_may_approve(caller_guard) {
                (EscalationDecision::Grant { grant: None }, "granted")
            } else if browser_ceiling_open(caller_guard) {
                (
                    EscalationDecision::ForwardUp,
                    "only a human may approve this browser; forwarded to the root decider",
                )
            } else {
                (
                    EscalationDecision::deny("net or podman policy is off"),
                    "denied (your net or podman policy is off)",
                )
            }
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
        req: EscalationRequest,
    ) -> EscalationDecision {
        self.escalate_with_origin(binding, req).await.0
    }

    /// Like [`Broker::escalate`], also naming who produced the verdict.
    pub async fn escalate_with_origin(
        &self,
        binding: &EscalationBinding,
        mut req: EscalationRequest,
    ) -> (EscalationDecision, EscalationDecider) {
        let unasked = |decision: EscalationDecision| (decision, EscalationDecider::Harness);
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
            // One key whatever the budget, so a denial cannot be re-asked with other numbers.
            EscalationKind::Browser { .. } => ("browser".to_string(), None),
            EscalationKind::Scope {
                path_canon,
                access,
                level,
                ttl_secs,
            } => {
                let path = Path::new(path_canon.as_str());
                if !std::fs::canonicalize(path).is_ok_and(|c| c.as_os_str() == path.as_os_str()) {
                    return unasked(EscalationDecision::deny(
                        "path is not canonical on this host",
                    ));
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
                    return unasked(EscalationDecision::Grant { grant: None });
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
                return unasked(EscalationDecision::deny(
                    "already denied for this task; do not ask again",
                ));
            }
            if ledger.total >= MAX_TOTAL_ESCALATIONS {
                return unasked(EscalationDecision::deny(format!(
                    "escalation limit reached ({MAX_TOTAL_ESCALATIONS} per task)"
                )));
            }
            if ledger.pending >= MAX_PENDING_ESCALATIONS {
                return unasked(EscalationDecision::deny(format!(
                    "too many pending escalations (max {MAX_PENDING_ESCALATIONS}); wait for an answer"
                )));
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
        let mut decided_by = EscalationDecider::Root;
        // What the parent agent may be asked, and how it is announced.
        let for_parent = parent.and_then(|parent_guard| match &req.kind {
            EscalationKind::Scope {
                path_canon, access, ..
            } if scope_level == Some(ScopeLevel::L1)
                && parent_guard.can_delegate(Path::new(path_canon), *access) =>
            {
                Some(("scope_request", path_canon.clone()))
            }
            EscalationKind::Browser { .. } if browser_parent_may_approve(parent_guard) => {
                Some(("scope_request", "browser".to_string()))
            }
            _ => None,
        });
        if let (Some(decider), Some(parent_guard), Some((tool, subject))) =
            (&binding.parent, parent, for_parent)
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
                tool: Some(tool.to_string()),
                summary: Some(format!("{} {subject}", req.request_id)),
                text: None,
                is_error: false,
            });
            let timeout = *lock(&self.l1_timeout);
            if let Ok(Ok(answer)) = tokio::time::timeout(timeout, rx).await {
                if !matches!(answer, EscalationDecision::ForwardUp) {
                    decided_by = EscalationDecider::Parent { task: decider.task };
                }
                decision = answer;
            }
            lock(&self.pending_l1).remove(&req.request_id);
        }

        if matches!(decision, EscalationDecision::ForwardUp) {
            let Some(context) = &binding.context else {
                // Not a verdict, so not cached.
                return unasked(EscalationDecision::deny(
                    "no decider is available for this request",
                ));
            };
            decision = context.escalator.escalate(req.clone()).await;
        }

        let decision = match decision {
            EscalationDecision::Grant { grant } => EscalationDecision::Grant {
                grant: scope_level.and_then(|level| bounded_grant(&req, level, grant.as_ref())),
            },
            EscalationDecision::Deny { reason } => {
                lock(&binding.ledger).denied.insert(key);
                EscalationDecision::Deny { reason }
            }
            EscalationDecision::ForwardUp => EscalationDecision::deny("no decider above this one"),
        };
        (decision, decided_by)
    }
}

#[cfg(test)]
mod browser_tier_tests {
    use super::*;

    #[test]
    fn a_parent_under_ask_cannot_decide_a_browser_request() {
        for (net, podman) in [
            (NetPolicy::Ask, PodmanPolicy::Ask),
            (NetPolicy::On, PodmanPolicy::Ask),
            (NetPolicy::Ask, PodmanPolicy::On),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let parent = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
            parent.scope().set_net_policy(net);
            parent.scope().set_podman_policy(podman);
            assert!(!browser_parent_may_approve(&parent));

            // Even a request that is already queued for the parent is passed on.
            let local = broker();
            let kind = EscalationKind::Browser {
                ttl_secs: 60,
                max_actions: 1,
            };
            let request = EscalationRequest::new(1, 0, kind, "why");
            let id = request.request_id.clone();
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            lock(&local.pending_l1).insert(
                id.clone(),
                PendingL1 {
                    request,
                    owner_task: None,
                    owner_root: parent.root().to_path_buf(),
                    tx,
                },
            );
            local.decide(&id, None, &parent, true).unwrap();
            assert!(matches!(rx.try_recv(), Ok(EscalationDecision::ForwardUp)));
        }
    }
}
