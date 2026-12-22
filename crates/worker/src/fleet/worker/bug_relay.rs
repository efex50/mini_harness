use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_agent::tools::{BugFuture, BugReport, BugSink};
use harness_core::fleet::proto::{
    BUG_REPORT_CALL, BugReportCallOutcome, BugReportCallParams, BugReportCallResult,
};
use harness_core::sync::lock_or_recover;
use tokio::sync::{mpsc, oneshot};

use super::{WorkerLog, WorkerLogTarget};
use crate::rpc::RpcClient;

pub(super) const BUG_REPORT_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) type BugPendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<BugReportCallOutcome>>>>;

/// Per-task bug sink forwarding `bug_report` over [`BUG_REPORT_CALL`]. The server derives the
/// project strictly from `(task_id, ticket)`. Report text is never logged here.
pub(super) struct WorkerBugSink {
    task_id: String,
    ticket: String,
    outbound_tx: mpsc::UnboundedSender<BugReportCallParams>,
    pending: BugPendingMap,
    next_req_id: Arc<AtomicU64>,
    timeout: Duration,
}

/// Removes the pending entry however the call ends, including cancellation.
struct PendingGuard<'a> {
    pending: &'a BugPendingMap,
    req_id: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        lock_or_recover(self.pending, "bug_relay.pending").remove(&self.req_id);
    }
}

impl WorkerBugSink {
    /// The sink of one task, only when the server asked for `bug_report`.
    pub(super) fn when(
        enabled: bool,
        task_id: &str,
        ticket: &str,
        outbound_tx: &mpsc::UnboundedSender<BugReportCallParams>,
        pending: &BugPendingMap,
        next_req_id: &Arc<AtomicU64>,
    ) -> Option<Arc<dyn BugSink>> {
        enabled.then(|| {
            Arc::new(Self::new(
                task_id.to_string(),
                ticket.to_string(),
                outbound_tx.clone(),
                Arc::clone(pending),
                Arc::clone(next_req_id),
            )) as Arc<dyn BugSink>
        })
    }

    fn new(
        task_id: String,
        ticket: String,
        outbound_tx: mpsc::UnboundedSender<BugReportCallParams>,
        pending: BugPendingMap,
        next_req_id: Arc<AtomicU64>,
    ) -> Self {
        Self {
            task_id,
            ticket,
            outbound_tx,
            pending,
            next_req_id,
            timeout: BUG_REPORT_TIMEOUT,
        }
    }

    async fn call(&self, report: BugReport) -> Result<String, String> {
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();
        lock_or_recover(&self.pending, "bug_relay.pending").insert(req_id, resp_tx);
        let _guard = PendingGuard {
            pending: &self.pending,
            req_id,
        };
        let params = BugReportCallParams {
            req_id,
            task_id: self.task_id.clone(),
            ticket: self.ticket.clone(),
            title: report.title,
            detail: report.detail,
            role: report.role,
        };
        if self.outbound_tx.send(params).is_err() {
            return Err("bug report relay is unavailable".to_string());
        }
        match tokio::time::timeout(self.timeout, resp_rx).await {
            Ok(Ok(BugReportCallOutcome::Ok { id })) => Ok(id),
            Ok(Ok(BugReportCallOutcome::Err { message })) => Err(message),
            Ok(Err(_)) => Err("bug report relay channel closed".to_string()),
            Err(_) => Err("bug report timed out".to_string()),
        }
    }
}

impl BugSink for WorkerBugSink {
    fn report(&self, report: BugReport) -> BugFuture<'_> {
        Box::pin(self.call(report))
    }
}

fn resolve_bug_result(pending: &BugPendingMap, req_id: u64, outcome: BugReportCallOutcome) {
    let tx = lock_or_recover(pending, "bug_relay.pending").remove(&req_id);
    if let Some(tx) = tx {
        let _ = tx.send(outcome);
    }
}

pub(super) fn clear_bug_pending(pending: &BugPendingMap) {
    let mut guard = lock_or_recover(pending, "bug_relay.pending");
    for (_, tx) in guard.drain() {
        let _ = tx.send(BugReportCallOutcome::Err {
            message: "worker disconnected".to_string(),
        });
    }
}

pub(super) async fn dispatch_bug_report(
    rpc: &RpcClient,
    pending: &BugPendingMap,
    log: &WorkerLog,
    params: BugReportCallParams,
) {
    let req_id = params.req_id;
    let outcome = match serde_json::to_value(&params) {
        Ok(payload) => {
            match tokio::time::timeout(BUG_REPORT_TIMEOUT, rpc.request(BUG_REPORT_CALL, payload))
                .await
            {
                Ok(Ok(val)) => match serde_json::from_value::<BugReportCallResult>(val) {
                    Ok(result) if result.req_id == req_id => Ok(result.outcome),
                    _ => Err("invalid bug report response from server"),
                },
                // The RPC error may echo the request, so it is not logged.
                Ok(Err(_)) => Err("the server rejected the bug report call"),
                Err(_) => Err("bug report timed out"),
            }
        }
        Err(_) => Err("failed to serialize the bug report"),
    };
    let outcome = outcome.unwrap_or_else(|message| {
        wlog!(log, warn: "{BUG_REPORT_CALL}: {message}");
        BugReportCallOutcome::Err {
            message: message.to_string(),
        }
    });
    resolve_bug_result(pending, req_id, outcome);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink() -> (
        Arc<WorkerBugSink>,
        mpsc::UnboundedReceiver<BugReportCallParams>,
        BugPendingMap,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let pending = BugPendingMap::default();
        let sink = WorkerBugSink::new(
            "task".to_string(),
            "ticket".to_string(),
            tx,
            Arc::clone(&pending),
            Arc::new(AtomicU64::new(1)),
        );
        (Arc::new(sink), rx, pending)
    }

    fn report() -> BugReport {
        BugReport {
            title: "t".to_string(),
            detail: None,
            role: Some("coder".to_string()),
        }
    }

    #[tokio::test]
    async fn request_carries_the_task_and_resolves_with_the_response() {
        let (sink, mut rx, pending) = sink();
        let call = tokio::spawn({
            let sink = Arc::clone(&sink);
            async move { sink.call(report()).await }
        });
        let params = rx.recv().await.unwrap();
        assert_eq!(
            (params.task_id.as_str(), params.ticket.as_str()),
            ("task", "ticket")
        );
        assert_eq!(params.role.as_deref(), Some("coder"));
        resolve_bug_result(
            &pending,
            params.req_id,
            BugReportCallOutcome::Ok {
                id: "b1".to_string(),
            },
        );
        assert_eq!(call.await.unwrap(), Ok("b1".to_string()));
        assert!(pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn times_out_and_drops_the_pending_entry() {
        let (sink, _rx, pending) = sink();
        let mut sink = Arc::into_inner(sink).unwrap();
        sink.timeout = Duration::from_millis(10);
        assert_eq!(
            sink.call(report()).await,
            Err("bug report timed out".to_string())
        );
        assert!(pending.lock().unwrap().is_empty());
    }

    #[test]
    fn sink_exists_only_when_enabled() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let pending = BugPendingMap::default();
        let next = Arc::new(AtomicU64::new(1));
        let when = |on| WorkerBugSink::when(on, "task", "ticket", &tx, &pending, &next);
        assert!(when(false).is_none());
        assert!(when(true).is_some());
    }

    #[tokio::test]
    async fn disconnect_fails_pending_calls() {
        let (sink, mut rx, pending) = sink();
        let call = tokio::spawn({
            let sink = Arc::clone(&sink);
            async move { sink.call(report()).await }
        });
        rx.recv().await.unwrap();
        clear_bug_pending(&pending);
        assert_eq!(call.await.unwrap(), Err("worker disconnected".to_string()));
        assert!(pending.lock().unwrap().is_empty());
    }
}
