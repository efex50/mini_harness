use super::*;

impl FleetState {
    /// Connected worker by id.
    pub fn worker(&self, id: &str) -> Option<Arc<WorkerHandle>> {
        self.workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned()
    }

    /// Starts `req.command` on `worker` and streams its output.
    ///
    /// Workers with `caps.exec_stream` get `fleet/exec_stream` (chunked `fleet/exec_out`
    /// notifications); older workers fall back to `harness/tool_call {name: "shell"}` and their
    /// whole output is delivered as a single chunk. Both paths keep the worker-side permission,
    /// allowlist, workspace and sandbox checks. Output is bounded: when the consumer lags,
    /// chunks are dropped and reported as [`ExecEvent::Gap`].
    pub fn start_exec(
        self: &Arc<Self>,
        worker: &Arc<WorkerHandle>,
        req: ExecRequest,
    ) -> ExecHandle {
        self.start_exec_with_origin(worker, req, false)
    }

    pub(crate) fn start_exec_with_origin(
        self: &Arc<Self>,
        worker: &Arc<WorkerHandle>,
        req: ExecRequest,
        is_main_origin: bool,
    ) -> ExecHandle {
        let exec_id = format!("x-{}", self.task_seq.fetch_add(1, Ordering::Relaxed));
        let (tx, events) = mpsc::channel(EXEC_EVENT_BOUND);
        let (done_tx, done) = oneshot::channel();
        let pending_gap = Arc::new(AtomicU64::new(0));
        let received = Arc::new(AtomicU64::new(0));
        let streamed = worker.info.caps.exec_stream;
        if streamed {
            self.execs.lock().expect("execs lock poisoned").insert(
                exec_id.clone(),
                ExecEntry {
                    worker_id: worker.info.id.clone(),
                    worker_conn_id: worker.conn_id,
                    is_main_origin,
                    tx: tx.clone(),
                    pending_gap: Arc::clone(&pending_gap),
                    received: Arc::clone(&received),
                },
            );
        }
        let state = Arc::clone(self);
        let worker_id = worker.info.id.clone();
        let worker = Arc::clone(worker);
        let id = exec_id.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let mut result = ExecResult {
                exec_id: id.clone(),
                worker: worker.info.id.clone(),
                status: "failed".to_string(),
                exit_code: None,
                duration_ms: 0,
                error: None,
                dropped_bytes: 0,
                streamed,
            };
            let call_timeout = Duration::from_millis(req.timeout_ms.saturating_add(10_000));
            match worker.inflight.clone().try_acquire_owned() {
                Err(_) => {
                    result.status = "busy".to_string();
                    result.error = Some("worker busy (max_inflight reached)".to_string());
                }
                Ok(_permit) if streamed => {
                    let mut params = json!({
                        "exec_id": id,
                        "command": req.command,
                        "timeout_ms": req.timeout_ms,
                        "max_bytes": req.max_bytes,
                    });
                    if let Some(cwd) = &req.cwd {
                        params["cwd"] = json!(cwd);
                    }
                    let res = state
                        .await_with_approval_grace(
                            &worker.info.id,
                            worker.conn_id,
                            call_timeout,
                            worker.rpc.request("fleet/exec_stream", params),
                        )
                        .await;
                    match res {
                        Ok(Ok(val)) => {
                            result.status = val
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("failed")
                                .to_string();
                            result.exit_code = val
                                .get("exitCode")
                                .and_then(Value::as_i64)
                                .and_then(|c| i32::try_from(c).ok());
                            result.dropped_bytes = val
                                .get("dropped_bytes")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            // The response is resolved by the RPC reader directly while
                            // `fleet/exec_out` goes through the notification task, so output
                            // sent before the response may still be queued. Wait for it.
                            wait_exec_out_drained(
                                &received,
                                val.get("chunks").and_then(Value::as_u64),
                            )
                            .await;
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            result.status = if msg.contains("EOF") || msg.contains("closed") {
                                "offline"
                            } else if is_denied_message(&msg) || msg.contains("disabled") {
                                "denied"
                            } else if msg.contains("draining") || msg.contains("capacity") {
                                "busy"
                            } else {
                                "failed"
                            }
                            .to_string();
                            result.error = Some(msg);
                        }
                        Err(_) => {
                            result.status = "timeout".to_string();
                            result.error = Some("exec timed out".to_string());
                            let w = Arc::clone(&worker);
                            let cid = id.clone();
                            tokio::spawn(async move {
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(5),
                                    w.rpc
                                        .request("fleet/exec_cancel", json!({ "exec_id": cid })),
                                )
                                .await;
                            });
                        }
                    }
                }
                Ok(_permit) => {
                    let mut args = json!({ "command": req.command, "timeout_ms": req.timeout_ms });
                    if let Some(cwd) = &req.cwd {
                        args["cwd"] = json!(cwd);
                    }
                    let main_exec_guard = is_main_origin.then(|| {
                        state.register_main_tool_exec(&id, &worker.info.id, worker.conn_id)
                    });
                    let res = state
                        .await_with_approval_grace(
                            &worker.info.id,
                            worker.conn_id,
                            call_timeout,
                            worker.rpc.request(
                                "harness/tool_call",
                                json!({
                                    "name": "shell",
                                    "arguments": args,
                                    "exec_id": id,
                                }),
                            ),
                        )
                        .await;
                    drop(main_exec_guard);
                    match res {
                        Ok(Ok(val)) => {
                            let output = val
                                .get("output")
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                                .unwrap_or_else(|| val.to_string());
                            let is_error =
                                val.get("isError").and_then(Value::as_bool).unwrap_or(false);
                            result.exit_code = val
                                .get("exitCode")
                                .and_then(Value::as_i64)
                                .and_then(|c| i32::try_from(c).ok())
                                .or_else(|| parse_shell_exit_code(&output));
                            result.status = if result.exit_code == Some(0) && !is_error {
                                "ok"
                            } else if result.exit_code.is_none() && is_denied_message(&output) {
                                "denied"
                            } else {
                                "failed"
                            }
                            .to_string();
                            let mut data = output.into_bytes();
                            let cap = usize::try_from(req.max_bytes).unwrap_or(usize::MAX);
                            if data.len() > cap {
                                let extra = (data.len() - cap) as u64;
                                data.truncate(cap);
                                let _ = tx.try_send(ExecEvent::Out {
                                    stream: "stdout".to_string(),
                                    data,
                                });
                                let _ = tx.try_send(ExecEvent::Gap { bytes: extra });
                                result.dropped_bytes = extra;
                            } else {
                                let _ = tx.try_send(ExecEvent::Out {
                                    stream: "stdout".to_string(),
                                    data,
                                });
                            }
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            result.status = if msg.contains("EOF") || msg.contains("closed") {
                                "offline"
                            } else if is_denied_message(&msg) {
                                "denied"
                            } else {
                                "failed"
                            }
                            .to_string();
                            result.error = Some(msg);
                        }
                        Err(_) => {
                            result.status = "timeout".to_string();
                            result.error = Some("tool call timed out".to_string());
                        }
                    }
                }
            }
            state.execs.lock().expect("execs lock poisoned").remove(&id);
            let late_gap = pending_gap.swap(0, Ordering::Relaxed);
            if late_gap > 0 {
                result.dropped_bytes = result.dropped_bytes.saturating_add(late_gap);
                let _ = tx.try_send(ExecEvent::Gap { bytes: late_gap });
            }
            drop(tx);
            result.duration_ms = started.elapsed().as_millis() as u64;
            let _ = done_tx.send(result);
        });
        ExecHandle {
            exec_id,
            worker_id,
            events,
            done,
        }
    }

    /// Asks the worker running `exec_id` to kill it. `expected_worker` must match.
    pub fn cancel_exec(&self, exec_id: &str, expected_worker: &str) -> bool {
        let found = {
            let execs = self.execs.lock().expect("execs lock poisoned");
            execs
                .get(exec_id)
                .filter(|e| e.worker_id == expected_worker)
                .map(|e| e.worker_id.clone())
        };
        let Some(worker_id) = found else {
            return false;
        };
        let Some(w) = self.worker(&worker_id) else {
            return false;
        };
        let exec_id = exec_id.to_string();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                w.rpc
                    .request("fleet/exec_cancel", json!({ "exec_id": exec_id })),
            )
            .await;
        });
        true
    }

    /// Routes a worker `fleet/exec_out` notification to the exec's consumer.
    pub(super) fn route_exec_out(&self, worker_id: &str, conn_id: u64, params: &Value) {
        let Some(exec_id) = params.get("exec_id").and_then(Value::as_str) else {
            return;
        };
        let execs = self.execs.lock().expect("execs lock poisoned");
        let Some(entry) = execs.get(exec_id) else {
            return;
        };
        if entry.worker_id != worker_id || entry.worker_conn_id != conn_id {
            return;
        }
        // Count every notification that belongs to this exec, even if it is malformed or
        // becomes a gap below, so the exec task's drain wait always terminates.
        let _guard = ReceivedGuard(&entry.received);
        let ev = if let Some(gap) = params.get("gap").and_then(Value::as_u64) {
            ExecEvent::Gap { bytes: gap }
        } else {
            let stream = match params.get("stream").and_then(Value::as_str) {
                Some("stderr") => "stderr",
                _ => "stdout",
            };
            let Some(data) = params
                .get("b64")
                .and_then(Value::as_str)
                .and_then(crate::fleet::proto::b64_decode)
            else {
                return;
            };
            ExecEvent::Out {
                stream: stream.to_string(),
                data,
            }
        };
        let size = match &ev {
            ExecEvent::Out { data, .. } => data.len() as u64,
            ExecEvent::Gap { bytes } => *bytes,
        };
        let pending = entry.pending_gap.swap(0, Ordering::Relaxed);
        if pending > 0
            && entry
                .tx
                .try_send(ExecEvent::Gap { bytes: pending })
                .is_err()
        {
            entry
                .pending_gap
                .fetch_add(pending + size, Ordering::Relaxed);
            return;
        }
        if entry.tx.try_send(ev).is_err() {
            entry.pending_gap.fetch_add(size, Ordering::Relaxed);
        }
    }
}

/// Increments the received counter on drop, i.e. after the event was handed to the consumer
/// (or turned into a gap), so a waiter that sees the count also sees the event.
pub(super) struct ReceivedGuard<'a>(&'a AtomicU64);

impl Drop for ReceivedGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Release);
    }
}

/// Upper bound for waiting on in-flight `fleet/exec_out` notifications after the response.
pub(super) const EXEC_DRAIN_DEADLINE: Duration = Duration::from_secs(2);
/// Grace cap for workers that do not report `chunks` (older builds).
pub(super) const EXEC_DRAIN_LEGACY_CAP: Duration = Duration::from_millis(200);

/// Waits until every `fleet/exec_out` the worker sent before its response has been routed.
///
/// With `expected` (the worker's `chunks` count) this is exact: poll until `received >=
/// expected`, bounded by [`EXEC_DRAIN_DEADLINE`] so a lost notification cannot hang the exec.
/// Older workers omit `chunks`; then we can only approximate: wait until the counter has been
/// stable for two consecutive 10 ms polls (capped at [`EXEC_DRAIN_LEGACY_CAP`]). That is a
/// heuristic (a notification queued behind a >20 ms stall could still be lost) but is strictly
/// better than the previous behavior and costs ~20 ms per exec.
pub(super) async fn wait_exec_out_drained(received: &AtomicU64, expected: Option<u64>) {
    let poll = Duration::from_millis(10);
    let start = Instant::now();
    match expected {
        Some(n) => {
            while received.load(Ordering::Acquire) < n && start.elapsed() < EXEC_DRAIN_DEADLINE {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        None => {
            let mut last = received.load(Ordering::Acquire);
            let mut stable = 0;
            while stable < 2 && start.elapsed() < EXEC_DRAIN_LEGACY_CAP {
                tokio::time::sleep(poll).await;
                let now = received.load(Ordering::Acquire);
                if now == last {
                    stable += 1;
                } else {
                    stable = 0;
                    last = now;
                }
            }
        }
    }
}
