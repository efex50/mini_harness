use super::*;

impl AdminCore {
    /// Lists all managed and synthetic CLI tokens enriched with live connection counts and labels.
    pub fn list_tokens(&self) -> Vec<TokenView> {
        let conns = self.registry.list();
        let mut by_token: HashMap<String, Vec<String>> = HashMap::new();
        for conn in conns {
            by_token
                .entry(conn.token_id)
                .or_default()
                .push(conn.kind.token_connected_label());
        }

        let mut views = self.tokens.list();
        for view in &mut views {
            if let Some(ids) = by_token.remove(&view.id) {
                view.active_connections = ids.len();
                view.connected_ids = ids;
            }
        }
        views
    }

    /// Creates a new managed token and notifies live event subscribers.
    pub fn create_token(&self, name: &str, role: Role) -> Result<CreatedToken> {
        self.create_token_with(name, role, CreateTokenOpts::default())
    }

    /// Creates a managed token with optional TTL / ctl scope.
    pub fn create_token_with(
        &self,
        name: &str,
        role: Role,
        opts: CreateTokenOpts,
    ) -> Result<CreatedToken> {
        let created = self.tokens.create_with(name, role, opts)?;
        self.registry
            .notify_token_changed(&created.view.id, "active");
        Ok(created)
    }

    /// Creates a G13 worker activation token and notifies live event subscribers.
    pub fn create_activation_token(
        &self,
        name: &str,
        opts: ActivationTokenOpts,
    ) -> Result<CreatedToken> {
        let created = self.tokens.create_activation(name, opts)?;
        self.registry
            .notify_token_changed(&created.view.id, "active");
        Ok(created)
    }

    /// Creates an explicit debug-unlimited token (always sets `debug_unlimited = true`)
    /// and notifies live event subscribers.
    pub fn create_debug_token(
        &self,
        name: &str,
        role: Role,
        opts: CreateTokenOpts,
    ) -> Result<CreatedToken> {
        let mut created = self.tokens.create_with(name, role, opts)?;
        created.view = self.tokens.set_debug_unlimited(&created.view.id)?;
        self.registry
            .notify_token_changed(&created.view.id, "active");
        Ok(created)
    }

    /// Kicks live connections of managed tokens that expired at `now` (unix seconds) and audits
    /// each as `token.expired`. Returns `(token_id, kicked)` for every token handled that is
    /// either newly reported or still had live connections.
    pub fn sweep_expired_tokens(&self, now: u64) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        for id in self.tokens.expired_active_ids(now) {
            // G12: an expired token must also stop tasks it started.
            self.fleet.cancel_tasks_of_token(&id);
            self.fleet.close_tunnels_of_token(&id);
            let kicked = self.registry.kick_token(&id);
            let first = self.tokens.mark_expiry_reported(&id);
            if !first && kicked == 0 {
                continue;
            }
            let (name, expires_at) = self.tokens.expiry_info(&id).unwrap_or_default();
            self.audit.ok(
                "token.expired",
                AuditActor::system(),
                Some(id.clone()),
                json!({ "name": name, "expires_at": expires_at, "kicked": kicked }),
            );
            self.registry.notify_token_changed(&id, "expired");
            out.push((id, kicked));
        }
        out
    }

    /// Spawns the periodic expiry sweep (runs until the returned handle is aborted). The same
    /// task also refreshes idle provider accounts and runs `agy` session garbage collection every
    /// 30 minutes, starting 30 minutes after boot.
    pub fn spawn_expiry_sweep(&self, interval: Duration) -> tokio::task::JoinHandle<()> {
        const ACCOUNT_REFRESH_PERIOD: Duration = Duration::from_secs(30 * 60);
        const AGY_GC_PERIOD: Duration = Duration::from_secs(30 * 60);
        let core = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut account_tick = tokio::time::interval_at(
                tokio::time::Instant::now() + ACCOUNT_REFRESH_PERIOD,
                ACCOUNT_REFRESH_PERIOD,
            );
            account_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut agy_gc_tick = tokio::time::interval_at(
                tokio::time::Instant::now() + AGY_GC_PERIOD,
                AGY_GC_PERIOD,
            );
            agy_gc_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        core.sweep_expired_tokens(now_unix_secs());
                        core.sweep_expired_pairings();
                        core.enforce_audit_retention();
                    }
                    _ = account_tick.tick() => {
                        // Zero LLM tokens: only `claude auth status` / `agy usage` run. A store
                        // that cannot be opened (no accounts) is silently skipped.
                        if let Ok(store) = harness_agent::accounts::AccountStore::open_default() {
                            harness_agent::accounts::refresh_idle_accounts(
                                &store,
                                harness_agent::accounts::DEFAULT_ACCOUNT_REFRESH_IDLE_SECS,
                            )
                            .await;
                        }
                    }
                    _ = agy_gc_tick.tick() => {
                        if !cfg!(test) {
                            core.run_agy_session_gc_default().await;
                        }
                    }
                }
            }
        })
    }

    /// Runs one periodic `agy` session GC pass against the default ledger and account store.
    async fn run_agy_session_gc_default(&self) {
        let core = self.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let Ok(ledger) = harness_agent::agy_store::AgyLedger::open_default() else {
                return;
            };
            let Ok(store) = harness_agent::accounts::AccountStore::open_default() else {
                return;
            };
            let live_ids = core.collect_live_agy_session_ids();
            let cfg = harness_agent::agy_store::RetentionConfig::default();
            let _ = core.run_agy_session_gc_with(
                &ledger,
                store.root(),
                now_unix_secs(),
                &cfg,
                &live_ids,
            );
        })
        .await;
    }

    /// Runs one `agy` session GC pass against `ledger` and `accounts_root`, prunes trashed
    /// session IDs from `ledger`, and emits a metadata-only `agy.gc` audit event when any
    /// sessions were removed or any errors occurred.
    pub(super) fn run_agy_session_gc_with(
        &self,
        ledger: &harness_agent::agy_store::AgyLedger,
        accounts_root: &Path,
        now: u64,
        cfg: &harness_agent::agy_store::RetentionConfig,
        live_ids: &HashSet<String>,
    ) -> harness_agent::agy_store::GcReport {
        let entries = ledger.load();
        let sizes = harness_agent::agy_store::measure_session_sizes(accounts_root, &entries);
        let actions = harness_agent::agy_store::plan_gc(&entries, now, cfg, live_ids, &sizes);
        let mut report = if actions.is_empty() {
            harness_agent::agy_store::GcReport::default()
        } else {
            harness_agent::agy_store::execute_gc(&actions, accounts_root, false)
        };
        let trashed_ids: HashSet<String> = report.removed_ids.iter().cloned().collect();
        if !trashed_ids.is_empty()
            && let Err(err) = ledger.remove_ids(&trashed_ids)
        {
            report
                .errors
                .push(format!("failed to prune ledger entries: {err:#}"));
        }
        self.audit_agy_gc(&report);
        report
    }

    fn collect_live_agy_session_ids(&self) -> HashSet<String> {
        let mut live_ids = HashSet::new();
        for project in self.fleet.projects.list() {
            if project.status != crate::projects::ProjectStatus::Archived
                && let Some(sid) = project.manager_session_id
                && !sid.is_empty()
            {
                live_ids.insert(sid);
            }
        }
        if let Some(hub) = self.fleet.main_hub()
            && let Ok(Some(persisted)) = hub.store().load_acp_session()
            && !persisted.session_id.is_empty()
        {
            live_ids.insert(persisted.session_id);
        }
        live_ids
    }

    fn audit_agy_gc(&self, report: &harness_agent::agy_store::GcReport) {
        let errors = report.errors.len();
        if report.removed == 0 && errors == 0 {
            return;
        }
        // Metadata-only: NEVER log session IDs or filesystem paths.
        let detail = json!({
            "planned": report.planned,
            "removed": report.removed,
            "bytes_freed": report.bytes_freed,
            "errors": errors,
        });
        if errors == 0 {
            self.audit.ok("agy.gc", AuditActor::system(), None, detail);
        } else {
            self.audit.error(
                "agy.gc",
                AuditActor::system(),
                None,
                detail,
                format!("{errors} agy session GC error(s)"),
            );
        }
    }

    /// Deletes rotated audit files older than the configured retention (U2).
    pub fn enforce_audit_retention(&self) {
        let days = u64::from(self.fleet.settings.get().audit_retention_days);
        if days > 0 {
            self.audit.prune_rotated(Duration::from_secs(days * 86_400));
        }
    }

    /// Extends a token's expiry (U10). With `rotate` a new secret is returned and live
    /// connections using the old one are dropped.
    pub fn renew_token(
        &self,
        id: &str,
        ttl_secs: u64,
        rotate: bool,
    ) -> Result<(TokenView, Option<String>, usize)> {
        let (_, secret) = self.tokens.renew(id, ttl_secs, rotate)?;
        let kicked = if rotate {
            self.fleet.cancel_tasks_of_token(id);
            self.fleet.close_tunnels_of_token(id);
            self.registry.kick_token(id)
        } else {
            0
        };
        self.registry.notify_token_changed(id, "active");
        let view = self
            .list_tokens()
            .into_iter()
            .find(|v| v.id == id)
            .ok_or_else(|| anyhow::anyhow!("token `{id}` not found after renew"))?;
        Ok((view, secret, kicked))
    }

    /// Freezes a token, immediately kicks all live connections using it, cancels running
    /// tasks it started (G12), and returns `(view, kicked)`.
    pub fn freeze_token(&self, id: &str) -> Result<(TokenView, usize)> {
        self.tokens.set_status(id, TokenStatus::Frozen)?;
        self.fleet.cancel_tasks_of_token(id);
        self.fleet.close_tunnels_of_token(id);
        let kicked = self.registry.kick_token(id);
        self.registry.notify_token_changed(id, "frozen");
        let view = self
            .list_tokens()
            .into_iter()
            .find(|v| v.id == id)
            .ok_or_else(|| anyhow::anyhow!("token `{id}` not found after freeze"))?;
        Ok((view, kicked))
    }

    /// Unfreezes a token, allowing new connections to authenticate with it.
    pub fn unfreeze_token(&self, id: &str) -> Result<TokenView> {
        self.tokens.set_status(id, TokenStatus::Active)?;
        self.registry.notify_token_changed(id, "active");
        self.list_tokens()
            .into_iter()
            .find(|v| v.id == id)
            .ok_or_else(|| anyhow::anyhow!("token `{id}` not found after unfreeze"))
    }

    /// Permanently revokes a managed token, kicks all live connections using it, cancels
    /// running tasks it started (G12), and returns `(view, kicked)`.
    pub fn revoke_token(&self, id: &str) -> Result<(TokenView, usize)> {
        self.tokens.set_status(id, TokenStatus::Revoked)?;
        self.fleet.cancel_tasks_of_token(id);
        self.fleet.close_tunnels_of_token(id);
        let kicked = self.registry.kick_token(id);
        self.registry.notify_token_changed(id, "revoked");
        let view = self
            .list_tokens()
            .into_iter()
            .find(|v| v.id == id)
            .ok_or_else(|| anyhow::anyhow!("token `{id}` not found after revoke"))?;
        Ok((view, kicked))
    }

    /// Lists all active connections, enriching worker entries with live `WorkerHandle` metrics.
    pub fn list_connections(&self) -> Vec<ConnView> {
        let conns = self.registry.list();
        let worker_by_conn: HashMap<u64, Arc<WorkerHandle>> = {
            let workers = self.fleet.workers.lock().expect("workers lock poisoned");
            workers
                .values()
                .map(|w| (w.conn_id, Arc::clone(w)))
                .collect()
        };

        conns
            .into_iter()
            .map(|snap| {
                let mut view = snap.to_base_view();
                if matches!(snap.kind, ConnKind::Worker { .. })
                    && let Some(w) = worker_by_conn.get(&snap.conn_id)
                {
                    let (status, rtt_ms, active_tasks, inflight) = worker_metrics(w);
                    view.status = status;
                    view.rtt_ms = rtt_ms;
                    view.active_tasks = active_tasks;
                    view.inflight = inflight;
                    view.tags = w.effective_tags();
                    view.os = Some(w.info.os.clone());
                    view.arch = Some(w.info.arch.clone());
                    view.permission = Some(w.info.permission.clone());
                    view.cwd = Some(w.info.cwd.clone());
                }
                view
            })
            .collect()
    }

    /// Immediately terminates a live connection by `conn_id`.
    pub fn disconnect_connection(&self, conn_id: u64) -> bool {
        self.registry.kick(conn_id)
    }

    /// Returns a summary JSON snapshot of active connections, tokens, and ACP capacity.
    pub fn overview(&self) -> Value {
        let conns = self.registry.list();
        let mut workers = 0usize;
        let mut clients = 0usize;
        let mut controllers = 0usize;
        for c in conns {
            match c.kind {
                ConnKind::Worker { .. } => workers += 1,
                ConnKind::Client { .. } => clients += 1,
                ConnKind::Ctl { .. } => controllers += 1,
                ConnKind::FleetSidecar { .. } | ConnKind::AdminAgent => {}
            }
        }

        let tokens = self.tokens.list();
        let mut tokens_active = 0usize;
        let mut tokens_frozen = 0usize;
        let mut tokens_revoked = 0usize;
        for tok in tokens {
            match tok.status {
                TokenStatus::Active => tokens_active += 1,
                TokenStatus::Frozen => tokens_frozen += 1,
                TokenStatus::Revoked => tokens_revoked += 1,
            }
        }

        let (active_acp, max_acp) = self.fleet.acp_counts();
        let known = self.list_workers();
        let workers_known = known.len();
        let workers_pending = known.iter().filter(|w| !w.approved).count();
        let pairings_pending = self.fleet.pairings.pending_count();
        let workers_offline = known.iter().filter(|w| w.approved && !w.online).count();
        // TODO(F8 follow-up): self-update with signed binaries (checksum + ed25519 + rollback);
        // for now a version mismatch is only reported, never fixed.
        let workers_version_mismatch = known.iter().filter(|w| w.version_mismatch).count();
        json!({
            "workers": workers,
            "workers_known": workers_known,
            "workers_offline": workers_offline,
            "workers_pending": workers_pending,
            "pairings_pending": pairings_pending,
            "workers_version_mismatch": workers_version_mismatch,
            "server_version": env!("CARGO_PKG_VERSION"),
            "clients": clients,
            "controllers": controllers,
            "tokens_active": tokens_active,
            "tokens_frozen": tokens_frozen,
            "tokens_revoked": tokens_revoked,
            "acp": {
                "active": active_acp,
                "max": max_acp,
            }
        })
    }

    /// Known workers (online and offline) merged with live metrics.
    pub fn list_workers(&self) -> Vec<WorkerInventoryView> {
        let now = now_unix_secs();
        let live: HashMap<String, Arc<WorkerHandle>> = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .clone();
        self.fleet
            .inventory
            .list()
            .into_iter()
            .map(|rec| {
                let mut view = build_inventory_view(&rec, live.get(&rec.id), now);
                view.health_history = self.fleet.rmm.health.get(&rec.id);
                view
            })
            .collect()
    }

    /// Updates admin tag overrides / notes and refreshes the live worker's effective tags.
    /// Returns `Ok(None)` for an unknown worker id.
    pub fn patch_worker(
        &self,
        id: &str,
        extra_tags: Option<&[String]>,
        removed_tags: Option<&[String]>,
        notes: Option<&str>,
    ) -> Result<Option<WorkerInventoryView>> {
        let Some(rec) = self
            .fleet
            .inventory
            .patch(id, extra_tags, removed_tags, notes)?
        else {
            return Ok(None);
        };
        let live = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned();
        if let Some(h) = live.as_ref() {
            h.set_tags(rec.effective_tags());
        }
        Ok(Some(self.worker_inventory_view(&rec)))
    }

    /// Forgets an offline worker. `Err` carries `(http_status, message)`.
    pub fn forget_worker(&self, id: &str) -> std::result::Result<(), (u16, String)> {
        if self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .contains_key(id)
        {
            return Err((
                409,
                "worker is online; only offline workers can be forgotten".into(),
            ));
        }
        if self.fleet.inventory.forget(id) {
            self.fleet.rmm.health.forget(id);
            self.fleet.rmm.details.forget(id);
            Ok(())
        } else {
            Err((404, format!("worker `{id}` not found")))
        }
    }

    /// Approves a pending worker record. `Err` carries `(http_status, message)`.
    pub fn approve_worker(
        &self,
        id: &str,
    ) -> std::result::Result<WorkerInventoryView, (u16, String)> {
        self.approve_worker_by(id, "web").map(|(view, _)| view)
    }

    /// Approves a pending worker record attributed to `by`, returning `(view, was_pending)`.
    pub fn approve_worker_by(
        &self,
        id: &str,
        by: &str,
    ) -> std::result::Result<(WorkerInventoryView, bool), (u16, String)> {
        let Some((rec, was_pending)) = self.fleet.inventory.approve_pending(id) else {
            return Err((404, format!("worker `{id}` not found")));
        };
        if was_pending {
            self.emit_fleet_event(FleetEvent::EnrollmentResolved {
                worker_id: rec.id.clone(),
                approved: true,
                by: by.to_string(),
            });
        }
        let live = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned();
        Ok((
            build_inventory_view(&rec, live.as_ref(), now_unix_secs()),
            was_pending,
        ))
    }

    /// Rejects a pending worker by removing its pending inventory record. `Err` carries `(http_status, message)`.
    pub fn reject_worker(&self, id: &str) -> std::result::Result<(), (u16, String)> {
        self.reject_worker_by(id, "web")
    }

    /// Rejects a pending worker attributed to `by`, emitting `EnrollmentResolved`.
    pub fn reject_worker_by(&self, id: &str, by: &str) -> std::result::Result<(), (u16, String)> {
        if self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .contains_key(id)
        {
            return Err((
                409,
                "worker is online; cannot reject an active worker".into(),
            ));
        }
        let Some(rec) = self.fleet.inventory.get(id) else {
            return Err((404, format!("worker `{id}` not found")));
        };
        if rec.approved {
            return Err((409, format!("worker `{id}` is already approved")));
        }
        self.fleet.inventory.forget(id);
        self.emit_fleet_event(FleetEvent::EnrollmentResolved {
            worker_id: id.to_string(),
            approved: false,
            by: by.to_string(),
        });
        Ok(())
    }

    /// Lists all active pending device-pairing requests (`worker --pair`).
    pub fn list_pairings(&self) -> Vec<PairingView> {
        self.fleet.pairings.list()
    }

    /// Pending pairings for HTTP/Web responses: `pair_code` is replaced by `pair_code_hint`.
    /// Telegram keeps using [`Self::list_pairings`] (it relays the code to the human).
    pub fn list_pairings_public(&self) -> Vec<crate::fleet::pairing::PairingPublicView> {
        self.fleet
            .pairings
            .list()
            .iter()
            .map(PairingView::public)
            .collect()
    }

    /// Approves a pending device-pairing request by `id` or `code`, registers the worker in
    /// inventory as approved, wakes the waiting worker connection, audits `"worker.paired"`
    /// (never logging `pair_code`), and emits [`FleetEvent::PairingResolved`].
    pub fn approve_pairing(
        &self,
        id: Option<&str>,
        code: Option<&str>,
        expected_fingerprint: Option<&str>,
        approved_tags: Option<Vec<String>>,
        by: &str,
        source: &str,
    ) -> std::result::Result<(WorkerInventoryView, String), (u16, String)> {
        let map_resolve_err = |err: PairResolveError| -> (u16, String) {
            let status = match err {
                PairResolveError::NotFound => 404,
                PairResolveError::Expired | PairResolveError::WorkerDisconnected => 410,
                PairResolveError::CodeMismatch | PairResolveError::FingerprintMismatch => 409,
            };
            (status, err.to_string())
        };

        let entry = match (id, code) {
            (Some(pair_id), raw_code) => self
                .fleet
                .pairings
                .take_by_id(pair_id, raw_code, expected_fingerprint)
                .map_err(map_resolve_err)?,
            (None, Some(raw_code)) => self
                .fleet
                .pairings
                .take_by_code(raw_code, expected_fingerprint)
                .map_err(map_resolve_err)?,
            (None, None) => {
                return Err((400, "pairing id or pair_code is required".to_string()));
            }
        };

        let final_tags = match approved_tags {
            Some(tags) => {
                normalize_tags(&tags).map_err(|err| (400, format!("invalid tags: {err:#}")))?
            }
            None => entry.tags.clone(),
        };

        let token_id = format!("pair:{}", entry.id);
        let token_name = format!("device-pair ({by})");
        let rec = self
            .inventory
            .register_activated_worker(
                entry.worker_name.as_deref(),
                &entry.hostname,
                &entry.os,
                &entry.arch,
                &entry.version,
                &entry.peer.to_string(),
                &entry.pubkey_b64,
                &token_id,
                &token_name,
                final_tags.clone(),
                entry.tags.clone(),
                true,
                now_unix_secs(),
            )
            .map_err(|err| (409, format!("worker registration failed: {err:#}")))?;

        let worker_id = rec.id.clone();
        if entry
            .decision_tx
            .send(PairDecision::Approved {
                worker_id: worker_id.clone(),
                approved_tags: final_tags.clone(),
            })
            .is_err()
        {
            self.inventory.forget(&worker_id);
            return Err((
                410,
                "worker disconnected before pairing decision could be delivered".to_string(),
            ));
        }

        // NEVER log `pair_code` in audit records.
        self.audit.ok(
            "worker.paired",
            AuditActor::new(source).token(by.to_string(), by.to_string()),
            Some(worker_id.clone()),
            json!({
                "pair_id": entry.id,
                "worker": worker_id,
                "fingerprint": entry.fingerprint,
                "approved_tags": final_tags,
                "by": by,
                "source": source,
            }),
        );
        self.emit_fleet_event(FleetEvent::PairingResolved {
            pair_id: entry.id.clone(),
            worker_id: Some(worker_id.clone()),
            approved: true,
            by: by.to_string(),
            source: source.to_string(),
        });

        Ok((self.worker_inventory_view(&rec), entry.id))
    }

    /// Denies a pending device-pairing request by `id`, wakes the waiting worker with `Denied`,
    /// audits `"worker.pair_denied"` (never logging `pair_code`), and emits
    /// [`FleetEvent::PairingResolved`].
    pub fn deny_pairing(
        &self,
        id: &str,
        by: &str,
        source: &str,
    ) -> std::result::Result<PairingView, (u16, String)> {
        let entry = self
            .fleet
            .pairings
            .take_by_id(id, None, None)
            .map_err(|err| {
                let status = match err {
                    PairResolveError::NotFound => 404,
                    PairResolveError::Expired | PairResolveError::WorkerDisconnected => 410,
                    PairResolveError::CodeMismatch | PairResolveError::FingerprintMismatch => 409,
                };
                (status, err.to_string())
            })?;
        let view = entry.view();
        let _ = entry.decision_tx.send(PairDecision::Denied {
            by: by.to_string(),
            source: source.to_string(),
        });
        // NEVER log `pair_code` in audit records.
        self.audit.ok(
            "worker.pair_denied",
            AuditActor::new(source).token(by.to_string(), by.to_string()),
            Some(view.id.clone()),
            json!({
                "pair_id": view.id,
                "fingerprint": view.fingerprint,
                "by": by,
                "source": source,
            }),
        );
        self.emit_fleet_event(FleetEvent::PairingResolved {
            pair_id: view.id.clone(),
            worker_id: None,
            approved: false,
            by: by.to_string(),
            source: source.to_string(),
        });
        Ok(view)
    }

    /// Sweeps expired pending device-pairing requests and emits `PairingResolved` for each.
    pub fn sweep_expired_pairings(&self) -> usize {
        let expired = self.fleet.pairings.sweep_expired();
        let count = expired.len();
        for view in expired {
            self.emit_fleet_event(FleetEvent::PairingResolved {
                pair_id: view.id,
                worker_id: None,
                approved: false,
                by: "system".to_string(),
                source: "expired".to_string(),
            });
        }
        count
    }

    /// Builds a `WorkerInventoryView` for `rec`, enriched with live connection metrics if online.
    pub fn worker_inventory_view(&self, rec: &WorkerRecord) -> WorkerInventoryView {
        let live = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(&rec.id)
            .cloned();
        let mut view = build_inventory_view(rec, live.as_ref(), now_unix_secs());
        view.health_history = self.fleet.rmm.health.get(&rec.id);
        view
    }

    pub(super) fn kick_worker_connections(&self, id: &str, reason: &str) -> usize {
        let handle = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned();
        if let Some(ref h) = handle {
            h.note_disconnect(reason);
        }
        // Trigger registry kick first so `handle_worker` sees `kicked_by_registry = true`
        // and aborts the live transport immediately.
        let reg_kicked = self.registry.kick_token(&format!("wid:{id}"));
        if reg_kicked > 0 {
            return reg_kicked;
        }
        if let Some(h) = handle {
            let _ = h.kill.send(true);
            1
        } else {
            0
        }
    }

    /// Freezes a worker's Ed25519 identity and immediately disconnects any live session for `id`.
    pub fn freeze_worker_identity(&self, id: &str) -> Result<Option<(WorkerRecord, usize)>> {
        let Some(rec) = self
            .fleet
            .inventory
            .set_identity_status(id, IdentityStatus::Frozen)?
        else {
            return Ok(None);
        };
        let kicked = self.kick_worker_connections(id, "worker identity frozen by admin");
        Ok(Some((rec, kicked)))
    }

    /// Unfreezes a worker's Ed25519 identity, allowing it to reconnect.
    pub fn unfreeze_worker_identity(&self, id: &str) -> Result<Option<WorkerRecord>> {
        self.fleet
            .inventory
            .set_identity_status(id, IdentityStatus::Active)
    }

    /// Permanently revokes a worker's Ed25519 identity (until reactivated) and kicks live connections.
    pub fn revoke_worker_identity(&self, id: &str) -> Result<Option<(WorkerRecord, usize)>> {
        let Some(rec) = self
            .fleet
            .inventory
            .set_identity_status(id, IdentityStatus::Revoked)?
        else {
            return Ok(None);
        };
        let kicked = self.kick_worker_connections(id, "worker identity revoked by admin");
        Ok(Some((rec, kicked)))
    }

    /// Issues a single-use finite-TTL reactivation token bound to an existing worker ID.
    pub fn create_reactivation_token(
        &self,
        worker_id: &str,
        ttl_secs: u64,
    ) -> Result<Option<CreatedToken>> {
        if self.fleet.inventory.get(worker_id).is_none() {
            return Ok(None);
        }
        let created = self.tokens.create_activation(
            &format!("reactivate-{worker_id}"),
            ActivationTokenOpts {
                ttl_secs: Some(ttl_secs.clamp(60, 86_400)),
                max_uses: Some(1),
                debug_unlimited: false,
                allowed_tags: Vec::new(),
                reactivate_worker_id: Some(worker_id.to_string()),
                require_approval: None,
                enroll_compat: false,
            },
        )?;
        self.registry
            .notify_token_changed(&created.view.id, "active");
        Ok(Some(created))
    }

    /// Updates `approved_tags` for `id` and refreshes any live worker handle's effective tags.
    pub fn patch_worker_approved_tags(
        &self,
        id: &str,
        approved_tags: Option<&[String]>,
    ) -> Result<Option<WorkerRecord>> {
        let Some(rec) = self.fleet.inventory.set_approved_tags(id, approved_tags)? else {
            return Ok(None);
        };
        let live = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned();
        if let Some(h) = live.as_ref() {
            h.set_tags(rec.effective_tags());
        }
        Ok(Some(rec))
    }

    /// Subscribes to real-time connection and token lifecycle events.
    pub fn subscribe_events(&self) -> broadcast::Receiver<ConnEvent> {
        self.registry.subscribe()
    }

    /// Subscribes to internal fleet broadcast events (RMM alerts, approvals, enrollments).
    pub fn subscribe_fleet_events(&self) -> broadcast::Receiver<FleetEvent> {
        self.fleet.subscribe_fleet_events()
    }

    /// Broadcasts a [`FleetEvent`] to all active subscribers.
    pub fn emit_fleet_event(&self, ev: FleetEvent) {
        self.fleet.emit_fleet_event(ev);
    }

    /// Attaches (or clears) the live Telegram Bot API hub.
    pub fn set_telegram_hub(&self, hub: Option<Arc<crate::telegram::TelegramHub>>) {
        self.fleet.set_telegram_hub(hub);
    }

    /// Returns the attached Telegram Bot API hub, if any.
    pub fn telegram_hub(&self) -> Option<Arc<crate::telegram::TelegramHub>> {
        self.fleet.telegram_hub()
    }
}

pub(super) fn build_inventory_view(
    rec: &crate::fleet::inventory::WorkerRecord,
    live: Option<&Arc<WorkerHandle>>,
    now: u64,
) -> WorkerInventoryView {
    let server_version = env!("CARGO_PKG_VERSION");
    let mut view = WorkerInventoryView {
        id: rec.id.clone(),
        status: if rec.approved {
            "offline".to_string()
        } else {
            "pending".to_string()
        },
        online: false,
        hostname: rec.hostname.clone(),
        os: rec.os.clone(),
        arch: rec.arch.clone(),
        version: rec.version.clone(),
        version_mismatch: !rec.version.is_empty() && rec.version != server_version,
        tags: rec.effective_tags(),
        hello_tags: rec.tags.clone(),
        extra_tags: rec.extra_tags.clone(),
        removed_tags: rec.removed_tags.clone(),
        notes: rec.notes.clone(),
        last_peer: rec.last_peer.clone(),
        first_seen: rec.first_seen,
        last_seen: rec.last_seen,
        offline_secs: if rec.approved {
            Some(now.saturating_sub(rec.last_seen))
        } else {
            None
        },
        total_connected_secs: WorkerInventory::live_total_secs(rec, now),
        last_disconnect_reason: rec.last_disconnect_reason.clone(),
        connected_secs: None,
        rtt_ms: None,
        active_tasks: 0,
        inflight: 0,
        draining: false,
        control: false,
        prompt: false,
        shell_pty: false,
        introspect: false,
        shell_reattach: false,
        remote_approval: false,
        sessions: false,
        files: false,
        upload: false,
        permission: None,
        cwd: None,
        token_name: None,
        approved: rec.approved,
        pending_since: rec.pending_since,
        health: None,
        health_level: None,
        health_age_secs: None,
        health_history: Vec::new(),
        has_identity: rec.identity_pubkey.is_some(),
        identity_status: rec.identity_status,
        activated_by_token_id: rec.activated_by_token_id.clone(),
        activated_by_token_name: rec.activated_by_token_name.clone(),
        approved_tags: rec.approved_tags.clone(),
    };
    if let Some(w) = live {
        let (status, rtt_ms, active_tasks, inflight) = worker_metrics(w);
        view.status = status;
        view.online = true;
        view.version = w.info.version.clone();
        view.version_mismatch = w.info.version != server_version;
        view.tags = w.effective_tags();
        view.offline_secs = None;
        view.connected_secs = Some(w.connected_at.elapsed().as_secs());
        view.rtt_ms = rtt_ms;
        view.active_tasks = active_tasks;
        view.inflight = inflight;
        view.draining = w.is_draining();
        let caps = w.caps();
        view.control = caps.control;
        view.prompt = caps.prompt;
        view.shell_pty = caps.shell_pty;
        view.introspect = caps.introspect;
        view.shell_reattach = caps.shell_reattach;
        view.remote_approval = caps.remote_approval;
        view.sessions = caps.sessions;
        view.files = caps.files;
        view.upload = caps.upload;
        view.permission = Some(w.info.permission.clone());
        view.cwd = Some(w.info.cwd.clone());
        view.token_name = Some(w.token_name.clone());
        view.last_peer = w.info.peer.clone();
        if let Some((h, received_ms)) = w.health_snapshot() {
            view.health_level = Some(health_level(&h).to_string());
            view.health_age_secs = Some(now.saturating_sub(received_ms / 1000));
            view.health = Some(h);
        }
    }
    view
}

pub(super) fn worker_metrics(w: &WorkerHandle) -> (String, Option<u64>, usize, usize) {
    let rtt = w.rtt_ms.load(Ordering::Relaxed);
    let rtt_ms = if rtt == RTT_UNSET {
        None
    } else {
        Some(rtt as u64)
    };
    let missed = w.missed_pings.load(Ordering::Relaxed);
    let active_tasks = w.active_tasks.load(Ordering::Relaxed);
    let max_inf = w.info.caps.max_inflight.clamp(1, 16);
    let inflight = max_inf.saturating_sub(w.inflight.available_permits());
    let status = if missed > 0 {
        "degraded".to_string()
    } else if active_tasks > 0 {
        "busy".to_string()
    } else {
        "online".to_string()
    };
    (status, rtt_ms, active_tasks, inflight)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::audit::{AuditOutcome, AuditQuery};
    use harness_agent::agy_store::{AgyLedger, LedgerEntry, RetentionConfig, SessionPurpose};

    #[test]
    fn agy_session_gc_helper_evicts_expired_and_emits_metadata_only_audit() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts_root = tmp.path().join("accounts");
        std::fs::create_dir_all(&accounts_root).unwrap();
        let ledger = AgyLedger::open(tmp.path().join("agy_sessions/ledger.jsonl"));

        let now: u64 = 10_000_000;
        let expired_id = "aaaa-0001";
        let live_id = "aaaa-0002";
        let fresh_id = "aaaa-0003";

        let mk_dir = |sid: &str, bytes: &[u8]| {
            let dir = accounts_root
                .join("alice")
                .join("antigravity-cli")
                .join("brain")
                .join(sid);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("data.bin"), bytes).unwrap();
            dir
        };

        let expired_dir = mk_dir(expired_id, b"expired-bytes");
        let live_dir = mk_dir(live_id, b"live-keep");
        let fresh_dir = mk_dir(fresh_id, b"fresh");

        ledger
            .record(&LedgerEntry::new(
                expired_id,
                "alice",
                &SessionPurpose::Advise,
                now - 2 * 86_400,
            ))
            .unwrap();
        ledger
            .record(&LedgerEntry::new(
                live_id,
                "alice",
                &SessionPurpose::Advise,
                now - 2 * 86_400,
            ))
            .unwrap();
        ledger
            .record(&LedgerEntry::new(
                fresh_id,
                "alice",
                &SessionPurpose::Advise,
                now - 60,
            ))
            .unwrap();

        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let core = state.admin_core();
        let live_ids: HashSet<String> = [live_id.to_string()].into_iter().collect();
        let cfg = RetentionConfig::default();

        let report = core.run_agy_session_gc_with(&ledger, &accounts_root, now, &cfg, &live_ids);
        assert_eq!(report.planned, 1);
        assert_eq!(report.removed, 1);
        assert_eq!(report.bytes_freed, 13);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.removed_ids, vec![expired_id.to_string()]);

        assert!(!expired_dir.exists());
        assert!(live_dir.exists());
        assert!(fresh_dir.exists());

        let remaining: Vec<_> = ledger.load().into_iter().map(|e| e.session_id).collect();
        assert_eq!(remaining, vec![live_id.to_string(), fresh_id.to_string()]);

        let audits = core.audit.recent(&AuditQuery {
            action_prefix: Some("agy.gc".to_string()),
            ..Default::default()
        });
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].action, "agy.gc");
        assert_eq!(audits[0].outcome, AuditOutcome::Ok);
        assert_eq!(audits[0].actor, AuditActor::system());
        assert!(audits[0].target.is_none());
        assert_eq!(
            audits[0].detail,
            json!({
                "planned": 1,
                "removed": 1,
                "bytes_freed": 13,
                "errors": 0,
            })
        );
        let serialized = serde_json::to_string(&audits[0]).unwrap();
        assert!(!serialized.contains(expired_id));
        assert!(!serialized.contains("alice"));
        assert!(!serialized.contains(tmp.path().to_string_lossy().as_ref()));

        // Second pass has nothing left to evict and emits no extra audit record.
        let second = core.run_agy_session_gc_with(&ledger, &accounts_root, now, &cfg, &live_ids);
        assert_eq!(second.planned, 0);
        assert_eq!(second.removed, 0);
        assert_eq!(second.bytes_freed, 0);
        assert!(second.errors.is_empty());
        assert_eq!(
            core.audit
                .recent(&AuditQuery {
                    action_prefix: Some("agy.gc".to_string()),
                    ..Default::default()
                })
                .len(),
            1
        );
    }
}
