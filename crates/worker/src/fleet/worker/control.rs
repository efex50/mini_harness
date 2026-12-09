use super::*;

impl WorkerRuntime {
    pub(super) fn settings_snapshot(&self) -> ManagedWorkerSettings {
        harness_core::sync::read_or_recover(&self.managed, "managed settings").clone()
    }

    pub(super) async fn permission_mode(&self) -> PermissionMode {
        *self.permission.read().await
    }

    /// Handles worker/configure (U3): updates a managed worker at runtime and persists the result.
    pub(super) async fn handle_configure(&self, req: IncomingRequest) {
        if !self.cfg.managed {
            wlog!(self, warn: "worker/configure rejected (worker is not managed)");
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "this worker is not managed; restart it with --managed to allow panel configuration",
                )
                .await;
            return;
        }
        let params: WorkerConfigureParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let mut next = self.settings_snapshot();
        if let Some(raw) = params.permission {
            let Some(permission) = PermissionMode::parse(&raw) else {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("invalid permission {raw} (use auto-read, plan, ask or auto-all)"),
                    )
                    .await;
                return;
            };
            if permission_rank(permission) > permission_rank(self.cfg.max_permission) {
                let msg = format!(
                    "permission {} exceeds this worker's --max-permission {}",
                    permission, self.cfg.max_permission
                );
                wlog!(self, warn: "{msg}");
                let _ = req.responder.err(ERR_DENIED, msg).await;
                return;
            }
            next.permission = permission;
        }
        if let Some(v) = params.allow_remote_shell {
            next.allow_remote_shell = v;
        }
        if let Some(v) = params.allow_remote_upload {
            next.allow_remote_upload = v;
        }
        if let Some(v) = params.allow_remote_control {
            next.allow_remote_control = v;
        }
        if let Some(max_tasks) = params.max_tasks {
            if !(1..=MAX_MANAGED_TASKS).contains(&max_tasks) {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("max_tasks must be 1..={MAX_MANAGED_TASKS}"),
                    )
                    .await;
                return;
            }
            next.max_tasks = max_tasks;
        }
        if let Some(tags) = params.tags {
            if let Err(msg) = validate_managed_tags(&tags) {
                let _ = req.responder.err(ERR_INVALID_PARAMS, msg).await;
                return;
            }
            next.tags = tags;
        }
        let Some(path) = self.cfg.managed_config_file.as_deref() else {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "worker has --managed but no --managed-config-file; cannot persist settings",
                )
                .await;
            return;
        };
        if let Err(err) = save_managed_settings(path, &next) {
            wlog!(self, error: "failed to persist managed settings: {err:#}");
            let _ = req
                .responder
                .err(
                    -32000,
                    harness_core::fleet::redact::redact_secrets(&format!(
                        "failed to persist managed settings: {err:#}"
                    )),
                )
                .await;
            return;
        }
        *self.permission.write().await = next.permission;
        *harness_core::sync::write_or_recover(&self.managed, "managed settings") = next.clone();
        wlog!(
            self,
            "configure permission={} shell={} upload={} control={} max_tasks={} tags={:?}",
            next.permission,
            next.allow_remote_shell,
            next.allow_remote_upload,
            next.allow_remote_control,
            next.max_tasks,
            next.tags
        );
        let result = WorkerConfigureResult {
            permission: next.permission.to_string(),
            max_permission: self.cfg.max_permission.to_string(),
            allow_remote_shell: next.allow_remote_shell,
            allow_remote_upload: next.allow_remote_upload,
            allow_remote_control: next.allow_remote_control,
            max_tasks: next.max_tasks,
            tags: next.tags,
        };
        let _ = req
            .responder
            .ok(serde_json::to_value(result).unwrap_or(Value::Null))
            .await;
    }

    /// R7: collects the detailed inventory off the async runtime. Replies
    /// `{unchanged: true}` when the content hash equals `known_sha256`.
    pub(super) async fn handle_inventory_collect(&self, req: IncomingRequest) {
        let known = req
            .params
            .get("known_sha256")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        match tokio::task::spawn_blocking(crate::inventory::collect).await {
            Ok(inv) => {
                let value = if known.as_deref() == Some(inv.sha256.as_str()) {
                    json!({
                        "unchanged": true,
                        "sha256": inv.sha256,
                        "collected_at_unix": inv.collected_at_unix,
                    })
                } else {
                    json!({ "unchanged": false, "inventory": inv })
                };
                let _ = req.responder.ok(value).await;
            }
            Err(err) => {
                let _ = req
                    .responder
                    .err(-32000, format!("inventory collection failed: {err}"))
                    .await;
            }
        }
    }

    pub(super) async fn collect_health(&self) -> WorkerHealth {
        const HEALTH_CACHE_TTL: Duration = Duration::from_secs(10);
        let mut h = {
            let mut cache = self.health_cache.lock().await;
            if let Some((at, cached)) = cache.as_ref()
                && at.elapsed() < HEALTH_CACHE_TTL
            {
                cached.clone()
            } else {
                let collected = health::collect(self.guard.root());
                *cache = Some((Instant::now(), collected.clone()));
                collected
            }
        };
        h.worker_uptime_secs = Some(self.started_at.elapsed().as_secs());
        h.acp_tasks = u32::try_from(self.active_tasks.lock().await.len()).ok();
        h.execs = u32::try_from(self.active_execs.lock().await.len()).ok();
        h
    }

    /// Remote lifecycle control (`worker/control`). Opt-in via `--allow-remote-control`.
    ///
    /// `restart` exits with [`WORKER_RESTART_EXIT_CODE`]; a supervisor (systemd
    /// `Restart=on-failure` / `Restart=always`) is expected to start the worker again.
    pub(super) async fn handle_control(&self, req: IncomingRequest) {
        if !self.settings_snapshot().allow_remote_control {
            wlog!(self, warn: "control action denied (remote control disabled)");
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "remote control is disabled on this worker (start it with --allow-remote-control)",
                )
                .await;
            return;
        }
        let params: ControlParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let exit_code = match params.action {
            ControlAction::Drain => {
                self.draining.store(true, Ordering::SeqCst);
                None
            }
            ControlAction::Undrain => {
                self.draining.store(false, Ordering::SeqCst);
                None
            }
            ControlAction::Shutdown => Some(0),
            ControlAction::Restart => Some(WORKER_RESTART_EXIT_CODE),
        };
        if exit_code.is_some() {
            // Stop accepting new work immediately; the connection loop does the graceful drain.
            self.draining.store(true, Ordering::SeqCst);
        }
        wlog!(
            self,
            "control action={} draining={}",
            params.action.as_str(),
            self.draining.load(Ordering::SeqCst)
        );
        let _ = req
            .responder
            .ok(json!({
                "ok": true,
                "action": params.action.as_str(),
                "draining": self.draining.load(Ordering::SeqCst),
            }))
            .await;
        if let Some(code) = exit_code {
            let _ = self.exit_tx.send(Some(code));
        }
    }

    pub(super) async fn handle_logs(&self, req: IncomingRequest) {
        let params: WorkerLogsParams = if req.params.is_null() {
            WorkerLogsParams::default()
        } else {
            match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(err) => {
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                        .await;
                    return;
                }
            }
        };
        let lines = self.log.query(params.since_ts_ms, params.limit);
        let _ = req.responder.ok(json!({ "lines": lines })).await;
    }

    pub(super) async fn handle_processes(&self, req: IncomingRequest) {
        let mut processes = Vec::new();
        {
            let tasks = self.active_tasks.lock().await;
            for (id, entry) in tasks.iter() {
                processes.push(WorkerProcess {
                    kind: "prompt".to_string(),
                    id: id.clone(),
                    started_ms: entry.started_ms,
                    pid: None,
                    summary: entry.summary.clone(),
                });
            }
        }
        {
            let execs = self.active_execs.lock().await;
            for (id, entry) in execs.iter() {
                processes.push(WorkerProcess {
                    kind: "exec".to_string(),
                    id: id.clone(),
                    started_ms: entry.started_ms,
                    pid: None,
                    summary: entry.summary.clone(),
                });
            }
        }
        #[cfg(all(unix, feature = "shell-pty"))]
        {
            let shells = self.active_shells.lock().await;
            for (id, ctrl) in shells.iter() {
                processes.push(WorkerProcess {
                    kind: "shell".to_string(),
                    id: id.clone(),
                    started_ms: ctrl.started_ms,
                    pid: ctrl.pid,
                    summary: ctrl.sandbox.clone(),
                });
            }
        }
        processes.sort_by(|a, b| {
            a.started_ms
                .cmp(&b.started_ms)
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| a.id.cmp(&b.id))
        });
        let _ = req.responder.ok(json!({ "processes": processes })).await;
    }

    pub(super) async fn handle_kill(&self, req: IncomingRequest) {
        let params: WorkerKillParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        if params.id.trim().is_empty() {
            let _ = req
                .responder
                .err(ERR_INVALID_PARAMS, "id must be non-empty")
                .await;
            return;
        }
        let killed = match params.kind.as_str() {
            "prompt" => {
                if let Some(entry) = self.active_tasks.lock().await.get(&params.id).cloned() {
                    let _ = entry.cancel_tx.send(true);
                    true
                } else {
                    false
                }
            }
            "exec" => {
                if let Some(entry) = self.active_execs.lock().await.get(&params.id).cloned() {
                    let _ = entry.cancel_tx.send(true);
                    true
                } else {
                    false
                }
            }
            "shell" => {
                if !self.settings_snapshot().allow_remote_shell {
                    wlog!(
                        self,
                        warn: "kill shell denied id={} (remote shell disabled)",
                        params.id
                    );
                    let _ = req
                        .responder
                        .err(
                            ERR_DENIED,
                            "remote shell is disabled on this worker (start it with --allow-remote-shell)",
                        )
                        .await;
                    return;
                }
                #[cfg(not(all(unix, feature = "shell-pty")))]
                {
                    false
                }
                #[cfg(all(unix, feature = "shell-pty"))]
                {
                    let ctrl = self.active_shells.lock().await.get(&params.id).cloned();
                    if let Some(ctrl) = ctrl {
                        let mut done_rx = ctrl.done_tx.subscribe();
                        ctrl.request_close("killed by admin");
                        let _ = tokio::time::timeout(
                            Duration::from_secs(2),
                            done_rx.wait_for(|&done| done),
                        )
                        .await;
                        true
                    } else {
                        false
                    }
                }
            }
            other => {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("invalid process kind `{other}` (expected prompt|exec|shell)"),
                    )
                    .await;
                return;
            }
        };
        if killed {
            wlog!(self, warn: "kill kind={} id={} killed=true", params.kind, params.id);
        } else {
            wlog!(
                self,
                "kill kind={} id={} killed=false",
                params.kind,
                params.id
            );
        }
        let _ = req.responder.ok(json!({ "killed": killed })).await;
    }

    pub(super) async fn handle_self_update(&self, req: IncomingRequest) {
        if !self.cfg.allow_self_update {
            let _ = req
                .responder
                .err(ERR_DENIED, "self-update is disabled on this worker")
                .await;
            return;
        }
        let params: SelfUpdateParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let manifest_bytes = match b64_decode(&params.manifest_b64) {
            Some(b) => b,
            None => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, "manifest_b64 is not valid base64")
                    .await;
                return;
            }
        };
        let manifest = match crate::update::UpdateManifest::from_bytes(&manifest_bytes) {
            Ok(m) => m,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid manifest: {err:#}"))
                    .await;
                return;
            }
        };
        let keys = if self.cfg.update_pubkeys.is_empty() {
            crate::update::configured_pubkeys()
        } else {
            self.cfg.update_pubkeys.clone()
        };
        let target = params.target.unwrap_or_else(default_update_target);
        let current = env!("CARGO_PKG_VERSION");
        let artifact = match manifest.verify(
            &manifest_bytes,
            &params.signature,
            &keys,
            current,
            &target,
            now_ms() / 1000,
        ) {
            Ok(a) => a,
            Err(err) => {
                wlog!(self, warn: "self-update rejected: {err:#}");
                let _ = req
                    .responder
                    .err(ERR_DENIED, format!("update rejected: {err:#}"))
                    .await;
                return;
            }
        };
        let artifact_bytes = match crate::update::read_artifact_bytes(
            &artifact,
            params.artifact_b64.as_deref(),
            params.artifact_path.as_deref(),
        ) {
            Ok(b) => b,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("update artifact: {err:#}"))
                    .await;
                return;
            }
        };
        let target_bin = match std::env::current_exe() {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(-32000, format!("cannot resolve current executable: {err}"))
                    .await;
                return;
            }
        };
        let pending_path = default_update_pending_path(&self.cfg);
        let staged = match crate::update::stage_artifact(&artifact_bytes, &artifact, &target_bin) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(-32000, format!("failed to stage update: {err:#}"))
                    .await;
                return;
            }
        };
        let pending = match crate::update::install_staged(
            &staged,
            &target_bin,
            &pending_path,
            current,
            &manifest.version,
        ) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(-32000, format!("failed to install update: {err:#}"))
                    .await;
                return;
            }
        };
        wlog!(
            self,
            "self-update installed version={} backup={} restart={}",
            manifest.version,
            pending.backup,
            params.restart
        );
        let _ = req
            .responder
            .ok(json!({
                "ok": true,
                "from": current,
                "to": manifest.version,
                "channel": manifest.channel,
                "backup": pending.backup,
                "restart": params.restart,
            }))
            .await;
        if params.restart {
            let _ = self.exit_tx.send(Some(WORKER_RESTART_EXIT_CODE));
        }
    }

    pub(super) async fn handle_os_updates(&self, req: IncomingRequest) {
        let status = crate::update::collect_os_update_status().await;
        if let Some(ref err) = status.error {
            wlog!(self, warn: "OS update check: {err}");
        }
        let _ = req.responder.ok(json!(status)).await;
    }
}
