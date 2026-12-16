use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::fleet::redact::redact_secrets;
use crate::sync::lock_or_recover;

/// JSON-RPC 2.0 request/response identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcId {
    Number(i64),
    String(String),
}

impl fmt::Display for RpcId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RpcId::Number(n) => write!(f, "{n}"),
            RpcId::String(s) => write!(f, "{s}"),
        }
    }
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Builds a JSON-RPC 2.0 success response, echoing the supplied ID.
pub fn rpc_result(id: &Value, result: Value) -> Value {
    Value::Object(Map::from_iter([
        ("jsonrpc".into(), Value::String("2.0".into())),
        ("id".into(), id.clone()),
        ("result".into(), result),
    ]))
}

/// Builds a JSON-RPC 2.0 error response with a code and message.
pub fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}

fn rpc_notification(method: &str, params: Value) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
}

/// Outgoing tool call for the MCP proxy bridge.
pub struct BridgeToolCall<'a> {
    pub name: &'a str,
    pub arguments: &'a Value,
}

impl BridgeToolCall<'_> {
    pub const METHOD: &'static str = "harness/tool_call";

    pub fn params(&self) -> Value {
        serde_json::json!({ "name": self.name, "arguments": self.arguments })
    }
}

/// Single-use handle for replying to an incoming JSON-RPC request.
#[derive(Debug)]
pub struct RpcResponder {
    id: RpcId,
    writer_tx: mpsc::UnboundedSender<String>,
}

impl RpcResponder {
    /// Sends a successful JSON-RPC 2.0 result response for this request.
    pub async fn ok(self, result: Value) -> anyhow::Result<()> {
        let payload = rpc_result(&serde_json::json!(self.id), result);
        let line = serde_json::to_string(&payload)?;
        self.writer_tx
            .send(line)
            .map_err(|_| anyhow::anyhow!("RPC writer channel closed"))?;
        Ok(())
    }

    /// Sends a JSON-RPC 2.0 error response for this request.
    pub async fn err(self, code: i64, message: impl Into<String>) -> anyhow::Result<()> {
        let message = message.into();
        let payload = rpc_error(&serde_json::json!(self.id), code, &message);
        let line = serde_json::to_string(&payload)?;
        self.writer_tx
            .send(line)
            .map_err(|_| anyhow::anyhow!("RPC writer channel closed"))?;
        Ok(())
    }

    /// Returns the request's JSON-RPC identifier.
    pub fn id(&self) -> &RpcId {
        &self.id
    }
}

/// An incoming JSON-RPC 2.0 request requiring a response via `responder`.
#[derive(Debug)]
pub struct IncomingRequest {
    pub id: RpcId,
    pub method: String,
    pub params: Value,
    pub responder: RpcResponder,
}

/// An incoming JSON-RPC 2.0 notification without a response identifier.
#[derive(Debug, Clone)]
pub struct IncomingNotification {
    pub method: String,
    pub params: Value,
}

type PendingMap = Arc<Mutex<HashMap<RpcId, oneshot::Sender<Result<Value, RpcError>>>>>;

#[derive(Debug)]
struct RpcShutdown {
    reader_task: Mutex<Option<JoinHandle<()>>>,
    writer_task: Mutex<Option<JoinHandle<()>>>,
    pending: PendingMap,
    closed: Arc<AtomicBool>,
}

impl RpcShutdown {
    fn fail_pending(&self) {
        let mut guard = lock_or_recover(&self.pending, "rpc.pending");
        self.closed.store(true, Ordering::SeqCst);
        for (_, tx) in guard.drain() {
            let _ = tx.send(Err(RpcError {
                code: -32000,
                message: "RPC connection closed (EOF)".to_string(),
                data: None,
            }));
        }
    }

    fn abort_all(&self) -> (Option<JoinHandle<()>>, Option<JoinHandle<()>>) {
        let reader = lock_or_recover(&self.reader_task, "rpc.reader_task").take();
        let writer = lock_or_recover(&self.writer_task, "rpc.writer_task").take();
        if let Some(ref handle) = reader {
            handle.abort();
        }
        if let Some(ref handle) = writer {
            handle.abort();
        }
        self.fail_pending();
        (reader, writer)
    }
}

impl Drop for RpcShutdown {
    fn drop(&mut self) {
        // Abort the reader task so its cloned `writer_tx` is dropped immediately.
        // Leave the writer task to flush any already-queued notifications before closing
        // once all `writer_tx` senders drop.
        if let Some(reader) = lock_or_recover(&self.reader_task, "rpc.reader_task").take() {
            reader.abort();
        }
        self.fail_pending();
    }
}

/// Bidirectional JSON-RPC 2.0 client/peer over newline-delimited JSON.
#[derive(Debug, Clone)]
pub struct RpcClient {
    writer_tx: mpsc::UnboundedSender<String>,
    pending: PendingMap,
    next_id: Arc<AtomicI64>,
    closed: Arc<AtomicBool>,
    shutdown: Arc<RpcShutdown>,
}

/// Formats a JSON-RPC error without duplicating an `RPC error -NNNNN:` prefix that is
/// already present in the peer's message (workers can forward errors verbatim).
/// Secrets in the peer's message are redacted.
pub fn format_rpc_error(code: i64, message: &str) -> String {
    let prefix = format!("RPC error {code}: ");
    let mut rest = message.trim_start();
    while let Some(stripped) = rest.strip_prefix(&prefix) {
        rest = stripped;
    }
    redact_secrets(&format!("{prefix}{rest}"))
}

impl RpcClient {
    /// Spawns background reader and writer tasks for an NDJSON JSON-RPC 2.0 stream.
    pub fn spawn<R, W>(
        reader: R,
        writer: W,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<IncomingRequest>,
        mpsc::UnboundedReceiver<IncomingNotification>,
    )
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::spawn_with_limit(reader, writer, usize::MAX)
    }

    /// Spawns background reader and writer tasks for an NDJSON JSON-RPC 2.0 stream,
    /// closing the connection cleanly if any incoming line exceeds `max_line_bytes`.
    pub fn spawn_with_limit<R, W>(
        reader: R,
        mut writer: W,
        max_line_bytes: usize,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<IncomingRequest>,
        mpsc::UnboundedReceiver<IncomingNotification>,
    )
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<String>();
        let (req_tx, req_rx) = mpsc::unbounded_channel::<IncomingRequest>();
        let (notif_tx, notif_rx) = mpsc::unbounded_channel::<IncomingNotification>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));

        let writer_task = tokio::spawn(async move {
            while let Some(line) = writer_rx.recv().await {
                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if writer.write_all(b"\n").await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
            let _ = writer.shutdown().await;
        });

        let pending_reader = Arc::clone(&pending);
        let closed_reader = Arc::clone(&closed);
        let writer_tx_reader = writer_tx.clone();
        let reader_task = tokio::spawn(async move {
            let mut buf_reader = BufReader::new(reader);
            loop {
                match crate::fleet::proto::read_line_capped(&mut buf_reader, max_line_bytes).await {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let value: Value = match serde_json::from_str(trimmed) {
                            Ok(v) => v,
                            Err(err) => {
                                tracing::warn!(target: "mh::rpc", "ignoring unparseable JSON line: {err}");
                                if !crate::console::owned() {
                                    eprintln!("[rpc] ignoring unparseable JSON line: {err}");
                                }
                                continue;
                            }
                        };
                        dispatch_incoming_value(
                            value,
                            &writer_tx_reader,
                            &req_tx,
                            &notif_tx,
                            &pending_reader,
                        );
                    }
                    Ok(None) => break,
                    Err(err) => {
                        tracing::error!(target: "mh::rpc", "reader error: {err}");
                        if !crate::console::owned() {
                            eprintln!("[rpc] reader error: {err}");
                        }
                        break;
                    }
                }
            }

            let mut guard = lock_or_recover(&pending_reader, "rpc.pending");
            closed_reader.store(true, Ordering::SeqCst);
            for (_, tx) in guard.drain() {
                let _ = tx.send(Err(RpcError {
                    code: -32000,
                    message: "RPC connection closed (EOF)".to_string(),
                    data: None,
                }));
            }
        });

        let shutdown = Arc::new(RpcShutdown {
            reader_task: Mutex::new(Some(reader_task)),
            writer_task: Mutex::new(Some(writer_task)),
            pending: Arc::clone(&pending),
            closed: Arc::clone(&closed),
        });

        let client = Self {
            writer_tx,
            pending,
            next_id: Arc::new(AtomicI64::new(1)),
            closed,
            shutdown,
        };
        (client, req_rx, notif_rx)
    }

    /// Immediately aborts the background reader/writer tasks and fails any pending requests.
    ///
    /// This drops both stream halves promptly so remote TCP/TLS peers observe EOF without
    /// waiting for idle timeouts.
    pub fn close(&self) {
        let _ = self.shutdown.abort_all();
    }

    /// Aborts the background reader/writer tasks and awaits their exit so the underlying
    /// transport halves are guaranteed dropped before returning.
    pub async fn close_and_wait(&self) {
        let (reader, writer) = self.shutdown.abort_all();
        if let Some(handle) = reader {
            let _ = handle.await;
        }
        if let Some(handle) = writer {
            let _ = handle.await;
        }
    }

    /// Sends a JSON-RPC 2.0 request and awaits its response.
    pub async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let id = RpcId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = lock_or_recover(&self.pending, "rpc.pending");
            if self.closed.load(Ordering::SeqCst) {
                anyhow::bail!("RPC connection closed (EOF)");
            }
            guard.insert(id.clone(), tx);
        }

        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        if let Err(err) = self.send_raw(payload).await {
            let mut guard = lock_or_recover(&self.pending, "rpc.pending");
            guard.remove(&id);
            return Err(err);
        }

        match rx.await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(rpc_err)) => Err(anyhow::anyhow!(
                "{}",
                format_rpc_error(rpc_err.code, &rpc_err.message)
            )),
            Err(_) => Err(anyhow::anyhow!("RPC connection closed (EOF)")),
        }
    }

    /// Sends a JSON-RPC 2.0 notification (without an `id`).
    pub async fn notify(&self, method: &str, params: Value) -> anyhow::Result<()> {
        let payload = rpc_notification(method, params);
        self.send_raw(payload).await
    }

    /// Synchronously queues a JSON-RPC 2.0 notification (without an `id`).
    pub fn notify_sync(&self, method: &str, params: Value) -> anyhow::Result<()> {
        let payload = rpc_notification(method, params);
        let line = serde_json::to_string(&payload)?;
        self.writer_tx
            .send(line)
            .map_err(|_| anyhow::anyhow!("RPC writer channel closed"))?;
        Ok(())
    }

    /// Serializes a JSON value as a single line and queues it for writing.
    pub async fn send_raw(&self, value: Value) -> anyhow::Result<()> {
        let line = serde_json::to_string(&value)?;
        self.writer_tx
            .send(line)
            .map_err(|_| anyhow::anyhow!("RPC writer channel closed"))?;
        Ok(())
    }
}

fn dispatch_incoming_value(
    value: Value,
    writer_tx: &mpsc::UnboundedSender<String>,
    req_tx: &mpsc::UnboundedSender<IncomingRequest>,
    notif_tx: &mpsc::UnboundedSender<IncomingNotification>,
    pending: &PendingMap,
) {
    if let Some(method) = value.get("method").and_then(|v| v.as_str()) {
        let params = value.get("params").cloned().unwrap_or(Value::Null);
        let non_null_id = value.get("id").filter(|id| !id.is_null());
        if let Some(id_val) = non_null_id {
            match serde_json::from_value::<RpcId>(id_val.clone()) {
                Ok(id) => {
                    let responder = RpcResponder {
                        id: id.clone(),
                        writer_tx: writer_tx.clone(),
                    };
                    let _ = req_tx.send(IncomingRequest {
                        id,
                        method: method.to_string(),
                        params,
                        responder,
                    });
                }
                Err(err) => {
                    tracing::warn!(target: "mh::rpc", "ignoring request with invalid id {id_val}: {err}");
                    if !crate::console::owned() {
                        eprintln!("[rpc] ignoring request with invalid id {id_val}: {err}");
                    }
                }
            }
        } else {
            let _ = notif_tx.send(IncomingNotification {
                method: method.to_string(),
                params,
            });
        }
        return;
    }

    let has_result_or_error = value.get("result").is_some() || value.get("error").is_some();
    if !has_result_or_error {
        return;
    }
    if let Some(id_val) = value.get("id").filter(|id| !id.is_null()) {
        let Ok(id) = serde_json::from_value::<RpcId>(id_val.clone()) else {
            tracing::warn!(target: "mh::rpc", "ignoring response with invalid id {id_val}");
            if !crate::console::owned() {
                eprintln!("[rpc] ignoring response with invalid id {id_val}");
            }
            return;
        };
        let tx = {
            let mut guard = lock_or_recover(pending, "rpc.pending");
            guard.remove(&id)
        };
        if let Some(tx) = tx {
            if let Some(err_val) = value.get("error").filter(|v| !v.is_null()) {
                let rpc_err =
                    serde_json::from_value::<RpcError>(err_val.clone()).unwrap_or_else(|_| {
                        RpcError {
                            code: -32603,
                            message: err_val.to_string(),
                            data: None,
                        }
                    });
                let _ = tx.send(Err(rpc_err));
            } else {
                let result = value.get("result").cloned().unwrap_or(Value::Null);
                let _ = tx.send(Ok(result));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rpc_id_display_and_serde() {
        let num = RpcId::Number(42);
        let text = RpcId::String("req-1".to_string());
        assert_eq!(num.to_string(), "42");
        assert_eq!(text.to_string(), "req-1");
        assert_eq!(serde_json::to_string(&num).unwrap(), "42");
        assert_eq!(serde_json::to_string(&text).unwrap(), "\"req-1\"");
    }

    #[test]
    fn envelopes_preserve_ids_and_fields() {
        for id in [Value::Null, json!(42), json!("req-1"), json!({"key": [1]})] {
            assert_eq!(
                rpc_result(&id, json!({ "value": 1 })),
                json!({ "jsonrpc": "2.0", "id": id, "result": { "value": 1 } })
            );
            assert_eq!(
                rpc_error(&id, -32601, "Method not found"),
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "Method not found" }
                })
            );
        }
        assert_eq!(
            rpc_notification("event", Value::Null),
            json!({ "jsonrpc": "2.0", "method": "event", "params": null })
        );
    }

    #[tokio::test]
    async fn concurrent_requests_and_reverse_requests() {
        let (a_stream, b_stream) = tokio::io::duplex(4096);
        let (a_read, a_write) = tokio::io::split(a_stream);
        let (b_read, b_write) = tokio::io::split(b_stream);

        let (client_a, mut req_a, mut notif_a) = RpcClient::spawn(a_read, a_write);
        let (client_b, mut req_b, mut notif_b) = RpcClient::spawn(b_read, b_write);

        // Peer B handles incoming requests out of order and also issues a reverse request.
        let b_handler = tokio::spawn(async move {
            let first = req_b.recv().await.unwrap();
            let second = req_b.recv().await.unwrap();

            // Reply to second first (testing concurrent out-of-order responses).
            assert_eq!(second.method, "fail_me");
            second.responder.err(-32001, "boom").await.unwrap();

            assert_eq!(first.method, "echo");
            first
                .responder
                .ok(json!({ "echoed": first.params }))
                .await
                .unwrap();

            // Reverse request from B -> A.
            let rev = client_b
                .request("reverse/ping", json!({ "n": 7 }))
                .await
                .unwrap();
            assert_eq!(rev, json!({ "pong": 7 }));

            // Notification A -> B.
            let n = notif_b.recv().await.unwrap();
            assert_eq!(n.method, "status/update");
            assert_eq!(n.params, json!({ "ok": true }));
        });

        let a_handler = tokio::spawn(async move {
            let req = req_a.recv().await.unwrap();
            assert_eq!(req.method, "reverse/ping");
            assert_eq!(req.responder.id(), &RpcId::Number(1));
            req.responder
                .ok(json!({ "pong": req.params["n"] }))
                .await
                .unwrap();

            // Notification B -> A (none sent here; ensure channel stays valid until closed).
            let _ = notif_a.try_recv();
        });

        let (res1, res2) = tokio::join!(
            client_a.request("echo", json!({ "msg": "hi" })),
            client_a.request("fail_me", Value::Null),
        );

        assert_eq!(res1.unwrap(), json!({ "echoed": { "msg": "hi" } }));
        let err_msg = res2.unwrap_err().to_string();
        assert!(err_msg.contains("RPC error -32001: boom"), "got {err_msg}");

        client_a
            .notify("status/update", json!({ "ok": true }))
            .await
            .unwrap();

        b_handler.await.unwrap();
        a_handler.await.unwrap();
    }

    #[tokio::test]
    async fn eof_fails_pending_and_subsequent_requests() {
        use tokio::io::AsyncBufReadExt;
        let (a_stream, mut b_stream) = tokio::io::duplex(1024);
        let (a_read, a_write) = tokio::io::split(a_stream);

        let (client_a, _req_a, _notif_a) = RpcClient::spawn(a_read, a_write);

        let a_clone = client_a.clone();
        let req_fut = tokio::spawn(async move { a_clone.request("slow", json!({})).await });

        // Wait until the raw peer receives the request line, then drop the peer stream to trigger EOF.
        let mut b_reader = BufReader::new(&mut b_stream);
        let mut line = String::new();
        let n = b_reader.read_line(&mut line).await.unwrap();
        assert!(n > 0);
        drop(b_reader);
        drop(b_stream);

        let res = req_fut.await.unwrap();
        let err = res.unwrap_err().to_string();
        assert!(err.contains("EOF"), "expected EOF error, got {err}");

        // Subsequent request after EOF must also fail immediately rather than hang.
        let after = client_a.request("after_eof", Value::Null).await;
        assert!(after.is_err());
    }

    #[tokio::test]
    async fn skips_blank_and_unparseable_lines() {
        let (a_stream, mut b_stream) = tokio::io::duplex(1024);
        let (a_read, a_write) = tokio::io::split(a_stream);
        let (_client_a, _req_a, mut notif_a) = RpcClient::spawn(a_read, a_write);

        use tokio::io::AsyncWriteExt;
        b_stream
            .write_all(
                b"\n   \nnot-json\n{\"jsonrpc\":\"2.0\",\"method\":\"hi\",\"params\":{\"x\":1}}\n",
            )
            .await
            .unwrap();
        b_stream.flush().await.unwrap();

        let notif = notif_a.recv().await.unwrap();
        assert_eq!(notif.method, "hi");
        assert_eq!(notif.params, json!({ "x": 1 }));
    }

    #[tokio::test]
    async fn spawn_with_limit_closes_on_oversized_line() {
        let (a_stream, mut b_stream) = tokio::io::duplex(1024);
        let (a_read, a_write) = tokio::io::split(a_stream);
        let (client_a, _req_a, mut notif_a) = RpcClient::spawn_with_limit(a_read, a_write, 64);

        use tokio::io::AsyncWriteExt;
        let huge = format!(
            "{{\"jsonrpc\":\"2.0\",\"method\":\"big\",\"params\":\"{}\"}}\n",
            "x".repeat(100)
        );
        b_stream.write_all(huge.as_bytes()).await.unwrap();
        b_stream.flush().await.unwrap();

        assert!(notif_a.recv().await.is_none());
        assert!(client_a.request("after_limit", Value::Null).await.is_err());
    }

    #[test]
    fn rpc_error_message_is_redacted() {
        assert_eq!(
            format_rpc_error(-32000, "bad token mht_0123456789abcdef"),
            "RPC error -32000: bad token [REDACTED]"
        );
    }

    #[test]
    fn rpc_error_prefix_is_not_duplicated() {
        assert_eq!(
            format_rpc_error(-32602, "target exists"),
            "RPC error -32602: target exists"
        );
        assert_eq!(
            format_rpc_error(-32602, "RPC error -32602: target exists"),
            "RPC error -32602: target exists"
        );
        assert_eq!(
            format_rpc_error(-32602, "RPC error -32602: RPC error -32602: target exists"),
            "RPC error -32602: target exists"
        );
        // A different code stays visible rather than being silently dropped.
        assert_eq!(
            format_rpc_error(-32602, "RPC error -32009: target exists"),
            "RPC error -32602: RPC error -32009: target exists"
        );
    }

    #[tokio::test]
    async fn dropping_rpc_client_flushes_notify_and_closes_peer_stream() {
        use tokio::io::AsyncBufReadExt;

        let (a_stream, b_stream) = tokio::io::duplex(4096);
        let (a_read, a_write) = tokio::io::split(a_stream);
        let (client_a, _req_a, _notif_a) = RpcClient::spawn(a_read, a_write);

        client_a
            .notify("bye", json!({ "ok": true }))
            .await
            .expect("notify queued");
        drop(client_a);

        let mut peer_reader = tokio::io::BufReader::new(b_stream);
        let mut first_line = String::new();
        let n = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            peer_reader.read_line(&mut first_line),
        )
        .await
        .expect("notify delivered promptly")
        .expect("read line");
        assert!(n > 0);
        assert!(first_line.contains("\"bye\""), "got: {first_line}");

        let mut eof_line = String::new();
        let eof = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            peer_reader.read_line(&mut eof_line),
        )
        .await
        .expect("peer must observe EOF after RpcClient drop")
        .expect("read eof");
        assert_eq!(eof, 0, "expected EOF, got: {eof_line}");
    }

    #[tokio::test]
    async fn close_and_wait_immediately_closes_transport_even_with_open_clone() {
        use tokio::io::AsyncBufReadExt;

        let (a_stream, b_stream) = tokio::io::duplex(4096);
        let (a_read, a_write) = tokio::io::split(a_stream);
        let (client_a, _req_a, _notif_a) = RpcClient::spawn(a_read, a_write);
        let _clone = client_a.clone();

        client_a.close_and_wait().await;

        let mut peer_reader = tokio::io::BufReader::new(b_stream);
        let mut eof_line = String::new();
        let eof = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            peer_reader.read_line(&mut eof_line),
        )
        .await
        .expect("peer must observe EOF immediately after close_and_wait")
        .expect("read eof");
        assert_eq!(eof, 0, "expected EOF, got: {eof_line}");
        assert!(client_a.request("after_close", Value::Null).await.is_err());
    }

    #[tokio::test]
    async fn peer_closes_then_client_teardown_completes_within_timeout() {
        use std::pin::Pin;
        use std::task::{Context, Poll};
        use tokio::io::{AsyncBufReadExt, AsyncWrite};

        struct StalledShutdownWriter;
        impl AsyncWrite for StalledShutdownWriter {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Poll::Ready(Ok(buf.len()))
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Pending
            }
        }

        // 1. Peer closes its side with an open RpcClient clone and pending request ->
        // pending fails with EOF and close/close_and_wait complete promptly.
        let (a_stream, mut b_stream) = tokio::io::duplex(4096);
        let (a_read, a_write) = tokio::io::split(a_stream);
        let (client_a, _req_a, _notif_a) = RpcClient::spawn(a_read, a_write);
        let clone = client_a.clone();
        let req_fut = tokio::spawn({
            let c = client_a.clone();
            async move { c.request("slow", Value::Null).await }
        });

        let mut b_reader = BufReader::new(&mut b_stream);
        let mut line = String::new();
        assert!(b_reader.read_line(&mut line).await.unwrap() > 0);
        drop(b_reader);
        drop(b_stream);

        let err = tokio::time::timeout(std::time::Duration::from_secs(2), req_fut)
            .await
            .expect("pending request must fail promptly on peer EOF")
            .unwrap()
            .unwrap_err()
            .to_string();
        assert!(err.contains("EOF"), "expected EOF error, got {err}");

        tokio::time::timeout(std::time::Duration::from_secs(2), client_a.close_and_wait())
            .await
            .expect("close_and_wait must complete promptly after peer closes");
        assert!(clone.request("after_close", Value::Null).await.is_err());

        // 2. Even if writer.shutdown() would hang forever, close_and_wait aborts the writer task.
        let (c_stream, p_stream) = tokio::io::duplex(1024);
        let (c_read, _c_write) = tokio::io::split(c_stream);
        let (stalled_client, _req_s, _notif_s) = RpcClient::spawn(c_read, StalledShutdownWriter);
        drop(p_stream);
        stalled_client.notify("bye", json!({})).await.unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            stalled_client.close_and_wait(),
        )
        .await
        .expect("close_and_wait must abort a stalled writer.shutdown()");
    }
}
