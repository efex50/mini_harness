use super::*;

impl FleetState {
    pub(super) fn shell_worker(&self, shell_id: &str) -> Option<(Arc<WorkerHandle>, u64)> {
        let (worker_id, conn_id) = {
            let shells = self.shells.lock().expect("shells lock poisoned");
            let entry = shells.get(shell_id)?;
            (entry.worker_id.clone(), entry.worker_conn_id)
        };
        let worker = self.worker(&worker_id)?;
        if worker.conn_id != conn_id {
            return None;
        }
        Some((worker, conn_id))
    }

    /// Opens an interactive PTY shell on `worker`.
    pub async fn open_shell(
        self: &Arc<Self>,
        worker: &Arc<WorkerHandle>,
        cols: u16,
        rows: u16,
        owner_token_id: &str,
        owner_name: &str,
    ) -> Result<ShellHandle, (i64, String)> {
        if !worker.caps().shell_pty {
            return Err((
                ERR_DENIED,
                "remote shell is disabled on this worker (start it with --allow-remote-shell)"
                    .to_string(),
            ));
        }
        let shell_id = format!("s-{}", self.task_seq.fetch_add(1, Ordering::Relaxed));
        let (tx, events) = mpsc::channel(SHELL_EVENT_BOUND);
        {
            let mut shells = self.shells.lock().expect("shells lock poisoned");
            if shells.len() >= MAX_SERVER_SHELLS {
                return Err((
                    ERR_WORKER_BUSY,
                    format!("server max open shells ({MAX_SERVER_SHELLS}) reached"),
                ));
            }
            shells.insert(
                shell_id.clone(),
                ShellEntry {
                    worker_id: worker.info.id.clone(),
                    worker_conn_id: worker.conn_id,
                    tx: Some(tx),
                    owner_token_id: owner_token_id.to_string(),
                    owner_name: owner_name.to_string(),
                    sandbox: String::new(),
                    pid: None,
                    started_ms: now_ms(),
                    detached_since_ms: None,
                    generation: 1,
                    viewers: Vec::new(),
                },
            );
        }

        let res = tokio::time::timeout(
            SHELL_OPEN_TIMEOUT,
            worker.rpc.request(
                "shell/open",
                json!({
                    "shell_id": shell_id,
                    "cols": cols,
                    "rows": rows,
                }),
            ),
        )
        .await;

        match res {
            Ok(Ok(val)) => {
                let sandbox = val
                    .get("sandbox")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let pid = val.get("pid").and_then(Value::as_i64);
                {
                    let mut shells = self.shells.lock().expect("shells lock poisoned");
                    if let Some(entry) = shells.get_mut(&shell_id) {
                        entry.sandbox = sandbox.clone();
                        entry.pid = pid;
                    }
                }
                Ok(ShellHandle {
                    shell_id,
                    worker_id: worker.info.id.clone(),
                    sandbox,
                    pid,
                    events,
                })
            }
            Ok(Err(err)) => {
                self.shells
                    .lock()
                    .expect("shells lock poisoned")
                    .remove(&shell_id);
                Err(parse_rpc_error(&err))
            }
            Err(_) => {
                self.shells
                    .lock()
                    .expect("shells lock poisoned")
                    .remove(&shell_id);
                let w = Arc::clone(worker);
                let sid = shell_id.clone();
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(
                        SHELL_CLOSE_TIMEOUT,
                        w.rpc.request("shell/close", json!({ "shell_id": sid })),
                    )
                    .await;
                });
                Err((ERR_TIMEOUT, "shell/open timed out".to_string()))
            }
        }
    }

    /// Sends raw keyboard input bytes to an open shell.
    pub async fn shell_input(&self, shell_id: &str, data: &[u8]) -> bool {
        let Some((worker, _)) = self.shell_worker(shell_id) else {
            return false;
        };
        if data.is_empty() {
            return true;
        }
        for chunk in data.chunks(crate::fleet::proto::SHELL_INPUT_MAX_BYTES) {
            if worker
                .rpc
                .notify(
                    "shell/input",
                    json!({
                        "shell_id": shell_id,
                        "b64": b64_encode(chunk),
                    }),
                )
                .await
                .is_err()
            {
                return false;
            }
        }
        true
    }

    /// Sends a terminal resize notification to an open shell.
    pub async fn shell_resize(&self, shell_id: &str, cols: u16, rows: u16) -> bool {
        let Some((worker, _)) = self.shell_worker(shell_id) else {
            return false;
        };
        worker
            .rpc
            .notify(
                "shell/resize",
                json!({
                    "shell_id": shell_id,
                    "cols": cols,
                    "rows": rows,
                }),
            )
            .await
            .is_ok()
    }

    /// Acknowledges `bytes` of shell output consumed, advancing the worker's credit window.
    pub async fn shell_ack(&self, shell_id: &str, bytes: u64) -> bool {
        let Some((worker, _)) = self.shell_worker(shell_id) else {
            return false;
        };
        if bytes == 0 {
            return true;
        }
        worker
            .rpc
            .notify(
                "shell/ack",
                json!({
                    "shell_id": shell_id,
                    "bytes": bytes,
                }),
            )
            .await
            .is_ok()
    }

    /// Requests the worker to close `shell_id` (5s timeout), then unregisters it.
    pub async fn close_shell(&self, shell_id: &str) {
        if let Some((worker, _)) = self.shell_worker(shell_id) {
            let _ = tokio::time::timeout(
                SHELL_CLOSE_TIMEOUT,
                worker
                    .rpc
                    .request("shell/close", json!({ "shell_id": shell_id })),
            )
            .await;
        }
        self.shells
            .lock()
            .expect("shells lock poisoned")
            .remove(shell_id);
    }

    pub(super) async fn close_shell_on_conn(&self, shell_id: &str, worker_id: &str, conn_id: u64) {
        if let Some(worker) = self.worker(worker_id)
            && worker.conn_id == conn_id
        {
            let _ = tokio::time::timeout(
                SHELL_CLOSE_TIMEOUT,
                worker
                    .rpc
                    .request("shell/close", json!({ "shell_id": shell_id })),
            )
            .await;
        }
        self.shells
            .lock()
            .expect("shells lock poisoned")
            .remove(shell_id);
    }

    /// Routes a worker `shell/output` notification to the shell consumer.
    pub(super) fn route_shell_output(
        self: &Arc<Self>,
        worker_id: &str,
        conn_id: u64,
        params: &Value,
    ) {
        let Some(shell_id) = params.get("shell_id").and_then(Value::as_str) else {
            return;
        };
        let Some(data) = params
            .get("b64")
            .and_then(Value::as_str)
            .and_then(crate::fleet::proto::b64_decode)
        else {
            return;
        };
        let overflow_entry = {
            let mut shells = self.shells.lock().expect("shells lock poisoned");
            let Some(entry) = shells.get_mut(shell_id) else {
                return;
            };
            if entry.worker_id != worker_id || entry.worker_conn_id != conn_id {
                return;
            }
            entry
                .viewers
                .retain(|(_, vtx)| vtx.try_send(ShellEvent::Output(data.clone())).is_ok());
            match entry.tx.as_ref() {
                None => return,
                Some(tx) => match tx.try_send(ShellEvent::Output(data)) {
                    Ok(()) => return,
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        let removed = shells.remove(shell_id);
                        (removed, false)
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        let removed = shells.remove(shell_id);
                        (removed, true)
                    }
                },
            }
        };
        if let (Some(entry), overflow) = overflow_entry {
            let reason = if overflow {
                "server buffer overflow"
            } else {
                "client closed"
            };
            let ev = ShellEvent::Exit {
                code: None,
                reason: reason.to_string(),
            };
            if overflow && let Some(tx) = entry.tx {
                let _ = tx.try_send(ev.clone());
            }
            for (_, vtx) in entry.viewers {
                let _ = vtx.try_send(ev.clone());
            }
        }
        let state = Arc::clone(self);
        let sid = shell_id.to_string();
        let wid = worker_id.to_string();
        tokio::spawn(async move {
            state.close_shell_on_conn(&sid, &wid, conn_id).await;
        });
    }

    /// Routes a worker `shell/exit` notification and removes the shell entry.
    pub(super) fn route_shell_exit(&self, worker_id: &str, conn_id: u64, params: &Value) {
        let Some(shell_id) = params.get("shell_id").and_then(Value::as_str) else {
            return;
        };
        let entry = {
            let mut shells = self.shells.lock().expect("shells lock poisoned");
            let Some(existing) = shells.get(shell_id) else {
                return;
            };
            if existing.worker_id != worker_id || existing.worker_conn_id != conn_id {
                return;
            }
            shells.remove(shell_id)
        };
        let Some(entry) = entry else {
            return;
        };
        let code = params
            .get("code")
            .and_then(Value::as_i64)
            .and_then(|c| i32::try_from(c).ok());
        let reason = params
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("exited")
            .to_string();
        let ev = ShellEvent::Exit { code, reason };
        if let Some(tx) = entry.tx {
            let _ = tx.try_send(ev.clone());
        }
        for (_, vtx) in entry.viewers {
            let _ = vtx.try_send(ev.clone());
        }
    }

    pub(super) fn spawn_detached_ttl(
        self: &Arc<Self>,
        shell_id: String,
        conn_id: u64,
        generation: u64,
    ) {
        let state = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(SHELL_DETACHED_TTL).await;
            let should_close = {
                let shells = state.shells.lock().expect("shells lock poisoned");
                shells.get(&shell_id).is_some_and(|e| {
                    e.tx.is_none() && e.generation == generation && e.worker_conn_id == conn_id
                })
            };
            if should_close {
                state.close_shell(&shell_id).await;
            }
        });
    }

    /// Detaches an open shell instead of killing it if the worker supports `shell_reattach`.
    ///
    /// Returns `false` if reattach is unsupported or the shell is unknown (caller should close).
    pub fn detach_shell(self: &Arc<Self>, shell_id: &str) -> bool {
        let Some((worker, conn_id)) = self.shell_worker(shell_id) else {
            return false;
        };
        if !worker.caps().shell_reattach {
            return false;
        }
        let generation = {
            let mut shells = self.shells.lock().expect("shells lock poisoned");
            let Some(entry) = shells.get_mut(shell_id) else {
                return false;
            };
            if entry.worker_id != worker.info.id || entry.worker_conn_id != conn_id {
                return false;
            }
            entry.tx = None;
            entry.detached_since_ms = Some(now_ms());
            entry.generation = entry.generation.wrapping_add(1);
            entry.generation
        };
        if worker
            .rpc
            .notify_sync("shell/detach", json!({ "shell_id": shell_id }))
            .is_err()
        {
            return false;
        }
        self.spawn_detached_ttl(shell_id.to_string(), conn_id, generation);
        true
    }

    /// Reattaches the owning admin to a detached shell on `worker` and requests replay from the ring.
    pub async fn attach_shell(
        self: &Arc<Self>,
        worker: &Arc<WorkerHandle>,
        shell_id: &str,
        token_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<ShellHandle, (i64, String)> {
        let (tx, events) = mpsc::channel(SHELL_EVENT_BOUND);
        let (prev_detached_since, attach_gen, sandbox, pid) = {
            let mut shells = self.shells.lock().expect("shells lock poisoned");
            let Some(entry) = shells.get_mut(shell_id) else {
                return Err((ERR_INVALID_PARAMS, "unknown shell".to_string()));
            };
            if entry.worker_id != worker.info.id || entry.worker_conn_id != worker.conn_id {
                return Err((ERR_INVALID_PARAMS, "unknown shell".to_string()));
            }
            if entry.tx.is_some() {
                return Err((ERR_WORKER_BUSY, "shell is attached elsewhere".to_string()));
            }
            if entry.owner_token_id != token_id {
                return Err((ERR_DENIED, "shell belongs to another admin".to_string()));
            }
            let prev = entry.detached_since_ms;
            entry.tx = Some(tx);
            entry.detached_since_ms = None;
            entry.generation = entry.generation.wrapping_add(1);
            (prev, entry.generation, entry.sandbox.clone(), entry.pid)
        };

        let res = tokio::time::timeout(
            SHELL_OPEN_TIMEOUT,
            worker.rpc.request(
                "shell/attach",
                json!({
                    "shell_id": shell_id,
                    "cols": cols,
                    "rows": rows,
                }),
            ),
        )
        .await;

        match res {
            Ok(Ok(_val)) => Ok(ShellHandle {
                shell_id: shell_id.to_string(),
                worker_id: worker.info.id.clone(),
                sandbox,
                pid,
                events,
            }),
            Ok(Err(err)) => {
                let reverted_gen = {
                    let mut shells = self.shells.lock().expect("shells lock poisoned");
                    if let Some(entry) = shells.get_mut(shell_id)
                        && entry.worker_id == worker.info.id
                        && entry.worker_conn_id == worker.conn_id
                        && entry.generation == attach_gen
                    {
                        entry.tx = None;
                        entry.detached_since_ms = prev_detached_since.or_else(|| Some(now_ms()));
                        entry.generation = entry.generation.wrapping_add(1);
                        Some(entry.generation)
                    } else {
                        None
                    }
                };
                if let Some(generation) = reverted_gen {
                    self.spawn_detached_ttl(shell_id.to_string(), worker.conn_id, generation);
                }
                Err(parse_rpc_error(&err))
            }
            Err(_) => {
                let reverted_gen = {
                    let mut shells = self.shells.lock().expect("shells lock poisoned");
                    if let Some(entry) = shells.get_mut(shell_id)
                        && entry.worker_id == worker.info.id
                        && entry.worker_conn_id == worker.conn_id
                        && entry.generation == attach_gen
                    {
                        entry.tx = None;
                        entry.detached_since_ms = prev_detached_since.or_else(|| Some(now_ms()));
                        entry.generation = entry.generation.wrapping_add(1);
                        Some(entry.generation)
                    } else {
                        None
                    }
                };
                if let Some(generation) = reverted_gen {
                    self.spawn_detached_ttl(shell_id.to_string(), worker.conn_id, generation);
                }
                Err((ERR_TIMEOUT, "shell/attach timed out".to_string()))
            }
        }
    }

    /// Registers a read-only shadow viewer on an existing shell on `worker_id`.
    pub fn shadow_shell(
        &self,
        worker_id: &str,
        shell_id: &str,
    ) -> Result<(u64, mpsc::Receiver<ShellEvent>), (i64, String)> {
        let mut shells = self.shells.lock().expect("shells lock poisoned");
        let Some(entry) = shells.get_mut(shell_id) else {
            return Err((ERR_INVALID_PARAMS, "unknown shell".to_string()));
        };
        if entry.worker_id != worker_id {
            return Err((ERR_INVALID_PARAMS, "unknown shell".to_string()));
        }
        if entry.viewers.len() >= MAX_SHELL_VIEWERS {
            return Err((
                ERR_WORKER_BUSY,
                format!("max shadow viewers ({MAX_SHELL_VIEWERS}) reached"),
            ));
        }
        let viewer_id = self.task_seq.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(SHELL_VIEWER_BOUND);
        entry.viewers.push((viewer_id, tx));
        Ok((viewer_id, rx))
    }

    /// Unregisters a shadow viewer from `shell_id`.
    pub fn remove_shell_viewer(&self, shell_id: &str, viewer_id: u64) {
        let mut shells = self.shells.lock().expect("shells lock poisoned");
        if let Some(entry) = shells.get_mut(shell_id) {
            entry.viewers.retain(|(id, _)| *id != viewer_id);
        }
    }

    /// Lists active (attached and detached) shells currently tracked for `worker_id`.
    pub fn list_shells(&self, worker_id: &str) -> Vec<ShellView> {
        let shells = self.shells.lock().expect("shells lock poisoned");
        let mut out: Vec<ShellView> = shells
            .iter()
            .filter(|(_, e)| e.worker_id == worker_id)
            .map(|(id, e)| ShellView {
                shell_id: id.clone(),
                worker_id: e.worker_id.clone(),
                owner_name: e.owner_name.clone(),
                attached: e.tx.is_some(),
                detached_since_ms: e.detached_since_ms,
                started_ms: e.started_ms,
                sandbox: e.sandbox.clone(),
                viewers: e.viewers.len(),
            })
            .collect();
        out.sort_by(|a, b| {
            a.started_ms
                .cmp(&b.started_ms)
                .then_with(|| a.shell_id.cmp(&b.shell_id))
        });
        out
    }
}
