use anyhow::Context;

use super::*;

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
/// Executes forwarded runs; the root uses [`super::super::subagent::run_forwarded`].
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

pub(super) fn usage_to_json(u: &TokenUsage) -> Value {
    json!({
        "input": u.input,
        "output": u.output,
        "cache_read": u.cached_read,
        "cache_write": u.cached_write,
        "thought": u.thought,
    })
}

pub(super) fn usage_from_json(v: &Value) -> TokenUsage {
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
pub(super) const MAX_RESPONSE_LINE_BYTES: usize = 16 * 1024 * 1024;

pub(super) async fn read_capped_line<R: tokio::io::AsyncBufRead + Unpin>(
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
pub(super) async fn run_client_io<R, W>(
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

    let parent_account = crate::accounts::current_parent_account();
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "broker/run",
        "params": {
            "token": client.token,
            "parent_task": client.parent_task,
            "parent_account": parent_account,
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
    /// Sends a queued, steer, or interrupt message to a forwarded subagent task on the root broker.
    pub async fn send_message(
        &self,
        task_id: u64,
        from: &str,
        mode: &str,
        prompt: &str,
    ) -> anyhow::Result<(u64, usize)> {
        let (id, queued, _) = self
            .send_message_with_mode(task_id, from, mode, prompt)
            .await?;
        Ok((id, queued))
    }

    pub(crate) async fn send_message_with_mode(
        &self,
        task_id: u64,
        from: &str,
        mode: &str,
        prompt: &str,
    ) -> anyhow::Result<(u64, usize, Option<String>)> {
        #[cfg(unix)]
        {
            let stream = tokio::net::UnixStream::connect(&self.sock)
                .await
                .with_context(|| format!("connect broker {}", self.sock.display()))?;
            let (read, write) = stream.into_split();
            send_message_io(read, write, self, task_id, from, mode, prompt).await
        }
        #[cfg(not(unix))]
        {
            self.send_message_tcp(task_id, from, mode, prompt).await
        }
    }

    #[cfg_attr(all(unix, not(test)), allow(dead_code))]
    pub(crate) async fn send_message_tcp(
        &self,
        task_id: u64,
        from: &str,
        mode: &str,
        prompt: &str,
    ) -> anyhow::Result<(u64, usize, Option<String>)> {
        let addr_raw = self.sock.to_string_lossy();
        let addr: std::net::SocketAddr = addr_raw
            .trim()
            .parse()
            .with_context(|| format!("invalid broker TCP address `{addr_raw}`"))?;
        if !addr.ip().is_loopback() {
            bail!("refusing non-loopback broker address `{addr}`");
        }
        let stream = tokio::net::TcpStream::connect(addr)
            .await
            .with_context(|| format!("connect broker {addr}"))?;
        let _ = stream.set_nodelay(true);
        let (read, write) = stream.into_split();
        send_message_io(read, write, self, task_id, from, mode, prompt).await
    }
}

pub(super) async fn send_message_io<R, W>(
    read: R,
    mut write: W,
    client: &BrokerClient,
    task_id: u64,
    from: &str,
    mode: &str,
    prompt: &str,
) -> anyhow::Result<(u64, usize, Option<String>)>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncWriteExt, BufReader};

    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "broker/message",
        "params": {
            "token": client.token,
            "task_id": task_id,
            "caller_task": client.parent_task,
            "from": from,
            "mode": mode,
            "prompt": prompt,
        }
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
        let msg_id = msg["result"]["msg_id"].as_u64().unwrap_or(0);
        let queued = msg["result"]["queued"].as_u64().unwrap_or(0) as usize;
        let delivered = msg["result"]["mode"].as_str().map(str::to_owned);
        return Ok((msg_id, queued, delivered));
    }
    bail!("subagent broker closed the connection before replying")
}

pub(super) async fn escalate_io<R, W>(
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
