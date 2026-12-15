use super::*;

#[cfg(any(not(feature = "acp"), test))]
pub(super) fn is_worker_read_tool(name: &str) -> bool {
    if let Some(desc) = workspace_tool_descriptor(name) {
        return desc.supports(WorkspaceSurface::FleetWorker)
            && desc.meta.access == harness_core::tools::AccessClass::Read;
    }
    matches!(name, "ls" | "search")
}

pub(super) fn is_worker_shell_tool(name: &str) -> bool {
    if let Some(desc) = workspace_tool_descriptor(name) {
        return desc.supports(WorkspaceSurface::FleetWorker)
            && desc.worker_rule == Some(WorkerRule::Shell);
    }
    name == "shell"
}

fn tool_call_exec_task_id(exec_id: Option<&str>) -> String {
    match exec_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    {
        Some(id) => format!("exec:{id}"),
        None => format!("exec:tool-{}", random_hex(8)),
    }
}

impl WorkerRuntime {
    pub(super) async fn handle_tool_call(&self, req: IncomingRequest) {
        if self.draining.load(Ordering::SeqCst) {
            let _ = req
                .responder
                .err(ERR_WORKER_BUSY, "worker is draining")
                .await;
            return;
        }
        let Ok(_permit) = self.inflight_sem.clone().try_acquire_owned() else {
            let _ = req
                .responder
                .err(ERR_WORKER_BUSY, "worker inflight capacity reached")
                .await;
            return;
        };

        let params: ToolCallParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };

        if let Err((_, msg)) = self.check_tool_allowed(&params.name) {
            let _ = req
                .responder
                .ok(json!({
                    "output": msg,
                    "isError": true
                }))
                .await;
            return;
        }

        #[cfg(feature = "acp")]
        if is_worker_shell_tool(&params.name) && self.permission_mode().await == PermissionMode::Ask
        {
            let command = params
                .arguments
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("shell")
                .to_string();
            let approved = Self::request_remote_exec_approval(
                &self.rpc,
                tool_call_exec_task_id(params.exec_id.as_deref()),
                format!(
                    "exec: {}",
                    truncate_chars(&command, APPROVAL_TITLE_MAX_CHARS)
                ),
                command,
                self.cfg.approval_timeout_secs,
            )
            .await;
            if !approved {
                let _ = req
                    .responder
                    .ok(json!({
                        "output": with_hint("permission denied for shell: remote approval was denied or timed out"),
                        "isError": true
                    }))
                    .await;
                return;
            }
            let res = harness_core::tools::execute_workspace_tool(
                WorkspaceSurface::FleetWorker,
                &self.guard,
                &params.name,
                params.arguments,
            )
            .await;
            let _ = req
                .responder
                .ok(json!({ "output": res.output, "isError": res.is_error }))
                .await;
            return;
        }

        let forwarded = json!({
            "name": params.name,
            "arguments": params.arguments,
        });
        #[cfg(feature = "acp")]
        match self
            .direct_handler
            .handle_harness_tool_call(&forwarded)
            .await
        {
            Ok(val) => {
                let _ = req.responder.ok(val).await;
            }
            Err((code, msg)) => {
                let _ = req.responder.err(code, msg).await;
            }
        }
        #[cfg(not(feature = "acp"))]
        {
            let _ = forwarded;
            let res = self
                .execute_core_tool_call(&params.name, params.arguments, params.exec_id.as_deref())
                .await;
            let _ = req.responder.ok(res).await;
        }
    }

    /// worker-lite: run a core tool directly, applying the worker's `PermissionMode`.
    #[cfg(not(feature = "acp"))]
    pub(super) async fn execute_core_tool_call(
        &self,
        name: &str,
        args: Value,
        exec_id: Option<&str>,
    ) -> Value {
        let denied = |msg: String| json!({ "output": msg, "isError": true });
        let permission = self.permission_mode().await;
        if permission == PermissionMode::Ask {
            if !is_worker_shell_tool(name) {
                return denied(with_hint(format!(
                    "tool '{name}' requires approval in ask mode (worker-lite only forwards exec approvals)"
                )));
            }
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("shell")
                .to_string();
            let approved = Self::request_remote_exec_approval(
                &self.rpc,
                tool_call_exec_task_id(exec_id),
                format!(
                    "exec: {}",
                    truncate_chars(&command, APPROVAL_TITLE_MAX_CHARS)
                ),
                command,
                self.cfg.approval_timeout_secs,
            )
            .await;
            if !approved {
                return denied(with_hint(
                    "permission denied for shell: remote approval was denied or timed out",
                ));
            }
            let res = harness_core::tools::execute_workspace_tool(
                WorkspaceSurface::FleetWorker,
                &self.guard,
                name,
                args,
            )
            .await;
            return json!({ "output": res.output, "isError": res.is_error });
        }
        let allowed = match permission {
            _ if is_worker_read_tool(name) => true,
            PermissionMode::AutoAll => true,
            PermissionMode::AutoRead | PermissionMode::Plan | PermissionMode::Ask => false,
        };
        if !allowed {
            return denied(format!(
                "tool '{name}' requires approval; denied in permission mode '{}' (worker-lite has no interactive approval)",
                permission
            ));
        }
        let res = harness_core::tools::execute_workspace_tool(
            WorkspaceSurface::FleetWorker,
            &self.guard,
            name,
            args,
        )
        .await;
        json!({ "output": res.output, "isError": res.is_error })
    }

    /// Sends a fleet/permission_request and waits for the operator decision (default deny on
    /// timeout or transport failure). Task IDs for exec approvals are prefixed with exec:.
    pub(super) async fn request_remote_exec_approval(
        rpc: &RpcClient,
        task_id: String,
        title: String,
        summary: String,
        timeout_secs: u64,
    ) -> bool {
        let timeout_secs = timeout_secs.clamp(APPROVAL_MIN_TIMEOUT_SECS, APPROVAL_MAX_TIMEOUT_SECS);
        let rpc_timeout = Duration::from_secs(timeout_secs.saturating_add(15));
        Self::request_remote_exec_approval_with_timeout(
            rpc,
            task_id,
            title,
            summary,
            timeout_secs,
            rpc_timeout,
        )
        .await
    }

    /// Testable form with an explicit transport timeout / approval timeout.
    pub(super) async fn request_remote_exec_approval_with_timeout(
        rpc: &RpcClient,
        task_id: String,
        title: String,
        summary: String,
        approval_timeout_secs: u64,
        transport_timeout: Duration,
    ) -> bool {
        let params = PermissionRequestParams {
            task_id,
            title: truncate_chars(&title, APPROVAL_TITLE_MAX_CHARS),
            kind: Some("exec".to_string()),
            summary: truncate_chars(&summary, APPROVAL_SUMMARY_MAX_CHARS),
            timeout_secs: Some(
                approval_timeout_secs.clamp(APPROVAL_MIN_TIMEOUT_SECS, APPROVAL_MAX_TIMEOUT_SECS),
            ),
        };
        let Ok(payload) = serde_json::to_value(&params) else {
            return false;
        };
        matches!(
            tokio::time::timeout(transport_timeout, rpc.request("fleet/permission_request", payload))
                .await,
            Ok(Ok(ref value)) if value.get("decision").and_then(Value::as_str) == Some("allow")
        )
    }

    /// `fleet/exec_stream`: same gates as `harness/tool_call {name: "shell"}` (draining, inflight
    /// capacity, tool allowlist, non-interactive permission policy, workspace guard + sandbox),
    /// but output is streamed as `fleet/exec_out` notifications while the command runs.
    pub(super) async fn handle_exec_stream(&self, req: IncomingRequest) {
        if self.draining.load(Ordering::SeqCst) {
            let _ = req
                .responder
                .err(ERR_WORKER_BUSY, "worker is draining")
                .await;
            return;
        }
        let Ok(_permit) = self.inflight_sem.clone().try_acquire_owned() else {
            let _ = req
                .responder
                .err(ERR_WORKER_BUSY, "worker inflight capacity reached")
                .await;
            return;
        };
        let params: ExecStreamParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        if params.exec_id.trim().is_empty() || params.exec_id.len() > 128 {
            let _ = req
                .responder
                .err(ERR_INVALID_PARAMS, "exec_id must be 1..=128 bytes")
                .await;
            return;
        }
        if let Err((code, msg)) = self.check_tool_allowed("shell") {
            let _ = req.responder.err(code, msg).await;
            return;
        }
        // auto-all runs directly; ask is routed to the F18 approval queue; everything else is
        // denied immediately.
        let permission = self.permission_mode().await;
        if permission != PermissionMode::AutoAll {
            if permission == PermissionMode::Ask {
                let approved = Self::request_remote_exec_approval(
                    &self.rpc,
                    format!("exec:{}", params.exec_id),
                    format!(
                        "exec: {}",
                        truncate_chars(&params.command, APPROVAL_TITLE_MAX_CHARS)
                    ),
                    params.command.clone(),
                    self.cfg.approval_timeout_secs,
                )
                .await;
                if !approved {
                    let _ = req
                        .responder
                        .err(
                            ERR_DENIED,
                            with_hint(
                                "permission denied for shell: remote approval was denied or timed out",
                            ),
                        )
                        .await;
                    return;
                }
                wlog!(self, "exec approved remotely id={}", params.exec_id);
            } else {
                let denial = format!(
                    "permission denied for shell in permission mode {permission} (start the worker with --permission auto-all or ask)"
                );
                let _ = req.responder.err(ERR_DENIED, with_hint(denial)).await;
                return;
            }
        }

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let exec_summary = truncate_chars(&params.command, PROCESS_SUMMARY_MAX_CHARS);
        {
            let mut execs = self.active_execs.lock().await;
            if execs.contains_key(&params.exec_id) {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("duplicate exec_id `{}`", params.exec_id),
                    )
                    .await;
                return;
            }
            execs.insert(
                params.exec_id.clone(),
                ActiveExecEntry {
                    cancel_tx,
                    started_ms: now_ms(),
                    summary: exec_summary,
                },
            );
        }
        wlog!(self, "exec start id={}", params.exec_id);

        let (chunk_tx, mut chunk_rx) = mpsc::channel::<ShellChunk>(64);
        let fwd_rpc = self.rpc.clone();
        let fwd_id = params.exec_id.clone();
        let forwarder = tokio::spawn(async move {
            let mut sent: u64 = 0;
            while let Some(chunk) = chunk_rx.recv().await {
                let payload = match chunk {
                    ShellChunk::Data(stream, data) => json!({
                        "exec_id": fwd_id,
                        "stream": stream.as_str(),
                        "b64": b64_encode(&data),
                    }),
                    ShellChunk::Gap(n) => json!({ "exec_id": fwd_id, "gap": n }),
                };
                if fwd_rpc.notify("fleet/exec_out", payload).await.is_err() {
                    break;
                }
                sent += 1;
            }
            sent
        });

        let max_bytes = params
            .max_bytes
            .unwrap_or(EXEC_DEFAULT_MAX_BYTES)
            .min(EXEC_HARD_MAX_BYTES);
        let timeout_ms = params.timeout_ms.unwrap_or(30_000);
        let res = run_shell_streaming(
            &self.guard,
            ShellArgs {
                command: params.command,
                cwd: params.cwd,
                timeout_ms: Some(timeout_ms),
                max_output: None,
                sandbox: None,
            },
            chunk_tx,
            cancel_rx,
            EXEC_CHUNK_BYTES,
            max_bytes,
        )
        .await;
        // All output notifications are written before the reply.
        // `chunks` lets the server wait until it has routed every notification (the response
        // is not ordered with the notification queue on the server). Omitted if the forwarder
        // did not finish, which makes the server fall back to its grace wait.
        let chunks = match tokio::time::timeout(Duration::from_secs(10), forwarder).await {
            Ok(Ok(n)) => Some(n),
            _ => None,
        };
        self.active_execs.lock().await.remove(&params.exec_id);

        match res {
            Ok(exit) => {
                let status = if exit.cancelled {
                    "cancelled"
                } else if exit.timed_out {
                    "timeout"
                } else if exit.exit_code == Some(0) {
                    "ok"
                } else {
                    "failed"
                };
                wlog!(
                    self,
                    "exec end id={} status={} duration_ms={}",
                    params.exec_id,
                    status,
                    exit.duration_ms
                );
                let mut reply = json!({
                    "exec_id": params.exec_id,
                    "status": status,
                    "exitCode": exit.exit_code,
                    "summary": exit.summary,
                    "duration_ms": exit.duration_ms,
                    "sandbox": exit.sandbox,
                    "total_bytes": exit.total_bytes,
                    "dropped_bytes": exit.dropped_bytes,
                });
                if let Some(n) = chunks {
                    reply["chunks"] = json!(n);
                }
                let _ = req.responder.ok(reply).await;
            }
            Err(err) => {
                wlog!(self, error: "exec error id={}: {err:#}", params.exec_id);
                let _ = req.responder.err(-32000, format!("{err:#}")).await;
            }
        }
    }

    pub(super) async fn handle_exec_cancel(&self, req: IncomingRequest) {
        let params: ExecCancelParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let found = match self.active_execs.lock().await.get(&params.exec_id) {
            Some(entry) => {
                let _ = entry.cancel_tx.send(true);
                true
            }
            None => false,
        };
        wlog!(self, "exec cancel id={} found={}", params.exec_id, found);
        let _ = req.responder.ok(json!({ "cancelled": found })).await;
    }
}
