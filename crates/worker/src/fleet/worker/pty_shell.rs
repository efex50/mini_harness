use super::*;

impl WorkerRuntime {
    pub(super) async fn handle_shell_open(self: &Arc<Self>, req: IncomingRequest) {
        #[cfg(not(all(unix, feature = "shell-pty")))]
        {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "remote shell is disabled on this worker (start it with --allow-remote-shell)",
                )
                .await;
        }
        #[cfg(all(unix, feature = "shell-pty"))]
        {
            if !self.settings_snapshot().allow_remote_shell {
                let _ = req
                    .responder
                    .err(
                        ERR_DENIED,
                        "remote shell is disabled on this worker (start it with --allow-remote-shell)",
                    )
                    .await;
                return;
            }
            if self.draining.load(Ordering::SeqCst) {
                let _ = req
                    .responder
                    .err(ERR_WORKER_BUSY, "worker is draining")
                    .await;
                return;
            }
            let params: ShellOpenParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(err) => {
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                        .await;
                    return;
                }
            };
            if params.shell_id.trim().is_empty() || params.shell_id.len() > 128 {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, "shell_id must be 1..=128 bytes")
                    .await;
                return;
            }

            let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>(64);
            let (resize_tx, resize_rx) = watch::channel((params.cols, params.rows));
            let (close_tx, close_rx) = watch::channel(None);
            let (attach_tx, attach_rx) = mpsc::channel::<ShellAttachCmd>(16);
            let (done_tx, _done_rx) = watch::channel(false);
            let credit = Arc::new(ShellCredit::new());

            {
                let mut shells = self.active_shells.lock().await;
                if shells.contains_key(&params.shell_id) {
                    let _ = req
                        .responder
                        .err(
                            ERR_INVALID_PARAMS,
                            format!("duplicate shell_id `{}`", params.shell_id),
                        )
                        .await;
                    return;
                }
                if shells.len() >= self.cfg.max_shells {
                    let _ = req
                        .responder
                        .err(ERR_WORKER_BUSY, "worker max_shells capacity reached")
                        .await;
                    return;
                }
                shells.insert(
                    params.shell_id.clone(),
                    ShellControl {
                        input_tx,
                        resize_tx,
                        close_tx,
                        attach_tx,
                        credit: Arc::clone(&credit),
                        done_tx: done_tx.clone(),
                        started_ms: now_ms(),
                        pid: None,
                        sandbox: String::new(),
                    },
                );
            }

            let mut pty = match PtyProcess::spawn(&self.guard, params.cols, params.rows).await {
                Ok(p) => p,
                Err(err) => {
                    self.active_shells.lock().await.remove(&params.shell_id);
                    self.shells_finished.notify_waiters();
                    wlog!(self, error: "shell open failed id={}: {err:#}", params.shell_id);
                    let _ = req
                        .responder
                        .err(
                            -32000,
                            harness_core::fleet::redact::redact_secrets(&format!("{err:#}")),
                        )
                        .await;
                    return;
                }
            };

            if self.draining.load(Ordering::SeqCst) || close_rx.borrow().is_some() {
                self.active_shells.lock().await.remove(&params.shell_id);
                self.shells_finished.notify_waiters();
                let _ = pty.kill().await;
                let _ = req
                    .responder
                    .err(ERR_WORKER_BUSY, "worker is draining")
                    .await;
                return;
            }

            let pid = pty.pid();
            let sandbox = pty.sandbox;
            if let Some(ctrl) = self.active_shells.lock().await.get_mut(&params.shell_id) {
                ctrl.pid = Some(i64::from(pid));
                ctrl.sandbox = sandbox.to_string();
            }
            if req
                .responder
                .ok(json!({
                    "shell_id": params.shell_id,
                    "sandbox": sandbox,
                    "pid": pid,
                }))
                .await
                .is_err()
            {
                self.active_shells.lock().await.remove(&params.shell_id);
                self.shells_finished.notify_waiters();
                let _ = pty.kill().await;
                return;
            }

            wlog!(
                self,
                "shell open id={} pid={} sandbox={}",
                params.shell_id,
                pid,
                sandbox
            );
            let rt = Arc::clone(self);
            tokio::spawn(async move {
                run_pty_shell(
                    rt,
                    params.shell_id,
                    pty,
                    input_rx,
                    resize_rx,
                    close_rx,
                    attach_rx,
                    credit,
                    done_tx,
                )
                .await;
            });
        }
    }

    pub(super) async fn handle_shell_attach(&self, req: IncomingRequest) {
        #[cfg(not(all(unix, feature = "shell-pty")))]
        {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "remote shell is disabled on this worker (start it with --allow-remote-shell)",
                )
                .await;
        }
        #[cfg(all(unix, feature = "shell-pty"))]
        {
            if !self.settings_snapshot().allow_remote_shell {
                let _ = req
                    .responder
                    .err(
                        ERR_DENIED,
                        "remote shell is disabled on this worker (start it with --allow-remote-shell)",
                    )
                    .await;
                return;
            }
            let params: ShellAttachParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(err) => {
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                        .await;
                    return;
                }
            };
            let ctrl = self
                .active_shells
                .lock()
                .await
                .get(&params.shell_id)
                .cloned();
            let Some(ctrl) = ctrl else {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, "unknown shell_id")
                    .await;
                return;
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            if ctrl
                .attach_tx
                .send(ShellAttachCmd::Attach {
                    cols: params.cols,
                    rows: params.rows,
                    reply: reply_tx,
                })
                .await
                .is_err()
            {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, "unknown shell_id")
                    .await;
                return;
            }
            match tokio::time::timeout(Duration::from_secs(5), reply_rx).await {
                Ok(Ok(replay_bytes)) => {
                    let _ = req
                        .responder
                        .ok(json!({ "replay_bytes": replay_bytes }))
                        .await;
                }
                Ok(Err(_)) => {
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, "unknown shell_id")
                        .await;
                }
                Err(_) => {
                    let _ = req.responder.err(-32000, "shell/attach timed out").await;
                }
            }
        }
    }

    pub(super) async fn handle_shell_close(&self, req: IncomingRequest) {
        let params: ShellCloseParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        #[cfg(not(all(unix, feature = "shell-pty")))]
        {
            let _ = params;
            let _ = req.responder.ok(json!({ "closed": false })).await;
        }
        #[cfg(all(unix, feature = "shell-pty"))]
        {
            let ctrl = self
                .active_shells
                .lock()
                .await
                .get(&params.shell_id)
                .cloned();
            let Some(ctrl) = ctrl else {
                let _ = req.responder.ok(json!({ "closed": false })).await;
                return;
            };
            let mut done_rx = ctrl.done_tx.subscribe();
            ctrl.request_close("closed");
            let _ =
                tokio::time::timeout(Duration::from_secs(2), done_rx.wait_for(|&done| done)).await;
            let _ = req.responder.ok(json!({ "closed": true })).await;
        }
    }
}

#[cfg(all(unix, feature = "shell-pty"))]
pub(super) async fn wait_for_credit(credit: &ShellCredit, acked_rx: &mut watch::Receiver<u64>) {
    loop {
        let _ = acked_rx.borrow_and_update();
        if credit.has_credit() {
            return;
        }
        if acked_rx.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(all(unix, feature = "shell-pty"))]
pub(super) async fn sleep_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

#[cfg(all(unix, feature = "shell-pty"))]
pub(super) fn push_replay_ring(ring: &mut VecDeque<u8>, data: &[u8]) {
    if data.len() >= SHELL_REPLAY_MAX_BYTES {
        ring.clear();
        ring.extend(&data[data.len() - SHELL_REPLAY_MAX_BYTES..]);
        return;
    }
    let overflow = (ring.len() + data.len()).saturating_sub(SHELL_REPLAY_MAX_BYTES);
    if overflow > 0 {
        ring.drain(..overflow);
    }
    ring.extend(data);
}

#[cfg(all(unix, feature = "shell-pty"))]
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_pty_shell(
    rt: Arc<WorkerRuntime>,
    shell_id: String,
    mut pty: PtyProcess,
    mut input_rx: mpsc::Receiver<Vec<u8>>,
    mut resize_rx: watch::Receiver<(u16, u16)>,
    mut close_rx: watch::Receiver<Option<&'static str>>,
    mut attach_rx: mpsc::Receiver<ShellAttachCmd>,
    credit: Arc<ShellCredit>,
    done_tx: watch::Sender<bool>,
) {
    let started = Instant::now();
    let pid = pty.pid();
    let mut acked_rx = credit.acked_tx.subscribe();
    let mut read_buf = [0u8; EXEC_CHUNK_BYTES];
    let mut ring: VecDeque<u8> = VecDeque::new();
    let mut attached = true;
    let mut idle_deadline = (rt.cfg.shell_idle_secs > 0)
        .then(|| tokio::time::Instant::now() + Duration::from_secs(rt.cfg.shell_idle_secs));
    let max_deadline = (rt.cfg.shell_max_secs > 0)
        .then(|| tokio::time::Instant::now() + Duration::from_secs(rt.cfg.shell_max_secs));
    let _ = resize_rx.borrow_and_update();

    let (reason, natural_exit) = if let Some(reason) = *close_rx.borrow_and_update() {
        (reason.to_string(), false)
    } else {
        loop {
            tokio::select! {
                read_res = async {
                    if attached {
                        wait_for_credit(&credit, &mut acked_rx).await;
                    }
                    pty.read(&mut read_buf).await
                } => {
                    match read_res {
                        Ok(0) => break ("exited".to_string(), true),
                        Ok(n) => {
                            push_replay_ring(&mut ring, &read_buf[..n]);
                            if attached {
                                credit.add_sent(n as u64);
                                let payload = json!({
                                    "shell_id": shell_id,
                                    "b64": b64_encode(&read_buf[..n]),
                                });
                                if rt.rpc.notify("shell/output", payload).await.is_err() {
                                    break ("error: rpc closed".to_string(), false);
                                }
                            }
                        }
                        Err(err) => break (format!("error: {err}"), false),
                    }
                }
                maybe_cmd = attach_rx.recv() => {
                    match maybe_cmd {
                        Some(ShellAttachCmd::Detach) => {
                            attached = false;
                        }
                        Some(ShellAttachCmd::Attach { cols, rows, reply }) => {
                            credit.reset();
                            if let Err(err) = pty.resize(cols, rows) {
                                wlog!(rt, warn: "pty resize failed id={shell_id}: {err:#}");
                            }
                            attached = true;
                            let replay: Vec<u8> = ring.iter().copied().collect();
                            let len = replay.len();
                            let mut send_err = false;
                            for chunk in replay.chunks(EXEC_CHUNK_BYTES) {
                                credit.add_sent(chunk.len() as u64);
                                let payload = json!({
                                    "shell_id": shell_id,
                                    "b64": b64_encode(chunk),
                                });
                                if rt.rpc.notify("shell/output", payload).await.is_err() {
                                    send_err = true;
                                    break;
                                }
                            }
                            if send_err {
                                break ("error: rpc closed".to_string(), false);
                            }
                            let _ = reply.send(len);
                        }
                        None => break ("closed".to_string(), false),
                    }
                }
                maybe_input = input_rx.recv() => {
                    let Some(data) = maybe_input else {
                        break ("closed".to_string(), false);
                    };
                    if rt.cfg.shell_idle_secs > 0 {
                        idle_deadline = Some(
                            tokio::time::Instant::now()
                                + Duration::from_secs(rt.cfg.shell_idle_secs),
                        );
                    }
                    if !data.is_empty()
                        && let Err(err) = pty.write_all(&data).await
                    {
                        if err.raw_os_error() == Some(libc::EIO)
                            || err.kind() == std::io::ErrorKind::BrokenPipe
                        {
                            break ("exited".to_string(), true);
                        }
                        break (format!("error: {err}"), false);
                    }
                }
                res = resize_rx.changed() => {
                    if res.is_ok() {
                        let (cols, rows) = *resize_rx.borrow_and_update();
                        if let Err(err) = pty.resize(cols, rows) {
                            wlog!(rt, warn: "pty resize failed id={shell_id}: {err:#}");
                        }
                    }
                }
                res = close_rx.changed() => {
                    if res.is_err() {
                        break ("closed".to_string(), false);
                    }
                    if let Some(reason) = *close_rx.borrow_and_update() {
                        break (reason.to_string(), false);
                    }
                }
                _ = sleep_opt(idle_deadline) => {
                    break ("idle timeout".to_string(), false);
                }
                _ = sleep_opt(max_deadline) => {
                    break ("max duration".to_string(), false);
                }
            }
        }
    };

    let code = if natural_exit {
        pty.wait().await
    } else {
        pty.kill().await
    };
    rt.active_shells.lock().await.remove(&shell_id);
    rt.shells_finished.notify_waiters();
    wlog!(
        rt,
        "shell close id={} pid={} reason={} duration_ms={}",
        shell_id,
        pid,
        reason,
        started.elapsed().as_millis()
    );
    if let Err(err) = rt
        .rpc
        .notify(
            "shell/exit",
            json!({
                "shell_id": shell_id,
                "code": code,
                "reason": harness_core::fleet::redact::redact_secrets(&reason),
            }),
        )
        .await
    {
        wlog!(rt, warn: "failed to notify shell/exit for {shell_id}: {err:#}");
    }
    let _ = done_tx.send(true);
}
