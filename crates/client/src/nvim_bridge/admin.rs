use super::*;

impl UiActor {
    // ----- Admin HTTP API RPCs (async off-actor) ----------------------------

    pub(super) fn require_admin(&self) -> Result<Arc<AdminHttpClient>, RpcError> {
        self.cfg.admin.clone().ok_or_else(|| {
            (
                ERR_DENIED,
                "admin API not configured; start with --admin-url and MINI_HARNESS_ADMIN_TOKEN"
                    .to_string(),
            )
        })
    }

    pub(super) fn refresh_admin_panel(&mut self, panel: &str) {
        match panel {
            "workers" => self.refresh_admin_workers(),
            "approvals" => self.refresh_admin_approvals(),
            "recordings" => self.refresh_admin_recordings(),
            "tokens" => self.refresh_admin_tokens(),
            "connections" => self.refresh_admin_connections(),
            "audit" => self.refresh_admin_audit(100, None, None),
            _ => {}
        }
    }

    pub(super) fn refresh_admin_workers(&mut self) {
        let Some(admin) = self.cfg.admin.clone() else {
            return;
        };
        if self.state.admin_workers_loading {
            return;
        }
        self.state.admin_workers_loading = true;
        let inbound = self.inbound.clone();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            let res = admin.list_workers().await.map_err(|e| format!("{e:#}"));
            let _ = inbound.send(Inbound::event(Event::AdminWorkers(res))).await;
        }));
    }

    pub(super) fn refresh_admin_approvals(&mut self) {
        let Some(admin) = self.cfg.admin.clone() else {
            return;
        };
        let inbound = self.inbound.clone();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            let res = admin.list_approvals().await.map_err(|e| format!("{e:#}"));
            let _ = inbound
                .send(Inbound::event(Event::AdminApprovals(res)))
                .await;
        }));
    }

    pub(super) fn refresh_admin_recordings(&mut self) {
        let Some(admin) = self.cfg.admin.clone() else {
            return;
        };
        let inbound = self.inbound.clone();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            let res = admin.list_recordings().await.map_err(|e| format!("{e:#}"));
            let _ = inbound
                .send(Inbound::event(Event::AdminRecordings(res)))
                .await;
        }));
    }

    pub(super) fn refresh_admin_tokens(&mut self) {
        let Some(admin) = self.cfg.admin.clone() else {
            return;
        };
        let inbound = self.inbound.clone();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            let res = admin.list_tokens().await.map_err(|e| format!("{e:#}"));
            let _ = inbound.send(Inbound::event(Event::AdminTokens(res))).await;
        }));
    }

    pub(super) fn refresh_admin_connections(&mut self) {
        let Some(admin) = self.cfg.admin.clone() else {
            return;
        };
        let inbound = self.inbound.clone();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            let res = admin.list_connections().await.map_err(|e| format!("{e:#}"));
            let _ = inbound
                .send(Inbound::event(Event::AdminConnections(res)))
                .await;
        }));
    }

    pub(super) fn refresh_admin_audit(
        &mut self,
        limit: usize,
        action_prefix: Option<String>,
        outcome: Option<String>,
    ) {
        let Some(admin) = self.cfg.admin.clone() else {
            return;
        };
        let inbound = self.inbound.clone();
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(async move {
            let res = admin
                .query_audit(limit, action_prefix.as_deref(), outcome.as_deref())
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = inbound.send(Inbound::event(Event::AdminAudit(res))).await;
        }));
    }

    pub(super) fn write_cached_cast(&self, id: &str, bytes: &[u8]) -> anyhow::Result<PathBuf> {
        use std::io::Write as _;
        validate_safe_id(id, "recording id")?;
        let data_dir = self
            .cfg
            .data_dir
            .as_ref()
            .context("HOME / data_dir is not set; cannot cache recording")?;
        let cache_dir = data_dir.join("cache").join("casts");
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&cache_dir)
            .with_context(|| format!("cannot create {}", cache_dir.display()))?;
        let target = cache_dir.join(format!("{id}.cast"));
        let tmp = cache_dir.join(format!(".tmp-{}-{}.cast", id, random_hex_secure(6)?));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let res = (|| -> std::io::Result<()> {
            let mut file = opts.open(&tmp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            std::fs::rename(&tmp, &target)
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res.with_context(|| format!("failed to write cached cast {}", target.display()))?;
        Ok(target)
    }

    pub(super) fn admin_method(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let admin = self.require_admin()?;
        let tab = opt_str(params, "tab")?.map_or_else(|| self.state.active_tab.clone(), Into::into);
        let inbound = self.inbound.clone();
        match method {
            m if m.starts_with("admin/provision_") => self.provision_method(admin, tab, m, params),
            "admin/workers_refresh" => {
                self.refresh_admin_workers();
                Ok(json!({"accepted": true}))
            }
            "admin/worker_control" => {
                let worker_id = req_str(params, "worker_id")?.to_string();
                let action = req_str(params, "action")?.to_string();
                validate_worker_id(&worker_id).map_err(|e| invalid_params(e.to_string()))?;
                if !matches!(
                    action.as_str(),
                    "approve"
                        | "reject"
                        | "drain"
                        | "undrain"
                        | "restart"
                        | "shutdown"
                        | "update"
                        | "freeze"
                        | "unfreeze"
                        | "revoke"
                ) {
                    return Err(invalid_params(format!("unknown worker action `{action}`")));
                }
                let label = format!("worker {worker_id} {action}");
                self.tasks.retain(|t| !t.is_finished());
                self.tasks.push(tokio::spawn(async move {
                    let result = admin
                        .worker_control(&worker_id, &action)
                        .await
                        .map(|_| "ok".to_string())
                        .map_err(|e| format!("{e:#}"));
                    let _ = inbound
                        .send(Inbound::event(Event::AdminActionDone {
                            tab,
                            label,
                            refresh_panel: Some("workers"),
                            result,
                            token_created: None,
                        }))
                        .await;
                }));
                Ok(json!({"accepted": true}))
            }
            "admin/approval_decide" => {
                let approval_id = match opt_str(params, "approval_id")? {
                    Some(v) => v.to_string(),
                    None => req_str(params, "id")?.to_string(),
                };
                validate_safe_id(&approval_id, "approval id")
                    .map_err(|e| invalid_params(e.to_string()))?;
                let allow = params
                    .get("allow")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| invalid_params("missing boolean `allow`"))?;
                let verb = if allow { "approved" } else { "denied" };
                let label = format!("approval {approval_id}");
                self.tasks.retain(|t| !t.is_finished());
                self.tasks.push(tokio::spawn(async move {
                    let result = admin
                        .decide_approval(&approval_id, allow)
                        .await
                        .map(|_| verb.to_string())
                        .map_err(|e| format!("{e:#}"));
                    let _ = inbound
                        .send(Inbound::event(Event::AdminActionDone {
                            tab,
                            label,
                            refresh_panel: Some("approvals"),
                            result,
                            token_created: None,
                        }))
                        .await;
                }));
                Ok(json!({"accepted": true}))
            }
            "admin/recording_open" => {
                let id = req_str(params, "id")?.to_string();
                validate_safe_id(&id, "recording id").map_err(|e| invalid_params(e.to_string()))?;
                self.tasks.retain(|t| !t.is_finished());
                self.tasks.push(tokio::spawn(async move {
                    let result = admin
                        .fetch_recording(&id)
                        .await
                        .map_err(|e| format!("{e:#}"));
                    let _ = inbound
                        .send(Inbound::event(Event::AdminRecordingFetched {
                            tab,
                            id,
                            result,
                        }))
                        .await;
                }));
                Ok(json!({"accepted": true}))
            }
            "admin/tokens_list" => {
                self.refresh_admin_tokens();
                Ok(json!({"accepted": true}))
            }
            "admin/token_create" => {
                let name = req_str(params, "name")?.trim().to_string();
                if name.is_empty() {
                    return Err(invalid_params("token `name` must not be empty"));
                }
                let role = opt_str(params, "role")?.unwrap_or("ctl").to_string();
                let ttl_secs = u64_param(params, &["ttl_secs"]);
                let admin_level = opt_str(params, "admin_level")?.map(str::to_string);
                let debug_unlimited =
                    params.get("debug_unlimited").and_then(Value::as_bool) == Some(true);
                let req = CreateTokenRequest {
                    name: name.clone(),
                    role: role.clone(),
                    ttl_secs,
                    admin_level,
                    debug_unlimited,
                };
                let label = format!("create token `{name}`");
                self.tasks.retain(|t| !t.is_finished());
                self.tasks.push(tokio::spawn(async move {
                    let (result, token_created) = match admin.create_token(&req).await {
                        Ok(created) => {
                            let id = created.token.id.clone();
                            let tname = if created.token.name.is_empty() {
                                name
                            } else {
                                created.token.name
                            };
                            let trole = if created.token.role.is_empty() {
                                role
                            } else {
                                created.token.role
                            };
                            let secret_tuple = created
                                .secret
                                .map(|s| (id.clone(), tname, trole, s.as_str().to_string()));
                            (Ok(format!("created {id}")), secret_tuple)
                        }
                        Err(e) => (Err(format!("{e:#}")), None),
                    };
                    let _ = inbound
                        .send(Inbound::event(Event::AdminActionDone {
                            tab,
                            label,
                            refresh_panel: Some("tokens"),
                            result,
                            token_created,
                        }))
                        .await;
                }));
                Ok(json!({"accepted": true}))
            }
            "admin/token_action" => {
                let id = req_str(params, "id")?.to_string();
                let action = req_str(params, "action")?.to_string();
                validate_safe_id(&id, "token id").map_err(|e| invalid_params(e.to_string()))?;
                if !matches!(action.as_str(), "freeze" | "unfreeze" | "revoke" | "renew") {
                    return Err(invalid_params(format!(
                        "unknown token action `{action}`; use freeze, unfreeze, revoke or renew"
                    )));
                }
                let label = format!("token {id} {action}");
                self.tasks.retain(|t| !t.is_finished());
                self.tasks.push(tokio::spawn(async move {
                    let (result, token_created) = match admin.token_action(&id, &action).await {
                        Ok(val) => {
                            let renewed_secret = if action == "renew" {
                                val.get("secret").and_then(Value::as_str).map(|s| {
                                    let name = val
                                        .get("token")
                                        .and_then(|t| t.get("name"))
                                        .and_then(Value::as_str)
                                        .unwrap_or(&id)
                                        .to_string();
                                    let role = val
                                        .get("token")
                                        .and_then(|t| t.get("role"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string();
                                    (id.clone(), name, role, s.to_string())
                                })
                            } else {
                                None
                            };
                            (Ok("ok".to_string()), renewed_secret)
                        }
                        Err(e) => (Err(format!("{e:#}")), None),
                    };
                    let _ = inbound
                        .send(Inbound::event(Event::AdminActionDone {
                            tab,
                            label,
                            refresh_panel: Some("tokens"),
                            result,
                            token_created,
                        }))
                        .await;
                }));
                Ok(json!({"accepted": true}))
            }
            "admin/connections_list" => {
                self.refresh_admin_connections();
                Ok(json!({"accepted": true}))
            }
            "admin/connection_disconnect" => {
                let conn_id = u64_param(params, &["conn_id", "id"])
                    .ok_or_else(|| invalid_params("missing numeric `conn_id`"))?;
                let label = format!("disconnect connection {conn_id}");
                self.tasks.retain(|t| !t.is_finished());
                self.tasks.push(tokio::spawn(async move {
                    let result = admin
                        .disconnect_connection(conn_id)
                        .await
                        .map(|_| "disconnected".to_string())
                        .map_err(|e| format!("{e:#}"));
                    let _ = inbound
                        .send(Inbound::event(Event::AdminActionDone {
                            tab,
                            label,
                            refresh_panel: Some("connections"),
                            result,
                            token_created: None,
                        }))
                        .await;
                }));
                Ok(json!({"accepted": true}))
            }
            "admin/audit_query" => {
                let limit = u64_param(params, &["limit"])
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(100);
                let action_prefix = opt_str(params, "action_prefix")?.map(str::to_string);
                let outcome = opt_str(params, "outcome")?.map(str::to_string);
                if let Some(ref o) = outcome
                    && !o.is_empty()
                    && !matches!(o.as_str(), "ok" | "error" | "denied")
                {
                    return Err(invalid_params(format!(
                        "invalid outcome `{o}`; use ok, error or denied"
                    )));
                }
                self.refresh_admin_audit(limit, action_prefix, outcome);
                Ok(json!({"accepted": true}))
            }
            other => Err((ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))),
        }
    }
}
