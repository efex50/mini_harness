use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_agent::tools::tg_reply::{TgReplyFuture, TgReplySink};
use harness_core::fleet::proto::{
    OriginRef, TG_SEND, TgSendError, TgSendOutcome, TgSendParams, TgSendResult,
};
use harness_core::sync::lock_or_recover;
use tokio::sync::{mpsc, oneshot};

use super::{WorkerLog, WorkerLogTarget};
use crate::rpc::RpcClient;

pub(super) const TG_SEND_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) type TgPendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<TgSendOutcome>>>>;

/// Per-task Telegram reply sink forwarding `tg_reply` calls over the worker's `TG_SEND` RPC channel.
pub(super) struct WorkerTgSink {
    origin: OriginRef,
    outbound_tx: mpsc::UnboundedSender<TgSendParams>,
    pending: TgPendingMap,
    next_req_id: Arc<AtomicU64>,
    timeout: Duration,
}

struct PendingGuard<'a> {
    pending: &'a TgPendingMap,
    req_id: u64,
    active: bool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut guard = lock_or_recover(self.pending, "tg_relay.pending");
            guard.remove(&self.req_id);
        }
    }
}

impl WorkerTgSink {
    pub(super) fn new(
        origin: OriginRef,
        outbound_tx: mpsc::UnboundedSender<TgSendParams>,
        pending: TgPendingMap,
        next_req_id: Arc<AtomicU64>,
    ) -> Self {
        Self {
            origin,
            outbound_tx,
            pending,
            next_req_id,
            timeout: TG_SEND_TIMEOUT,
        }
    }

    #[cfg(test)]
    pub(super) fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub(super) async fn send_text(&self, text: String) -> Result<(), TgSendError> {
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut guard = lock_or_recover(&self.pending, "tg_relay.pending");
            guard.insert(req_id, resp_tx);
        }
        let mut pending_guard = PendingGuard {
            pending: &self.pending,
            req_id,
            active: true,
        };

        let params = TgSendParams {
            req_id,
            origin: self.origin.clone(),
            text,
        };
        if self.outbound_tx.send(params).is_err() {
            return Err(TgSendError::Unavailable);
        }

        match tokio::time::timeout(self.timeout, resp_rx).await {
            Ok(Ok(TgSendOutcome::Sent)) => {
                pending_guard.active = false;
                Ok(())
            }
            Ok(Ok(TgSendOutcome::Denied { reason })) => {
                pending_guard.active = false;
                Err(reason)
            }
            Ok(Err(_)) => {
                pending_guard.active = false;
                Err(TgSendError::Unavailable)
            }
            Err(_) => Err(TgSendError::Unavailable),
        }
    }
}

impl TgReplySink for WorkerTgSink {
    fn send(&self, text: String) -> TgReplyFuture<'_> {
        Box::pin(self.send_text(text))
    }
}

pub(super) fn resolve_tg_result(pending: &TgPendingMap, result: TgSendResult) {
    let tx = {
        let mut guard = lock_or_recover(pending, "tg_relay.pending");
        guard.remove(&result.req_id)
    };
    if let Some(tx) = tx {
        let _ = tx.send(result.outcome);
    }
}

pub(super) fn fail_tg_request(pending: &TgPendingMap, req_id: u64) {
    resolve_tg_result(
        pending,
        TgSendResult {
            req_id,
            outcome: TgSendOutcome::Denied {
                reason: TgSendError::Unavailable,
            },
        },
    );
}

pub(super) fn clear_tg_pending(pending: &TgPendingMap) {
    let mut guard = lock_or_recover(pending, "tg_relay.pending");
    for (_, tx) in guard.drain() {
        let _ = tx.send(TgSendOutcome::Denied {
            reason: TgSendError::Unavailable,
        });
    }
}

pub(super) async fn dispatch_tg_send(
    rpc: &RpcClient,
    pending: &TgPendingMap,
    log: &WorkerLog,
    params: TgSendParams,
) {
    let req_id = params.req_id;
    let payload = match serde_json::to_value(&params) {
        Ok(v) => v,
        Err(err) => {
            wlog!(log, warn: "failed to serialize TgSendParams: {err}");
            fail_tg_request(pending, req_id);
            return;
        }
    };
    match tokio::time::timeout(TG_SEND_TIMEOUT, rpc.request(TG_SEND, payload)).await {
        Ok(Ok(val)) => match serde_json::from_value::<TgSendResult>(val) {
            Ok(result) if result.req_id == req_id => {
                resolve_tg_result(pending, result);
            }
            Ok(result) => {
                wlog!(
                    log,
                    warn: "mismatched TgSendResult req_id (expected {req_id}, got {})",
                    result.req_id
                );
                fail_tg_request(pending, req_id);
            }
            Err(err) => {
                wlog!(log, warn: "invalid TgSendResult from server: {err}");
                fail_tg_request(pending, req_id);
            }
        },
        Ok(Err(err)) => {
            wlog!(log, warn: "fleet/tg_send RPC failed: {err:#}");
            fail_tg_request(pending, req_id);
        }
        Err(_) => {
            fail_tg_request(pending, req_id);
        }
    }
}
