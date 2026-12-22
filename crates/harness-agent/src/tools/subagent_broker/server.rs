use std::time::Duration;

use anyhow::Context;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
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
        None => std::env::temp_dir().join(format!("mini_harness-{}", unsafe { libc::getuid() })),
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
        .or_else(|_| std::net::TcpListener::bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0))))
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
        let runner: Runner = Arc::new(|run| Box::pin(crate::tools::subagent::run_forwarded(run)));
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

async fn serve<R, W>(read: R, mut write: W, identity: Identity, broker: Arc<Broker>, runner: Runner)
where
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
    if !matches!(
        method,
        Some("broker/run" | "broker/escalate" | "broker/message")
    ) {
        bail!("unsupported broker method");
    }
    let params = &msg["params"];
    let given = params["token"].as_str().unwrap_or_default();
    if !token_matches(&identity.token, given) {
        bail!("broker token rejected; {TOKEN_ENV} must come from the harness that set {SOCK_ENV}");
    }
    if method == Some("broker/message") {
        let task_id = params["task_id"]
            .as_u64()
            .filter(|&id| id > 0)
            .context("missing or invalid task_id")?;
        let caller_task = params["caller_task"].as_u64().filter(|&id| id > 0);
        let from = params["from"].as_str().unwrap_or("parent");
        let mode =
            crate::tools::inbox::MessageMode::parse(params["mode"].as_str().unwrap_or("queue"))?;
        let prompt = params["prompt"].as_str().unwrap_or("");
        let (msg_id, queued, delivered) =
            broker.deliver_inbox_message(task_id, caller_task, from, mode, prompt)?;
        return Ok(json!({ "msg_id": msg_id, "queued": queued, "mode": delivered.as_str() }));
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
                bug_sink: None,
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
        Some(val) => Some(serde_json::from_value(val.clone()).context("invalid allowed_tools")?),
    };
    let parent_account = params["parent_account"]
        .as_str()
        .map(str::trim)
        .filter(|s| crate::accounts::validate_name(s).is_ok())
        .map(str::to_string);
    let ticket = broker.admit(params["parent_task"].as_u64(), depth).await?;
    let run = crate::accounts::with_parent_account(
        parent_account,
        crate::tools::tg_reply::with_tg_reply(
            None,
            crate::tools::knowledge::with_knowledge_sink(
                None,
                crate::tools::inbox::with_inbox(
                    None,
                    runner(ForwardedRun {
                        spec,
                        workspace_root: root,
                        allow_outside: granted && params["allow_outside"].as_bool() == Some(true),
                        task_id: ticket.id(),
                        depth: ticket.depth(),
                        allowed_tools,
                        progress_tx: Some(progress_tx),
                    }),
                ),
            ),
        ),
    );
    let cancelled = ticket.cancelled();
    let (result, usage) = tokio::select! {
        out = run => out,
        _ = cancelled => bail!("subagent task was cancelled"),
    };
    ticket.finish(usage).await;
    Ok(json!({ "result": result?, "usage": usage_to_json(&usage) }))
}
