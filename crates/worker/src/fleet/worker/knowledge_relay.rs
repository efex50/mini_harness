use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_agent::tools::knowledge::{KnowledgeFuture, KnowledgeSink};
use harness_core::fleet::proto::{
    KNOWLEDGE_CALL, KnowledgeCallOutcome, KnowledgeCallParams, KnowledgeCallResult,
};
use harness_core::sync::lock_or_recover;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use super::{WorkerLog, WorkerLogTarget};
use crate::rpc::RpcClient;

pub(super) const KNOWLEDGE_CALL_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) type KnowledgePendingMap =
    Arc<Mutex<HashMap<u64, oneshot::Sender<KnowledgeCallOutcome>>>>;

/// Per-task knowledge sink forwarding Middle Manager `knowledge` MCP calls over the worker's
/// [`KNOWLEDGE_CALL`] RPC channel. The server derives `project_id` strictly from `(task_id, ticket)`.
pub(super) struct WorkerKnowledgeSink {
    task_id: String,
    ticket: String,
    outbound_tx: mpsc::UnboundedSender<KnowledgeCallParams>,
    pending: KnowledgePendingMap,
    next_req_id: Arc<AtomicU64>,
    timeout: Duration,
}

struct PendingGuard<'a> {
    pending: &'a KnowledgePendingMap,
    req_id: u64,
    active: bool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut guard = lock_or_recover(self.pending, "knowledge_relay.pending");
            guard.remove(&self.req_id);
        }
    }
}

impl WorkerKnowledgeSink {
    pub(super) fn new(
        task_id: String,
        ticket: String,
        outbound_tx: mpsc::UnboundedSender<KnowledgeCallParams>,
        pending: KnowledgePendingMap,
        next_req_id: Arc<AtomicU64>,
    ) -> Self {
        Self {
            task_id,
            ticket,
            outbound_tx,
            pending,
            next_req_id,
            timeout: KNOWLEDGE_CALL_TIMEOUT,
        }
    }

    pub(super) async fn call_kb(&self, args: Value) -> Result<String, String> {
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut guard = lock_or_recover(&self.pending, "knowledge_relay.pending");
            guard.insert(req_id, resp_tx);
        }
        let mut pending_guard = PendingGuard {
            pending: &self.pending,
            req_id,
            active: true,
        };

        let params = KnowledgeCallParams {
            req_id,
            task_id: self.task_id.clone(),
            ticket: self.ticket.clone(),
            args,
        };
        if self.outbound_tx.send(params).is_err() {
            return Err("knowledge relay is unavailable".to_string());
        }

        match tokio::time::timeout(self.timeout, resp_rx).await {
            Ok(Ok(KnowledgeCallOutcome::Ok { text })) => {
                pending_guard.active = false;
                Ok(text)
            }
            Ok(Ok(KnowledgeCallOutcome::Err { message })) => {
                pending_guard.active = false;
                Err(message)
            }
            Ok(Err(_)) => {
                pending_guard.active = false;
                Err("knowledge relay channel closed".to_string())
            }
            Err(_) => Err("knowledge call timed out".to_string()),
        }
    }
}

impl KnowledgeSink for WorkerKnowledgeSink {
    fn call(&self, args: Value) -> KnowledgeFuture<'_> {
        Box::pin(self.call_kb(args))
    }
}

pub(super) fn resolve_knowledge_result(pending: &KnowledgePendingMap, result: KnowledgeCallResult) {
    let tx = {
        let mut guard = lock_or_recover(pending, "knowledge_relay.pending");
        guard.remove(&result.req_id)
    };
    if let Some(tx) = tx {
        let _ = tx.send(result.outcome);
    }
}

pub(super) fn fail_knowledge_request(pending: &KnowledgePendingMap, req_id: u64, msg: &str) {
    resolve_knowledge_result(
        pending,
        KnowledgeCallResult {
            req_id,
            outcome: KnowledgeCallOutcome::Err {
                message: msg.to_string(),
            },
        },
    );
}

pub(super) fn clear_knowledge_pending(pending: &KnowledgePendingMap) {
    let mut guard = lock_or_recover(pending, "knowledge_relay.pending");
    for (_, tx) in guard.drain() {
        let _ = tx.send(KnowledgeCallOutcome::Err {
            message: "worker disconnected".to_string(),
        });
    }
}

pub(super) async fn dispatch_knowledge_call(
    rpc: &RpcClient,
    pending: &KnowledgePendingMap,
    log: &WorkerLog,
    params: KnowledgeCallParams,
) {
    let req_id = params.req_id;
    let payload = match serde_json::to_value(&params) {
        Ok(v) => v,
        Err(err) => {
            wlog!(log, warn: "failed to serialize KnowledgeCallParams: {err}");
            fail_knowledge_request(pending, req_id, "failed to serialize knowledge call");
            return;
        }
    };
    match tokio::time::timeout(KNOWLEDGE_CALL_TIMEOUT, rpc.request(KNOWLEDGE_CALL, payload)).await {
        Ok(Ok(val)) => match serde_json::from_value::<KnowledgeCallResult>(val) {
            Ok(result) if result.req_id == req_id => {
                resolve_knowledge_result(pending, result);
            }
            Ok(result) => {
                wlog!(
                    log,
                    warn: "mismatched KnowledgeCallResult req_id (expected {req_id}, got {})",
                    result.req_id
                );
                fail_knowledge_request(pending, req_id, "mismatched knowledge response id");
            }
            Err(err) => {
                wlog!(log, warn: "invalid KnowledgeCallResult from server: {err}");
                fail_knowledge_request(pending, req_id, "invalid knowledge response from server");
            }
        },
        Ok(Err(err)) => {
            wlog!(log, warn: "fleet/knowledge_call RPC failed: {err:#}");
            fail_knowledge_request(pending, req_id, "knowledge call RPC failed");
        }
        Err(_) => {
            fail_knowledge_request(pending, req_id, "knowledge call timed out");
        }
    }
}
