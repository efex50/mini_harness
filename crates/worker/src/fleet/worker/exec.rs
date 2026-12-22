use super::*;

#[cfg(any(not(feature = "acp"), test))]
pub(super) fn is_worker_read_tool(name: &str) -> bool {
    workspace_tool_descriptor(name).is_some_and(|desc| {
        desc.supports(WorkspaceSurface::FleetWorker)
            && desc.meta.access == harness_core::tools::AccessClass::Read
    })
}

pub(super) fn is_worker_shell_tool(name: &str) -> bool {
    workspace_tool_descriptor(name).is_some_and(|desc| {
        desc.supports(WorkspaceSurface::FleetWorker) && desc.worker_rule == Some(WorkerRule::Shell)
    })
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
    fn validate_legacy_shell_args(&self, args: &Value) -> anyhow::Result<()> {
        if args.get("sandbox").and_then(Value::as_bool) == Some(false) {
            anyhow::bail!("scoped shell requires a sandbox");
        }
        let raw_cwd = args.get("cwd").and_then(Value::as_str).unwrap_or(".");
        let target = self.guard.resolve_existing_with(raw_cwd, false)?;
        self.guard.check_not_secret(&target, raw_cwd)?;
        if !target.is_dir() {
            anyhow::bail!("cwd is not a directory");
        }
        if self
            .protected
            .iter()
            .any(|p| p.starts_with(&target) || target.starts_with(p))
        {
            anyhow::bail!("target overlaps a protected worker path");
        }
        Ok(())
    }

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
        if is_worker_shell_tool(&params.name) {
            let permission = self.permission.read().await;
            if *permission == PermissionMode::Ask {
                if let Err(err) = self.validate_legacy_shell_args(&params.arguments) {
                    drop(permission);
                    let _ = req
                        .responder
                        .ok(json!({
                            "output": format!("{err:#}"),
                            "isError": true
                        }))
                        .await;
                    return;
                }
                if params.pre_approved {
                    wlog!(
                        self,
                        "tool_call shell pre-approved by server id={}",
                        params.exec_id.as_deref().unwrap_or("-")
                    );
                    drop(permission);
                } else {
                    drop(permission);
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
                    let post_perm = self.permission.read().await;
                    if !matches!(*post_perm, PermissionMode::Ask | PermissionMode::AutoAll) {
                        let mode = *post_perm;
                        drop(post_perm);
                        let _ = req
                            .responder
                            .ok(json!({
                                "output": with_hint(format!(
                                    "permission denied for shell: worker permission mode changed to {mode}"
                                )),
                                "isError": true
                            }))
                            .await;
                        return;
                    }
                    if let Err(err) = self.validate_legacy_shell_args(&params.arguments) {
                        drop(post_perm);
                        let _ = req
                            .responder
                            .ok(json!({
                                "output": format!("{err:#}"),
                                "isError": true
                            }))
                            .await;
                        return;
                    }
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
                    .ok(json!({
                        "output": harness_core::fleet::redact::redact_secrets(&res.output),
                        "isError": res.is_error
                    }))
                    .await;
                return;
            }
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
                .execute_core_tool_call(
                    &params.name,
                    params.arguments,
                    params.exec_id.as_deref(),
                    params.pre_approved,
                )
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
        pre_approved: bool,
    ) -> Value {
        let denied = |msg: String| json!({ "output": msg, "isError": true });
        let permission = self.permission.read().await;
        if *permission == PermissionMode::Ask {
            if !is_worker_shell_tool(name) {
                return denied(with_hint(format!(
                    "tool '{name}' requires approval in ask mode (worker-lite only forwards exec approvals)"
                )));
            }
            if let Err(err) = self.validate_legacy_shell_args(&args) {
                return denied(format!("{err:#}"));
            }
            if pre_approved {
                wlog!(
                    self,
                    "tool_call shell pre-approved by server id={}",
                    exec_id.unwrap_or("-")
                );
                drop(permission);
            } else {
                drop(permission);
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
                let post_perm = self.permission.read().await;
                if !matches!(*post_perm, PermissionMode::Ask | PermissionMode::AutoAll) {
                    return denied(with_hint(format!(
                        "permission denied for shell: worker permission mode changed to {}",
                        *post_perm
                    )));
                }
                if let Err(err) = self.validate_legacy_shell_args(&args) {
                    return denied(format!("{err:#}"));
                }
            }
            let res = harness_core::tools::execute_workspace_tool(
                WorkspaceSurface::FleetWorker,
                &self.guard,
                name,
                args,
            )
            .await;
            return json!({
                "output": harness_core::fleet::redact::redact_secrets(&res.output),
                "isError": res.is_error
            });
        }
        let perm_val = *permission;
        drop(permission);
        let allowed = match perm_val {
            _ if is_worker_read_tool(name) => true,
            PermissionMode::AutoAll => true,
            PermissionMode::AutoRead | PermissionMode::Plan | PermissionMode::Ask => false,
        };
        if !allowed {
            return denied(format!(
                "tool '{name}' requires approval; denied in permission mode '{}' (worker-lite has no interactive approval)",
                perm_val
            ));
        }
        let res = harness_core::tools::execute_workspace_tool(
            WorkspaceSurface::FleetWorker,
            &self.guard,
            name,
            args,
        )
        .await;
        json!({
            "output": harness_core::fleet::redact::redact_secrets(&res.output),
            "isError": res.is_error
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_worker_cfg(cwd: PathBuf, permission: PermissionMode) -> WorkerConfig {
        WorkerConfig {
            server: "127.0.0.1:0".to_string(),
            token: None,
            activation_token: None,
            activation_token_file: None,
            identity_file: None,
            worker_name: None,
            rotate_key: false,
            reactivate: false,
            pair: false,
            tls: None,
            id: "test-worker".to_string(),
            tags: vec![],
            cwd,
            permission,
            managed: false,
            max_permission: permission,
            managed_config_file: None,
            allow_outside_workspace: false,
            max_project_escape: MaxProjectEscape::None,
            allow_task_subagents: false,
            allow_project_auto_all: false,
            allow_tools: None,
            allow_prompt: true,
            max_tasks: 2,
            max_inflight: 4,
            max_task_secs: 60,
            approval_timeout_secs: crate::fleet::proto::APPROVAL_DEFAULT_TIMEOUT_SECS,
            resume_stale_ttl_secs: 172_800,
            persist_history: false,
            allow_remote_control: false,
            allow_remote_shell: false,
            allow_remote_upload: false,
            max_shells: 2,
            shell_idle_secs: 900,
            shell_max_secs: 0,
            policy_file: None,
            policy_keys_dir: None,
            audit_log_file: None,
            allow_port_forward: PortAllowlist::default(),
            allow_unattended_desktop: false,
            desktop_consent_cmd: None,
            kvkk_policy_file: None,
            access_log_file: None,
            running_tasks_file: None,
            update_pubkeys: Vec::new(),
            allow_self_update: true,
        }
    }

    fn write_private_file(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    async fn spawn_exec_rt(
        cfg: WorkerConfig,
    ) -> (
        RpcClient,
        mpsc::UnboundedReceiver<IncomingRequest>,
        tokio::task::JoinHandle<()>,
        Arc<WorkerRuntime>,
    ) {
        let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
        let (worker_stream, peer_stream) = tokio::io::duplex(64 * 1024);
        let (w_read, w_write) = tokio::io::split(worker_stream);
        let (p_read, p_write) = tokio::io::split(peer_stream);
        let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
            RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
        let (peer_rpc, peer_req_rx, _peer_notif_rx) =
            RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
        let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
        let rt_out = Arc::clone(&rt);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    maybe_req = worker_req_rx.recv() => {
                        let Some(req) = maybe_req else { break; };
                        let r = Arc::clone(&rt);
                        tokio::spawn(async move { r.handle_request(req).await });
                    }
                    maybe_notif = worker_notif_rx.recv() => {
                        let Some(notif) = maybe_notif else { break; };
                        rt.handle_notification(notif).await;
                    }
                }
            }
        });
        (peer_rpc, peer_req_rx, task, rt_out)
    }

    #[tokio::test]
    async fn pre_approved_legacy_shell_skips_prompt_in_ask_and_enforces_safety_gates() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(root.join(".env")).unwrap();
        std::fs::create_dir_all(root.join(".local/share")).unwrap();
        let id_file = root.join(".local/share/worker-identity.json");
        write_private_file(&id_file, "IDENTITY_SENTINEL");

        let mut cfg = test_worker_cfg(root.clone(), PermissionMode::Ask);
        cfg.identity_file = Some(id_file);
        cfg.allow_outside_workspace = true;
        let (peer, mut requests, task, _rt) = spawn_exec_rt(cfg).await;

        let secret = "mht_execPreApprovedSecret123456789";
        let ok = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "shell",
                    "arguments": { "command": format!("echo ok {secret}"), "cwd": "sub" },
                    "exec_id": "legacy-pre-1",
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(ok["isError"], false, "{ok}");
        let out = ok["output"].as_str().unwrap();
        assert!(out.contains("ok [REDACTED]"), "{out}");
        assert!(!out.contains(secret), "{out}");
        assert!(requests.try_recv().is_err());

        // sandbox=false is still rejected even when pre_approved=true.
        let no_sb = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "shell",
                    "arguments": { "command": "echo hi", "cwd": "sub", "sandbox": false },
                    "exec_id": "legacy-pre-nosb",
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(no_sb["isError"], true, "{no_sb}");
        assert!(
            no_sb["output"]
                .as_str()
                .unwrap()
                .contains("scoped shell requires a sandbox"),
            "{no_sb}"
        );

        // Protected path and secret cwd are still rejected.
        let prot = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "shell",
                    "arguments": { "command": "pwd", "cwd": ".local/share" },
                    "exec_id": "legacy-pre-prot",
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(prot["isError"], true, "{prot}");
        assert!(
            prot["output"]
                .as_str()
                .unwrap()
                .contains("protected worker path"),
            "{prot}"
        );

        let sec_cwd = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "shell",
                    "arguments": { "command": "pwd", "cwd": ".env" },
                    "exec_id": "legacy-pre-sec",
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(sec_cwd["isError"], true, "{sec_cwd}");
        assert!(
            sec_cwd["output"].as_str().unwrap().contains("secret file"),
            "{sec_cwd}"
        );
        assert!(requests.try_recv().is_err());
        task.abort();

        // Policy + lease + timeout clamp are still enforced on harness/tool_call.
        let p_work = tempfile::tempdir().unwrap();
        let p_state = tempfile::tempdir().unwrap();
        let p_root = p_work.path().canonicalize().unwrap();
        let policy_path = p_state.path().join("policy.toml");
        write_private_file(
            &policy_path,
            "serial = 1\nmax_lease_ttl_secs = 1\nallow_free_exec = true\nrequire_lease = [\"shell\"]\n",
        );
        let mut p_cfg = test_worker_cfg(p_root, PermissionMode::Ask);
        p_cfg.policy_file = Some(policy_path);
        p_cfg.audit_log_file = Some(p_state.path().join("audit.jsonl"));
        p_cfg.identity_file = Some(p_state.path().join("identity.json"));
        let (peer, mut requests, task, _rt) = spawn_exec_rt(p_cfg).await;

        let err = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "shell",
                    "arguments": { "command": "echo hi" },
                    "exec_id": "legacy-pol-1",
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("lease"), "{err:#}");

        let now = now_ms() / 1000;
        peer.request(
            "worker/lease_grant",
            json!({
                "lease_id": "ls-leg-1",
                "task_id": "t-leg-1",
                "principal": "user:alice",
                "worker_id": "test-worker",
                "capability": "shell",
                "issued_at": now,
                "expires_at": now + 60,
            }),
        )
        .await
        .unwrap();
        let clamped = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "shell",
                    "arguments": { "command": "sleep 5", "timeout_ms": 10000 },
                    "exec_id": "legacy-pol-2",
                    "lease": {
                        "task_id": "t-leg-1",
                        "principal": "user:alice",
                        "lease_id": "ls-leg-1",
                    },
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(clamped["isError"], true, "{clamped}");
        let msg = clamped["output"].as_str().unwrap();
        assert!(msg.contains("command timed out after"), "{msg}");
        let after = msg.split("command timed out after ").nth(1).unwrap();
        let ms: u64 = after.split(" ms").next().unwrap().parse().unwrap();
        assert!(ms <= 1000, "expected clamped timeout <= 1000ms, got {ms}");
        assert!(requests.try_recv().is_err());
        task.abort();
    }

    #[tokio::test]
    async fn unapproved_legacy_shell_prompts_and_edit_read_plan_drain_deny() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        std::fs::write(root.join("a.txt"), "hello").unwrap();

        let (peer, mut requests, task, rt) =
            spawn_exec_rt(test_worker_cfg(root.clone(), PermissionMode::Ask)).await;

        // 1. Ask + shell + pre_approved=false still prompts via fleet/permission_request.
        let call = {
            let peer = peer.clone();
            tokio::spawn(async move {
                peer.request(
                    "harness/tool_call",
                    json!({
                        "name": "shell",
                        "arguments": { "command": "echo hi" },
                        "exec_id": "legacy-ask-no-pre",
                        "pre_approved": false,
                    }),
                )
                .await
                .unwrap()
            })
        };
        let req = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(req.method, "fleet/permission_request");
        assert_eq!(req.params["task_id"], "exec:legacy-ask-no-pre");
        req.responder
            .ok(json!({ "decision": "deny" }))
            .await
            .unwrap();
        let denied = call.await.unwrap();
        assert_eq!(denied["isError"], true, "{denied}");

        // 2. Ask + edit + pre_approved=true does NOT bypass approval/denial.
        let edit_res = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "edit",
                    "arguments": { "path": "a.txt", "old_text": "hello", "new_text": "pwned" },
                    "exec_id": "legacy-ask-edit",
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(edit_res["isError"], true, "{edit_res}");
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "hello"
        );

        // 3. Draining rejects pre_approved=true shell.
        rt.draining.store(true, Ordering::SeqCst);
        let drain_err = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "shell",
                    "arguments": { "command": "echo hi" },
                    "exec_id": "legacy-drain",
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{drain_err:#}").contains("draining"),
            "{drain_err:#}"
        );
        assert!(requests.try_recv().is_err());
        task.abort();

        // 4. AutoRead and Plan still deny pre_approved=true shell.
        for mode in [PermissionMode::AutoRead, PermissionMode::Plan] {
            let (peer, mut reqs, task, _rt) =
                spawn_exec_rt(test_worker_cfg(root.clone(), mode)).await;
            let res = peer
                .request(
                    "harness/tool_call",
                    json!({
                        "name": "shell",
                        "arguments": { "command": "echo hi" },
                        "exec_id": "legacy-ro",
                        "pre_approved": true,
                    }),
                )
                .await
                .unwrap();
            assert_eq!(res["isError"], true, "{mode}: {res}");
            assert!(reqs.try_recv().is_err());
            task.abort();
        }

        // 5. worker-lite (`#[cfg(not(feature = "acp"))]`) direct path enforces the same rules.
        #[cfg(not(feature = "acp"))]
        {
            let (_peer, mut reqs, task, rt) =
                spawn_exec_rt(test_worker_cfg(root.clone(), PermissionMode::Ask)).await;
            let ok = rt
                .execute_core_tool_call(
                    "shell",
                    json!({ "command": "echo lite mht_liteSecretValue12345678" }),
                    Some("lite-1"),
                    true,
                )
                .await;
            assert_eq!(ok["isError"], false, "{ok}");
            assert!(ok["output"].as_str().unwrap().contains("lite [REDACTED]"));
            assert!(reqs.try_recv().is_err());

            let edit_denied = rt
                .execute_core_tool_call(
                    "edit",
                    json!({ "path": "a.txt", "old_text": "hello", "new_text": "pwned" }),
                    Some("lite-2"),
                    true,
                )
                .await;
            assert_eq!(edit_denied["isError"], true, "{edit_denied}");
            assert_eq!(
                std::fs::read_to_string(root.join("a.txt")).unwrap(),
                "hello"
            );
            task.abort();
        }
    }
}
