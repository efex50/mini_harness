use super::*;
use crate::acp::callbacks::CallbackHandler;
use crate::tools::inbox::MessageMode;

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
            max_depth: env_num(super::super::subagent::MAX_DEPTH_ENV)
                .unwrap_or(super::super::subagent::DEFAULT_MAX_DEPTH),
            max_tasks: env_num(MAX_TASKS_ENV).unwrap_or(0),
            max_tokens: env_num(MAX_TOKENS_ENV).unwrap_or(0),
            max_concurrent: env_num(MAX_CONCURRENT_ENV).unwrap_or(DEFAULT_MAX_CONCURRENT),
        }
    }
}

pub(super) struct Node {
    pub(super) parent: Option<u64>,
    pub(super) depth: usize,
    pub(super) own: TokenUsage,
    /// Own usage plus everything below.
    pub(super) subtree: TokenUsage,
    pub(super) children: Vec<u64>,
    pub(super) finished: bool,
    pub(super) semaphore: Arc<Semaphore>,
    pub(super) permit: Option<OwnedSemaphorePermit>,
    pub(super) waiting_children: usize,
    pub(super) cancel: watch::Sender<bool>,
    pub(super) binding: Option<EscalationBinding>,
    pub(super) inbox: Option<Arc<harness_core::inbox::AgentInbox>>,
    inbox_session: std::sync::Weak<CallbackHandler>,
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
pub(super) struct Tree {
    pub(super) next_id: u64,
    pub(super) nodes: BTreeMap<u64, Node>,
    pub(super) tasks_started: u32,
    pub(super) tokens_used: u64,
}

impl Tree {
    pub(super) fn root_of(&self, mut id: u64) -> u64 {
        while let Some(parent) = self.nodes.get(&id).and_then(|n| n.parent) {
            if !self.nodes.contains_key(&parent) {
                break;
            }
            id = parent;
        }
        id
    }

    pub(super) fn subtree_ids(&self, id: u64) -> Vec<u64> {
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

    pub(super) fn prune(&mut self) {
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
    pub(super) budget: Budget,
    pub(super) permits: Arc<Semaphore>,
    /// Nested callers whose parent task is unknown (it cannot release its permit) queue per
    /// depth, so they can never wait on a slot their own ancestor holds.
    pub(super) unattributed: Mutex<BTreeMap<usize, Arc<Semaphore>>>,
    pub(super) tree: Mutex<Tree>,
    pub(super) root_context: Mutex<Option<EscalationContext>>,
    pub(super) pending_l1: Mutex<BTreeMap<String, PendingL1>>,
    pub(super) l1_timeout: Mutex<Duration>,
}

pub(super) static BROKER: OnceLock<Arc<Broker>> = OnceLock::new();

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

    /// Attaches an [`AgentInbox`] to a running broker task so ancestors can deliver queued/steer
    /// messages via `broker/message`.
    pub fn bind_inbox(&self, id: u64, inbox: Arc<harness_core::inbox::AgentInbox>) {
        if let Some(node) = lock(&self.tree).nodes.get_mut(&id) {
            node.inbox = Some(inbox);
            node.inbox_session = std::sync::Weak::new();
        }
    }

    pub(crate) fn bind_session_inbox(
        &self,
        id: u64,
        inbox: Arc<harness_core::inbox::AgentInbox>,
        session: std::sync::Weak<CallbackHandler>,
    ) {
        if let Some(node) = lock(&self.tree).nodes.get_mut(&id) {
            node.inbox = Some(inbox);
            node.inbox_session = session;
        }
    }

    /// Delivers a queued or steer message to a running broker task.
    ///
    /// Authorization: `caller_task = None` is the root harness; `Some(caller)` must be an
    /// ancestor of `task_id` in the task tree so siblings/unrelated tasks cannot inject messages.
    pub fn deliver_message(
        &self,
        task_id: u64,
        caller_task: Option<u64>,
        from: &str,
        kind: harness_core::inbox::InboxKind,
        text: &str,
    ) -> anyhow::Result<(u64, usize)> {
        let (id, queued, _) = self.deliver_inbox_message(
            task_id,
            caller_task,
            from,
            MessageMode::Normal(kind),
            text,
        )?;
        Ok((id, queued))
    }

    pub(crate) fn deliver_inbox_message(
        &self,
        task_id: u64,
        caller_task: Option<u64>,
        from: &str,
        mode: MessageMode,
        text: &str,
    ) -> anyhow::Result<(u64, usize, MessageMode)> {
        let (inbox, session) = {
            let tree = lock(&self.tree);
            let Some(node) = tree.nodes.get(&task_id) else {
                bail!("unknown broker task `{task_id}`");
            };
            if node.finished || *node.cancel.borrow() {
                bail!("subagent task `{task_id}` is no longer running");
            }
            if let Some(caller) = caller_task {
                let mut cur = node.parent;
                let mut is_ancestor = false;
                while let Some(p) = cur {
                    if p == caller {
                        is_ancestor = true;
                        break;
                    }
                    cur = tree.nodes.get(&p).and_then(|n| n.parent);
                }
                if !is_ancestor {
                    bail!("unauthorized: task `{caller}` is not an ancestor of task `{task_id}`");
                }
            }
            let inbox = node.inbox.clone().ok_or_else(|| {
                anyhow!("subagent task `{task_id}` does not have an active inbox")
            })?;
            (inbox, node.inbox_session.upgrade())
        };
        match session {
            Some(session) => session.deliver_inbox_message(task_id, mode, from, text),
            None => mode.enqueue(&inbox, from, text),
        }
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

    pub(super) fn register(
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
                super::super::subagent::MAX_DEPTH_ENV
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
                inbox: None,
                inbox_session: std::sync::Weak::new(),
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
    pub(super) fn complete(&self, id: u64, usage: &TokenUsage) {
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
    pub(super) async fn resume(&self, parent: u64) {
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
    pub(super) broker: Arc<Broker>,
    pub(super) id: u64,
    pub(super) parent: Option<u64>,
    pub(super) depth: usize,
    pub(super) cancel_rx: watch::Receiver<bool>,
    pub(super) done: bool,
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
