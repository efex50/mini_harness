use super::*;

pub(super) struct MainToolExecGuard {
    state: Arc<FleetState>,
    exec_id: String,
}

impl Drop for MainToolExecGuard {
    fn drop(&mut self) {
        self.state
            .main_tool_execs
            .lock()
            .expect("main_tool_execs lock poisoned")
            .remove(&self.exec_id);
    }
}

impl FleetState {
    pub(super) fn register_main_tool_exec(
        self: &Arc<Self>,
        exec_id: &str,
        worker_id: &str,
        worker_conn_id: u64,
    ) -> MainToolExecGuard {
        self.main_tool_execs
            .lock()
            .expect("main_tool_execs lock poisoned")
            .insert(exec_id.to_string(), (worker_id.to_string(), worker_conn_id));
        MainToolExecGuard {
            state: Arc::clone(self),
            exec_id: exec_id.to_string(),
        }
    }

    /// Longest remaining time among pending human approvals raised by the given worker
    /// connection, or `None` when that connection has nothing pending.
    ///
    /// Approvals carry no fan-out / exec id, so correlation is per worker connection
    /// (`worker_id` + `worker_conn_id`).
    pub(crate) fn pending_approval_remaining(
        &self,
        worker_id: &str,
        worker_conn_id: u64,
    ) -> Option<Duration> {
        let now = now_ms();
        self.approvals
            .lock()
            .expect("approvals lock poisoned")
            .values()
            // Already-expired entries never extend a wait, so a stale entry (e.g. its waiter
            // was dropped with the worker connection) cannot keep a call alive forever.
            .filter(|a| {
                a.worker_id == worker_id && a.worker_conn_id == worker_conn_id && a.expires_ms > now
            })
            .map(|a| Duration::from_millis(a.expires_ms - now))
            .max()
    }

    /// Awaits `fut` with a `call_timeout` that does not race a human approval.
    ///
    /// When the deadline fires while the worker connection still has a pending approval
    /// (the worker's policy gate is waiting on a human via `fleet/permission_request`), the
    /// deadline is re-armed to `remaining approval time + call_timeout` (the command still needs
    /// its own run time once approved) instead of failing the call. Approvals expire after at most
    /// `APPROVAL_MAX_TIMEOUT_SECS` and are removed on resolution, so the loop is bounded.
    ///
    /// Correlation is per worker connection, since approvals carry no fan-out id; with several
    /// calls in flight on one worker this can only extend a wait, never shorten it.
    pub(crate) async fn await_with_approval_grace<F: Future>(
        &self,
        worker_id: &str,
        worker_conn_id: u64,
        call_timeout: Duration,
        fut: F,
    ) -> Result<F::Output, tokio::time::error::Elapsed> {
        tokio::pin!(fut);
        let mut deadline = tokio::time::Instant::now() + call_timeout;
        loop {
            match tokio::time::timeout_at(deadline, &mut fut).await {
                Ok(out) => return Ok(out),
                Err(elapsed) => match self.pending_approval_remaining(worker_id, worker_conn_id) {
                    Some(rem) => {
                        deadline = tokio::time::Instant::now() + rem + call_timeout;
                    }
                    None => return Err(elapsed),
                },
            }
        }
    }

    /// Handles a worker `fleet/permission_request` RPC, queuing a pending approval and awaiting
    /// an operator/controller decision or timeout.
    pub async fn handle_permission_request(
        self: &Arc<Self>,
        worker: &Arc<WorkerHandle>,
        params: Value,
    ) -> Value {
        let scope_params = (params.get("kind").and_then(Value::as_str) == Some("scope"))
            .then(|| serde_json::from_value::<ScopeParams>(params.clone()).ok());
        let Ok(req) = serde_json::from_value::<PermissionRequestParams>(params) else {
            return json!({
                "decision": "deny",
                "approval_id": Value::Null,
                "reason": "invalid params",
            });
        };
        let title = truncate_chars_plain(
            &harness_core::fleet::redact::redact_secrets(&req.title),
            APPROVAL_TITLE_MAX_CHARS,
        );
        let summary = truncate_chars_plain(
            &harness_core::fleet::redact::redact_secrets(&req.summary),
            APPROVAL_SUMMARY_MAX_CHARS,
        );
        let timeout_secs = req
            .timeout_secs
            .unwrap_or(APPROVAL_DEFAULT_TIMEOUT_SECS)
            .clamp(APPROVAL_MIN_TIMEOUT_SECS, APPROVAL_MAX_TIMEOUT_SECS);
        let worker_actor = AuditActor::new("worker")
            .token(worker.token_id.clone(), worker.token_name.clone())
            .peer_str(worker.info.peer.clone());

        // Prompt tasks look up their existing TaskEntry; exec approvals use the task id
        // "exec:<exec_id>" and resolve against the live exec registry. Exec approvals have no
        // task event stream, so they are surfaced only through GET /api/approvals.
        let (owner, event_stream) = {
            let tasks = self.tasks.lock().expect("tasks lock poisoned");
            match tasks.get(&req.task_id) {
                Some(entry) => {
                    if entry.worker_id != worker.info.id || entry.worker_conn_id != worker.conn_id {
                        return json!({
                            "decision": "deny",
                            "approval_id": Value::Null,
                            "reason": "unknown task",
                        });
                    }
                    (
                        entry.owner,
                        Some((entry.events.clone(), Arc::clone(&entry.dropped))),
                    )
                }
                None => {
                    drop(tasks);
                    let Some(exec_id) = req.task_id.strip_prefix("exec:").filter(|s| !s.is_empty())
                    else {
                        return json!({
                            "decision": "deny",
                            "approval_id": Value::Null,
                            "reason": "unknown task",
                        });
                    };
                    let mismatched_stream = self
                        .execs
                        .lock()
                        .expect("execs lock poisoned")
                        .get(exec_id)
                        .is_some_and(|exec| {
                            exec.worker_id != worker.info.id
                                || exec.worker_conn_id != worker.conn_id
                        });
                    let mismatched_tool_exec = !mismatched_stream
                        && self
                            .main_tool_execs
                            .lock()
                            .expect("main_tool_execs lock poisoned")
                            .get(exec_id)
                            .is_some_and(|(wid, cid)| {
                                wid != &worker.info.id || *cid != worker.conn_id
                            });
                    if mismatched_stream || mismatched_tool_exec {
                        return json!({
                            "decision": "deny",
                            "approval_id": Value::Null,
                            "reason": "unknown exec",
                        });
                    }
                    // Streamed execs are registered in `execs`; Main-origin `harness/tool_call`
                    // shell execs and `harness/tool_call_v1` remote workspace tool execs are
                    // registered in `main_tool_execs`. Unknown `exec:*` ids may
                    // still queue a human approval on the worker's authenticated connection,
                    // while full-auto auto-allow requires an exact server-issued Main-origin entry.
                    (TaskOwner::Admin(0), None)
                }
            }
        };

        let (title, summary, card) = match scope_params {
            None => (title, summary, None),
            Some(None) => {
                return json!({
                    "decision": "deny",
                    "approval_id": Value::Null,
                    "reason": "invalid scope request",
                });
            }
            Some(Some(params)) => match self.triage_scope(worker, &req.task_id, params).await {
                Err(reply) => return reply,
                Ok(card) => {
                    let access = if card.access == ScopeAccess::Write {
                        "write"
                    } else {
                        "read"
                    };
                    (
                        truncate_chars_plain(
                            &format!("Scope {} {access}: {}", card.level, card.path_canon),
                            APPROVAL_TITLE_MAX_CHARS,
                        ),
                        truncate_chars_plain(
                            &format!(
                                "path: {}\nlevel: {} access: {access} ttl: {}s\nuntrusted reason: {:?}\nbinding: {}",
                                card.path_canon,
                                card.level,
                                card.ttl_secs,
                                card.reason,
                                card.binding_hash
                            ),
                            APPROVAL_SUMMARY_MAX_CHARS,
                        ),
                        Some(card),
                    )
                }
            },
        };

        if let Some(reply) = self
            .try_auto_allow_full_auto(
                worker,
                &req,
                owner,
                &title,
                timeout_secs,
                &worker_actor,
                card.as_ref(),
            )
            .await
        {
            return reply;
        }

        let (approval_id, created_ms, expires_ms, rx) = {
            let mut approvals = self.approvals.lock().expect("approvals lock poisoned");
            let per_task = approvals
                .values()
                .filter(|a| a.task_id == req.task_id)
                .count();
            if approvals.len() >= APPROVAL_MAX_PENDING || per_task >= APPROVAL_MAX_PENDING_PER_TASK
            {
                drop(approvals);
                self.audit.denied(
                    "fleet.approval.request",
                    worker_actor,
                    Some(worker.info.id.clone()),
                    json!({
                        "task_id": req.task_id,
                        "title": title,
                        "kind": req.kind,
                        "timeout_secs": timeout_secs,
                    }),
                    "approval queue full",
                );
                return json!({
                    "decision": "deny",
                    "approval_id": Value::Null,
                    "reason": "approval queue full",
                });
            }

            let approval_id = format!("ap-{}", random_hex(16));
            let created_ms = now_ms();
            let expires_ms = created_ms.saturating_add(timeout_secs.saturating_mul(1000));
            let (tx, rx) = oneshot::channel();
            approvals.insert(
                approval_id.clone(),
                ApprovalEntry {
                    approval_id: approval_id.clone(),
                    task_id: req.task_id.clone(),
                    worker_id: worker.info.id.clone(),
                    worker_conn_id: worker.conn_id,
                    owner,
                    title: title.clone(),
                    kind: req.kind.clone(),
                    summary: summary.clone(),
                    created_ms,
                    expires_ms,
                    reply: tx,
                    scope: card.clone(),
                    recommendation: None,
                },
            );
            (approval_id, created_ms, expires_ms, rx)
        };

        let owner_label = match owner {
            TaskOwner::Admin(_) => "admin".to_string(),
            TaskOwner::Ctl(_) => "ctl".to_string(),
        };
        self.emit_fleet_event(FleetEvent::WorkerApprovalRequested {
            approval_id: approval_id.clone(),
            worker_id: worker.info.id.clone(),
            task_id: (!req.task_id.is_empty()).then(|| req.task_id.clone()),
            owner: owner_label,
            title: title.clone(),
            created_ms,
        });

        let event = json!({
            "type": "permission_request",
            "approval_id": approval_id,
            "title": title,
            // Not `kind`: the admin hub renames the event `type` to `kind`.
            "tool_kind": req.kind,
            "summary": summary,
            "timeout_secs": timeout_secs,
            "expires_ms": expires_ms,
        });
        if let Some((events_tx, dropped)) = event_stream
            && events_tx.try_send(event).is_err()
        {
            dropped.fetch_add(1, Ordering::Relaxed);
        }

        self.audit.ok(
            "fleet.approval.request",
            worker_actor,
            Some(worker.info.id.clone()),
            json!({
                "approval_id": approval_id,
                "task_id": req.task_id,
                "title": title,
                "kind": req.kind,
                "timeout_secs": timeout_secs,
            }),
        );

        let outcome = tokio::time::timeout(Duration::from_secs(timeout_secs), rx).await;
        if let Some(card) = &card {
            if let Ok(Ok(ref resolution)) = outcome {
                let (allowed, full_auto_enabler) = match resolution {
                    ApprovalResolution::Human(allow) => (*allow, None),
                    ApprovalResolution::FullAuto(enabler) => (true, Some(enabler)),
                };
                if allowed {
                    return match self
                        .apply_scope(worker, &req.task_id, card, GrantOrigin::Human)
                        .await
                    {
                        Ok(()) => {
                            if let Some(enabler) = full_auto_enabler {
                                self.record_full_auto_approval_resolution(
                                    &approval_id,
                                    &worker.info.id,
                                    &req.task_id,
                                    owner,
                                    &title,
                                    true,
                                    None,
                                    enabler,
                                );
                            }
                            json!({ "decision": "allow", "approval_id": approval_id })
                        }
                        Err(reason) => {
                            if let Some(enabler) = full_auto_enabler {
                                self.record_full_auto_approval_resolution(
                                    &approval_id,
                                    &worker.info.id,
                                    &req.task_id,
                                    owner,
                                    &title,
                                    false,
                                    Some(&reason),
                                    enabler,
                                );
                            }
                            json!({
                                "decision": "deny",
                                "approval_id": approval_id,
                                "reason": reason,
                            })
                        }
                    };
                }
            }
            let timed_out = outcome.is_err();
            self.deny_scope(
                worker,
                &req.task_id,
                &card.path_canon,
                if timed_out {
                    "scope_expired"
                } else {
                    "scope_denied"
                },
                if timed_out {
                    "timeout"
                } else {
                    "denied by operator"
                },
            );
        }
        match outcome {
            Ok(Ok(ApprovalResolution::Human(true) | ApprovalResolution::FullAuto(_))) => json!({
                "decision": "allow",
                "approval_id": approval_id,
                "reason": Value::Null,
            }),
            Ok(Ok(ApprovalResolution::Human(false))) => json!({
                "decision": "deny",
                "approval_id": approval_id,
                "reason": "denied",
            }),
            Ok(Err(_)) => json!({
                "decision": "deny",
                "approval_id": approval_id,
                "reason": "task finished",
            }),
            Err(_) => {
                let removed = self
                    .approvals
                    .lock()
                    .expect("approvals lock poisoned")
                    .remove(&approval_id);
                if removed.is_some() {
                    self.audit.ok(
                        "fleet.approval.timeout",
                        AuditActor::system(),
                        Some(worker.info.id.clone()),
                        json!({
                            "approval_id": approval_id,
                            "task_id": req.task_id,
                            "decision": "deny",
                        }),
                    );
                    self.emit_task_event(
                        &req.task_id,
                        json!({
                            "type": "permission_resolved",
                            "approval_id": approval_id,
                            "decision": "deny",
                            "by": Value::Null,
                            "reason": "timeout",
                        }),
                    );
                    self.emit_fleet_event(FleetEvent::WorkerApprovalResolved {
                        approval_id: approval_id.clone(),
                        worker_id: worker.info.id.clone(),
                        allowed: false,
                        by: "timeout".to_string(),
                        source: "timeout".to_string(),
                    });
                }
                json!({
                    "decision": "deny",
                    "approval_id": approval_id,
                    "reason": "timeout",
                })
            }
        }
    }

    fn is_main_agent_origin_request(
        &self,
        hub: &crate::main_agent::MainAgentHub,
        worker_id: &str,
        worker_conn_id: u64,
        task_id: &str,
        owner: TaskOwner,
    ) -> bool {
        if let Some(exec_id) = task_id.strip_prefix("exec:") {
            if let Some(exec) = self.execs.lock().expect("execs lock poisoned").get(exec_id) {
                return exec.is_main_origin
                    && exec.worker_id == worker_id
                    && exec.worker_conn_id == worker_conn_id;
            }
            return self
                .main_tool_execs
                .lock()
                .expect("main_tool_execs lock poisoned")
                .get(exec_id)
                .is_some_and(|(wid, cid)| wid == worker_id && *cid == worker_conn_id);
        }
        hub.is_main_origin_task(task_id)
            || matches!(
                owner,
                TaskOwner::Ctl(conn_id) if self.is_main_agent_conn(conn_id)
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_full_auto_approval_resolution(
        &self,
        approval_id: &str,
        worker_id: &str,
        task_id: &str,
        owner: TaskOwner,
        title: &str,
        allowed: bool,
        reason: Option<&str>,
        enabler: &crate::admin::auth::AdminPrincipal,
    ) {
        let decision = if allowed { "allow" } else { "deny" };
        self.emit_fleet_event(FleetEvent::WorkerApprovalResolved {
            approval_id: approval_id.to_string(),
            worker_id: worker_id.to_string(),
            allowed,
            by: "auto:full-auto".to_string(),
            source: "full-auto".to_string(),
        });
        self.emit_task_event(
            task_id,
            json!({
                "type": "permission_resolved",
                "approval_id": approval_id,
                "decision": decision,
                "by": "auto:full-auto",
                "reason": reason,
            }),
        );
        let actor =
            AuditActor::new("auto").token(enabler.token_id.clone(), enabler.token_name.clone());
        let detail = json!({
            "approval_id": approval_id,
            "task_id": task_id,
            "decision": decision,
            "by": "auto:full-auto",
            "mode_enabled_by": enabler.token_name,
            "title": title,
            "owner": owner,
        });
        if allowed {
            self.audit.ok(
                "fleet.approval.resolve",
                actor,
                Some(worker_id.to_string()),
                detail,
            );
        } else {
            self.audit.denied(
                "fleet.approval.resolve",
                actor,
                Some(worker_id.to_string()),
                detail,
                reason.unwrap_or("denied").to_string(),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn try_auto_allow_full_auto(
        self: &Arc<Self>,
        worker: &Arc<WorkerHandle>,
        req: &PermissionRequestParams,
        owner: TaskOwner,
        title: &str,
        timeout_secs: u64,
        worker_actor: &AuditActor,
        card: Option<&ScopeApproval>,
    ) -> Option<Value> {
        let hub = self.main_hub()?;
        if hub.approval_mode() != crate::main_agent::MainApprovalMode::FullAuto {
            return None;
        }
        let enabler = hub.full_auto_enabled_by()?;
        if !self.is_main_agent_origin_request(
            &hub,
            &worker.info.id,
            worker.conn_id,
            &req.task_id,
            owner,
        ) {
            return None;
        }

        let approval_id = format!("ap-{}", random_hex(16));
        self.audit.ok(
            "fleet.approval.request",
            worker_actor.clone(),
            Some(worker.info.id.clone()),
            json!({
                "approval_id": approval_id,
                "task_id": req.task_id,
                "title": title,
                "kind": req.kind,
                "timeout_secs": timeout_secs,
                "auto_resolved": true,
            }),
        );

        if let Some(card) = card {
            return Some(
                match self
                    .apply_scope(worker, &req.task_id, card, GrantOrigin::Human)
                    .await
                {
                    Ok(()) => {
                        self.record_full_auto_approval_resolution(
                            &approval_id,
                            &worker.info.id,
                            &req.task_id,
                            owner,
                            title,
                            true,
                            None,
                            &enabler,
                        );
                        json!({ "decision": "allow", "approval_id": approval_id })
                    }
                    Err(reason) => {
                        self.record_full_auto_approval_resolution(
                            &approval_id,
                            &worker.info.id,
                            &req.task_id,
                            owner,
                            title,
                            false,
                            Some(&reason),
                            &enabler,
                        );
                        json!({
                            "decision": "deny",
                            "approval_id": approval_id,
                            "reason": reason,
                        })
                    }
                },
            );
        }

        self.record_full_auto_approval_resolution(
            &approval_id,
            &worker.info.id,
            &req.task_id,
            owner,
            title,
            true,
            None,
            &enabler,
        );
        Some(json!({
            "decision": "allow",
            "approval_id": approval_id,
            "reason": Value::Null,
        }))
    }

    /// Auto-approves already-pending worker approvals that originated from the Main Agent
    /// when `full-auto` is enabled.
    pub(crate) fn resolve_main_full_auto_pending_approvals(
        &self,
        enabler: &crate::admin::auth::AdminPrincipal,
    ) {
        let Some(hub) = self.main_hub() else {
            return;
        };
        if hub.approval_mode() != crate::main_agent::MainApprovalMode::FullAuto {
            return;
        }
        let candidates: Vec<(String, String, u64, String, TaskOwner)> = {
            let approvals = self.approvals.lock().expect("approvals lock poisoned");
            approvals
                .values()
                .map(|a| {
                    (
                        a.approval_id.clone(),
                        a.worker_id.clone(),
                        a.worker_conn_id,
                        a.task_id.clone(),
                        a.owner,
                    )
                })
                .collect()
        };
        let matching_ids: Vec<String> = candidates
            .into_iter()
            .filter(|(_, worker_id, worker_conn_id, task_id, owner)| {
                self.is_main_agent_origin_request(&hub, worker_id, *worker_conn_id, task_id, *owner)
            })
            .map(|(id, _, _, _, _)| id)
            .collect();
        let entries: Vec<ApprovalEntry> = {
            let mut approvals = self.approvals.lock().expect("approvals lock poisoned");
            matching_ids
                .into_iter()
                .filter_map(|id| approvals.remove(&id))
                .collect()
        };
        for entry in entries {
            let still_connected = self
                .workers
                .lock()
                .expect("workers lock poisoned")
                .get(&entry.worker_id)
                .is_some_and(|w| w.conn_id == entry.worker_conn_id);
            if !still_connected {
                continue;
            }
            let has_scope = entry.scope.is_some();
            if entry
                .reply
                .send(ApprovalResolution::FullAuto(enabler.clone()))
                .is_ok()
                && !has_scope
            {
                self.record_full_auto_approval_resolution(
                    &entry.approval_id,
                    &entry.worker_id,
                    &entry.task_id,
                    entry.owner,
                    &entry.title,
                    true,
                    None,
                    enabler,
                );
            }
        }
    }

    /// Resolves a pending remote approval request.
    ///
    /// Returns `Ok(false)` when `approval_id` is unknown/already resolved or the target worker
    /// connection is gone. Returns `Err((ERR_DENIED, ...))` on authority mismatch without removing
    /// the pending entry.
    pub fn resolve_approval(
        &self,
        approval_id: &str,
        allow: bool,
        authority: ApprovalAuthority,
        actor: AuditActor,
    ) -> std::result::Result<bool, (i64, String)> {
        let entry = {
            let mut approvals = self.approvals.lock().expect("approvals lock poisoned");
            let Some(existing) = approvals.get(approval_id) else {
                return Ok(false);
            };
            let denied_reason = match (authority, existing.owner) {
                (ApprovalAuthority::AdminFull, _) => None,
                _ if existing.scope.is_some() => {
                    Some("scope escalations require an admin".to_string())
                }
                (ApprovalAuthority::Ctl(c), TaskOwner::Ctl(o)) if c == o => None,
                (ApprovalAuthority::Ctl(_), TaskOwner::Ctl(_)) => {
                    Some("approval belongs to another fleet controller".to_string())
                }
                (ApprovalAuthority::Ctl(_), TaskOwner::Admin(_)) => Some(format!(
                    "task `{}` was started from the admin panel",
                    existing.task_id
                )),
                (ApprovalAuthority::AdminOperator, TaskOwner::Admin(_)) => None,
                (ApprovalAuthority::AdminOperator, TaskOwner::Ctl(_)) => Some(format!(
                    "task `{}` belongs to a fleet controller (requires admin)",
                    existing.task_id
                )),
            };
            if let Some(reason) = denied_reason {
                let detail = json!({
                    "approval_id": existing.approval_id,
                    "task_id": existing.task_id,
                    "decision": if allow { "allow" } else { "deny" },
                    "title": existing.title,
                    "owner": existing.owner,
                });
                let target = Some(existing.worker_id.clone());
                drop(approvals);
                self.audit.denied(
                    "fleet.approval.resolve",
                    actor,
                    target,
                    detail,
                    reason.clone(),
                );
                return Err((ERR_DENIED, reason));
            }
            approvals
                .remove(approval_id)
                .expect("checked present under lock")
        };

        let still_connected = self
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(&entry.worker_id)
            .is_some_and(|w| w.conn_id == entry.worker_conn_id);
        if !still_connected {
            return Ok(false);
        }

        let _ = entry.reply.send(ApprovalResolution::Human(allow));
        let decision_str = if allow { "allow" } else { "deny" };
        let by = actor.token_name.clone().or_else(|| actor.role.clone());
        let source = match actor.role.as_deref() {
            Some("telegram") => "telegram",
            Some("admin_web") => "web",
            Some("ctl") => "ctl",
            Some(other) => other,
            None => "system",
        };
        self.emit_fleet_event(FleetEvent::WorkerApprovalResolved {
            approval_id: entry.approval_id.clone(),
            worker_id: entry.worker_id.clone(),
            allowed: allow,
            by: by.clone().unwrap_or_else(|| "admin".to_string()),
            source: source.to_string(),
        });
        self.emit_task_event(
            &entry.task_id,
            json!({
                "type": "permission_resolved",
                "approval_id": entry.approval_id,
                "decision": decision_str,
                "by": by,
                "reason": Value::Null,
            }),
        );
        self.audit.ok(
            "fleet.approval.resolve",
            actor,
            Some(entry.worker_id),
            json!({
                "approval_id": entry.approval_id,
                "task_id": entry.task_id,
                "decision": decision_str,
                "title": entry.title,
                "owner": entry.owner,
            }),
        );
        Ok(true)
    }

    /// Lists all pending remote approvals, sorted by `created_ms`.
    pub fn list_approvals(&self) -> Vec<ApprovalView> {
        let mut views: Vec<ApprovalView> = self
            .approvals
            .lock()
            .expect("approvals lock poisoned")
            .values()
            .map(approval_view)
            .collect();
        views.sort_by(|a, b| {
            a.created_ms
                .cmp(&b.created_ms)
                .then_with(|| a.approval_id.cmp(&b.approval_id))
        });
        views
    }

    /// Looks up a single pending remote approval by ID.
    pub fn get_approval(&self, approval_id: &str) -> Option<ApprovalView> {
        self.approvals
            .lock()
            .expect("approvals lock poisoned")
            .get(approval_id)
            .map(approval_view)
    }

    /// Returns the bound `project_id` of a currently running task, if any.
    pub fn task_project_id(&self, task_id: &str) -> Option<String> {
        self.tasks
            .lock()
            .expect("tasks lock poisoned")
            .get(task_id)
            .and_then(|entry| entry.project_id.clone())
    }

    /// Attaches an advisory note to a pending approval. Never resolves it.
    pub fn annotate_approval(&self, approval_id: &str, note: &str) -> bool {
        let note = truncate_chars_plain(
            &harness_core::fleet::redact::redact_secrets(note),
            MAX_SCOPE_REASON_CHARS,
        );
        self.approvals
            .lock()
            .expect("approvals lock poisoned")
            .get_mut(approval_id)
            .map(|a| a.recommendation = Some(note))
            .is_some()
    }

    /// The scope card of a pending approval, if it is a scope escalation.
    pub fn approval_scope(&self, approval_id: &str) -> Option<ScopeApproval> {
        self.approvals
            .lock()
            .expect("approvals lock poisoned")
            .get(approval_id)
            .and_then(|a| a.scope.clone())
    }

    /// Applies the project's escape policy. `Err` is the final reply to the worker; `Ok` is
    /// the card to put in front of a human.
    pub(super) async fn triage_scope(
        self: &Arc<Self>,
        worker: &Arc<WorkerHandle>,
        task_id: &str,
        params: ScopeParams,
    ) -> std::result::Result<ScopeApproval, Value> {
        let deny = |reason: &str| {
            self.deny_scope(worker, task_id, &params.path_canon, "scope_denied", reason);
            json!({ "decision": "deny", "approval_id": Value::Null, "reason": reason })
        };
        let project_id = {
            let tasks = self.tasks.lock().expect("tasks lock poisoned");
            match tasks.get(task_id) {
                Some(entry) => entry.project_id.clone(),
                None => return Err(deny("scope requests need a running task")),
            }
        };
        let root = PathBuf::from(&worker.info.cwd);
        let path = PathBuf::from(&params.path_canon);
        if let Err(reason) = check_scope_path(&root, &path) {
            return Err(deny(reason));
        }
        let project = project_id.as_deref().and_then(|id| self.projects.get(id));
        if project.as_ref().is_some_and(|p| p.confined) {
            return Err(deny("the project is confined to its own directory"));
        }
        if project
            .as_ref()
            .is_some_and(|p| path.starts_with(root.join(&p.subdir)))
        {
            return Err(deny("path is already inside the project"));
        }
        let inside_root = path.starts_with(&root);
        let ttl_secs = params.ttl_secs.unwrap_or(600).clamp(1, 3600);
        let binding = json!([task_id, "scope", params.path_canon, params.access, ttl_secs]);
        let key = format!("{}:{:?}", params.path_canon, params.access);
        let over_budget = {
            let mut ledger = self
                .scope_ledger
                .lock()
                .expect("scope ledger lock poisoned");
            let entry = ledger.entry(task_id.to_string()).or_default();
            if entry.denied.contains(&key) || entry.denied.contains(&params.path_canon) {
                Some("already denied for this task")
            } else if entry.total >= MAX_SCOPE_REQUESTS_PER_TASK {
                Some("scope request limit reached for this task")
            } else {
                entry.total += 1;
                None
            }
        };
        if let Some(reason) = over_budget {
            return Err(deny(reason));
        }
        let mut card = ScopeApproval {
            path_canon: params.path_canon.clone(),
            access: params.access,
            level: if inside_root { "L2" } else { "L3" },
            ttl_secs,
            reason: truncate_chars_plain(
                &harness_core::fleet::redact::redact_secrets(&params.reason),
                MAX_SCOPE_REASON_CHARS,
            ),
            binding_hash: workflow_core::sha256_hex(binding.to_string().as_bytes()),
            project_id,
        };
        if let Some(project) = &project {
            if project.escape.mode == EscapeMode::Deny && !project.escape.allow_outside_workspace {
                return Err(deny("the project's escape policy denies this"));
            }
            // L3 is never pre-granted by the registry.
            if inside_root {
                let pregrant_ttl = if project.escape.allow_outside_workspace {
                    Some(card.ttl_secs)
                } else {
                    project
                        .escape
                        .preapproved(&root, &path, params.access)
                        .map(|grant| card.ttl_secs.min(grant.ttl_secs))
                };
                if let Some(ttl_secs) = pregrant_ttl {
                    card.ttl_secs = ttl_secs;
                    return Err(
                        match self
                            .apply_scope(worker, task_id, &card, GrantOrigin::Project)
                            .await
                        {
                            Ok(()) => json!({ "decision": "allow", "approval_id": Value::Null }),
                            Err(reason) => json!({
                                "decision": "deny",
                                "approval_id": Value::Null,
                                "reason": reason,
                            }),
                        },
                    );
                }
            }
        }
        Ok(card)
    }

    /// Delivers an authorized grant: `scope/grant` for L2, a signed v2 lease for L3.
    pub(super) async fn apply_scope(
        self: &Arc<Self>,
        worker: &Arc<WorkerHandle>,
        task_id: &str,
        card: &ScopeApproval,
        origin: GrantOrigin,
    ) -> std::result::Result<(), String> {
        let result = if card.level == "L2" {
            let params = ScopeGrantRpcParams {
                task_id: task_id.to_string(),
                grant: ScopeGrantSpec {
                    grant_id: format!("sg_{}", random_hex(12)),
                    path: card.path_canon.clone(),
                    access: card.access,
                    origin,
                    task_id: task_id.to_string(),
                    ttl_secs: card.ttl_secs,
                    max_uses: None,
                },
            };
            match serde_json::to_value(params) {
                Err(err) => Err(err.to_string()),
                Ok(params) => match tokio::time::timeout(
                    Duration::from_secs(10),
                    worker.rpc.request("scope/grant", params),
                )
                .await
                {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(err)) => Err(format!("worker refused the grant: {err}")),
                    Err(_) => Err("worker did not answer in time".to_string()),
                },
            }
        } else {
            self.admin_core()
                .grant_scoped_lease(
                    &worker.info.id,
                    task_id,
                    "server".to_string(),
                    card.access == ScopeAccess::Write,
                    &card.path_canon,
                    card.ttl_secs,
                )
                .await
                .map(drop)
                .map_err(|(_, msg)| msg)
        };
        let detail = json!({
            "task_id": task_id,
            "path": card.path_canon,
            "access": card.access,
            "level": card.level,
            "origin": origin,
            "ttl_secs": card.ttl_secs,
        });
        match &result {
            Ok(()) => self.audit.ok(
                "scope_granted",
                AuditActor::system(),
                Some(worker.info.id.clone()),
                detail,
            ),
            Err(reason) => self.audit.denied(
                "scope_denied",
                AuditActor::system(),
                Some(worker.info.id.clone()),
                detail,
                reason.clone(),
            ),
        }
        result
    }

    pub(super) fn deny_scope(
        &self,
        worker: &Arc<WorkerHandle>,
        task_id: &str,
        path: &str,
        action: &str,
        reason: &str,
    ) {
        if let Some(entry) = self
            .scope_ledger
            .lock()
            .expect("scope ledger lock poisoned")
            .get_mut(task_id)
        {
            entry.denied.insert(path.to_string());
        }
        self.audit.denied(
            action,
            AuditActor::system(),
            Some(worker.info.id.clone()),
            json!({ "task_id": task_id, "path": path }),
            reason.to_string(),
        );
    }

    /// Returns the `worker_id` associated with a pending approval, if any.
    pub fn approval_worker(&self, approval_id: &str) -> Option<String> {
        self.approvals
            .lock()
            .expect("approvals lock poisoned")
            .get(approval_id)
            .map(|a| a.worker_id.clone())
    }
}

fn approval_view(a: &ApprovalEntry) -> ApprovalView {
    ApprovalView {
        approval_id: a.approval_id.clone(),
        task_id: a.task_id.clone(),
        worker_id: a.worker_id.clone(),
        owner: a.owner,
        title: a.title.clone(),
        kind: a.kind.clone(),
        summary: a.summary.clone(),
        created_ms: a.created_ms,
        expires_ms: a.expires_ms,
        scope: a.scope.clone(),
        recommendation: a.recommendation.clone(),
    }
}

pub(super) fn truncate_chars_plain(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}
