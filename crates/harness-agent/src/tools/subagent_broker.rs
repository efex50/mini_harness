//! C13: one concurrency pool and one budget for a whole subagent tree.
//!
//! * [`Broker`] is the accounting core of the root harness: the [`Budget`], the execution
//!   permits and the task tree. Every subagent run in the root process is admitted through it.
//! * [`BrokerServer`] exposes it on a private Unix socket (NDJSON JSON-RPC, `broker/run`) so
//!   that nested mini-harness processes spawn through the root's warm pool.
//! * [`BrokerClient`] is the nested side.
//!
//! Deadlock rule: a task waiting on a child holds no execution permit.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use anyhow::{anyhow, bail};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use super::WorkspaceGuard;
use super::subagent::SubagentArgs;
use crate::acp::TokenUsage;

pub const SOCK_ENV: &str = "MINI_HARNESS_BROKER_SOCK";
pub const TOKEN_ENV: &str = "MINI_HARNESS_BROKER_TOKEN";
pub const PARENT_TASK_ENV: &str = "MINI_HARNESS_PARENT_TASK";
pub const BROKER_DEPTH_ENV: &str = "MINI_HARNESS_DEPTH";
/// Tree-wide limits of the root harness; `0` means unlimited.
pub const MAX_TASKS_ENV: &str = "MINI_HARNESS_BROKER_MAX_TASKS";
pub const MAX_TOKENS_ENV: &str = "MINI_HARNESS_BROKER_MAX_TOKENS";
pub const MAX_CONCURRENT_ENV: &str = "MINI_HARNESS_BROKER_MAX_CONCURRENT";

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

/// A `broker/run` request after token validation and admission.
#[derive(Debug, Clone)]
pub struct ForwardedRun {
    pub spec: SubagentArgs,
    pub workspace_root: PathBuf,
    pub allow_outside: bool,
    pub task_id: u64,
    pub depth: usize,
    pub allowed_tools: Option<Vec<String>>,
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
    #[cfg(unix)]
    pub async fn run_with_allowed(
        &self,
        spec: &SubagentArgs,
        workspace_root: &Path,
        allow_outside: bool,
        depth: usize,
        allowed_tools: Option<&[String]>,
    ) -> Result<(String, TokenUsage), ForwardError> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let stream = tokio::net::UnixStream::connect(&self.sock)
            .await
            .map_err(ForwardError::Unreachable)?;
        let (read, mut write) = stream.into_split();
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "broker/run",
            "params": {
                "token": self.token,
                "parent_task": self.parent_task,
                "depth": depth.max(self.depth),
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
        let mut lines = BufReader::new(read).lines();
        while let Some(line) = lines.next_line().await.map_err(fail)? {
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_u64) != Some(1) {
                continue; // progress notification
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

    #[cfg(not(unix))]
    pub async fn run_with_allowed(
        &self,
        _spec: &SubagentArgs,
        _workspace_root: &Path,
        _allow_outside: bool,
        _depth: usize,
        _allowed_tools: Option<&[String]>,
    ) -> Result<(String, TokenUsage), ForwardError> {
        Err(ForwardError::Unreachable(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "the subagent broker needs Unix domain sockets",
        )))
    }
}

#[cfg(unix)]
pub use server::{BrokerServer, shutdown_root_broker};
#[cfg(unix)]
use server::{root_server, runtime_dir};

#[cfg(not(unix))]
pub fn shutdown_root_broker() {}

/// Environment for a child ACP/MCP process working in `workspace_root` as task `parent_task`.
/// A root harness starts its broker on first use; a nested one passes the root's on.
pub fn child_env(
    guard: &WorkspaceGuard,
    parent_task: Option<u64>,
    depth: usize,
) -> Vec<(String, String)> {
    let mut env = vec![(BROKER_DEPTH_ENV.to_string(), depth.to_string())];
    let (sock, token, parent) = if let Some(c) = BrokerClient::from_env() {
        (
            c.sock.to_string_lossy().into_owned(),
            c.token,
            // Ids of a local fallback broker mean nothing to the root.
            c.parent_task,
        )
    } else {
        #[cfg(unix)]
        match root_server(guard) {
            Ok((sock, token)) => (sock, token, parent_task),
            Err(err) => {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    eprintln!(
                        "[broker] unavailable, nested subagents run locally: {err:#} (check that {} is writable)",
                        runtime_dir().display()
                    );
                });
                return env;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (guard, parent_task);
            return env;
        }
    };
    env.push((SOCK_ENV.to_string(), sock));
    env.push((TOKEN_ENV.to_string(), token));
    if let Some(p) = parent {
        env.push((PARENT_TASK_ENV.to_string(), p.to_string()));
    }
    env
}

#[cfg(unix)]
mod server {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    use anyhow::Context;
    use ring::rand::{SecureRandom, SystemRandom};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::task::JoinHandle;

    use super::*;

    const MAX_REQUEST_BYTES: u64 = 4 * 1024 * 1024;

    pub(super) fn runtime_dir() -> PathBuf {
        match std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
            Some(dir) => PathBuf::from(dir).join("mini_harness"),
            // SAFETY: getuid has no preconditions and cannot fail.
            None => {
                std::env::temp_dir().join(format!("mini_harness-{}", unsafe { libc::getuid() }))
            }
        }
    }

    fn random_hex(bytes: usize) -> anyhow::Result<String> {
        let mut buf = vec![0u8; bytes];
        SystemRandom::new()
            .fill(&mut buf)
            .map_err(|_| anyhow!("system random generator failed"))?;
        Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
    }

    fn prepare_dir(dir: &Path) -> anyhow::Result<()> {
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
        path: PathBuf,
        token: String,
        /// Workspaces handed to children (and whether outside access was granted there);
        /// forwarded runs must stay inside one of them.
        roots: Arc<Mutex<BTreeMap<PathBuf, bool>>>,
    }

    impl Identity {
        fn new(dir: &Path) -> anyhow::Result<Self> {
            prepare_dir(dir)?;
            remove_stale(dir);
            Ok(Self {
                path: dir.join(format!(
                    "broker-{}-{}.sock",
                    std::process::id(),
                    random_hex(4)?
                )),
                token: random_hex(16)?,
                roots: Arc::default(),
            })
        }
    }

    pub struct BrokerServer {
        identity: Identity,
        accept: JoinHandle<()>,
    }

    impl BrokerServer {
        /// Listens in `dir` (made private, mode 0700) on a new socket (mode 0600).
        pub fn start(broker: Arc<Broker>, runner: Runner, dir: &Path) -> anyhow::Result<Self> {
            Self::bind(Identity::new(dir)?, broker, runner)
        }

        fn bind(identity: Identity, broker: Arc<Broker>, runner: Runner) -> anyhow::Result<Self> {
            tokio::runtime::Handle::try_current().context("no async runtime")?;
            let _ = std::fs::remove_file(&identity.path);
            let listener = UnixListener::bind(&identity.path)
                .with_context(|| format!("bind {}", identity.path.display()))?;
            std::fs::set_permissions(&identity.path, std::fs::Permissions::from_mode(0o600))?;
            let shared = identity.clone();
            let accept = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(serve(
                        stream,
                        shared.clone(),
                        Arc::clone(&broker),
                        Arc::clone(&runner),
                    ));
                }
            });
            Ok(Self { identity, accept })
        }

        pub fn path(&self) -> &Path {
            &self.identity.path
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
            let _ = std::fs::remove_file(&self.identity.path);
        }
    }

    static ROOT: Mutex<Option<BrokerServer>> = Mutex::new(None);

    /// Starts (or reuses) this process' broker socket and allows the workspace on it.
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
                None => Identity::new(&runtime_dir())?,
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

    /// Removes the broker socket. Call once on harness exit.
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

    async fn serve(stream: UnixStream, identity: Identity, broker: Arc<Broker>, runner: Runner) {
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut line = String::new();
        if (&mut reader)
            .take(MAX_REQUEST_BYTES)
            .read_line(&mut line)
            .await
            .is_err()
        {
            return;
        }
        let msg: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let work = handle(&msg, &identity, &broker, &runner);
        // The client sends nothing more: any read result means it went away. Dropping `work`
        // then cancels the task and its subtree.
        let mut sink = [0u8; 64];
        let outcome = tokio::select! {
            outcome = work => outcome,
            _ = reader.read(&mut sink) => return,
        };
        let reply = match outcome {
            Ok((result, usage)) => json!({
                "jsonrpc": "2.0", "id": id,
                "result": { "result": result, "usage": usage_to_json(&usage) }
            }),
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
    ) -> anyhow::Result<(String, TokenUsage)> {
        if msg.get("method").and_then(Value::as_str) != Some("broker/run") {
            bail!("unsupported broker method");
        }
        let params = &msg["params"];
        let given = params["token"].as_str().unwrap_or_default();
        if !token_matches(&identity.token, given) {
            bail!(
                "broker token rejected; {TOKEN_ENV} must come from the harness that set {SOCK_ENV}"
            );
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
            Some(val) => Some(
                serde_json::from_value(val.clone()).context("invalid allowed_tools")?,
            ),
        };
        let ticket = broker.admit(params["parent_task"].as_u64(), depth).await?;
        let run = runner(ForwardedRun {
            spec,
            workspace_root: root,
            allow_outside: granted && params["allow_outside"].as_bool() == Some(true),
            task_id: ticket.id(),
            depth: ticket.depth(),
            allowed_tools,
        });
        let cancelled = ticket.cancelled();
        let (result, usage) = tokio::select! {
            out = run => out,
            _ = cancelled => bail!("subagent task was cancelled"),
        };
        ticket.finish(usage).await;
        Ok((result?, usage))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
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
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(fx.server.path()), 0o600);
        assert_eq!(mode(fx.server.path().parent().unwrap()), 0o700);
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
}
