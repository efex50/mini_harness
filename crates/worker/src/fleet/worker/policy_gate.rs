//! Enforcement of the worker local policy (G14) and task leases (G15).
//!
//! Every server request passes [`WorkerRuntime::policy_gate`] before dispatch. Without
//! `--policy-file` the gate is a no-op; with it, anything not explicitly allowed is denied.

use harness_core::lease::{AuditChain, LeaseRef, LeaseStore, LeaseUse, TaskLease};
use harness_core::policy::{
    CAP_ACTION_PREFIX, CAP_FILES_READ, CAP_FILES_WRITE, CAP_SHELL, PathAccess, PolicyEnvelope,
    WorkerPolicy, run_action, verify_policy_envelope, write_atomic_private,
};

use super::*;

type Denial = (i64, String);

/// Resolves the local policy rule for a `harness/tool_call` target.
///
/// Every workspace tool is descriptor-backed: the rule comes from
/// [`WorkspaceToolDescriptor::worker_rule`] when the tool opts into
/// [`WorkspaceSurface::FleetWorker`]. No legacy fallback arms remain, so any other name
/// (`subagent`, `fleet`, unknown tools) has no rule.
pub(super) fn worker_rule_for(name: &str) -> Option<WorkerRule> {
    let desc = workspace_tool_descriptor(name)?;
    desc.supports(WorkspaceSurface::FleetWorker)
        .then_some(desc.worker_rule)
        .flatten()
}

fn denied(msg: impl std::fmt::Display) -> Denial {
    (ERR_DENIED, format!("denied by worker policy: {msg}"))
}

fn invalid(msg: impl std::fmt::Display) -> Denial {
    (ERR_INVALID_PARAMS, format!("invalid params: {msg}"))
}

/// Policy state shared by all connections of one worker process.
pub(super) struct PolicyHost {
    policy: std::sync::RwLock<Arc<WorkerPolicy>>,
    path: PathBuf,
    keys_dir: Option<PathBuf>,
    pub(super) audit: AuditChain,
    /// Worker secrets and policy material: never reachable through file RPCs or actions.
    protected: Vec<PathBuf>,
}

impl PolicyHost {
    /// `None` without `--policy-file`. Any problem with a requested policy is fatal.
    pub(super) fn load(cfg: &WorkerConfig) -> anyhow::Result<Option<Arc<Self>>> {
        let Some(path) = cfg.policy_file.as_deref() else {
            if cfg.policy_keys_dir.is_some() {
                return Err(anyhow!("--policy-keys-dir requires --policy-file"));
            }
            return Ok(None);
        };
        let policy = WorkerPolicy::load(path)?;
        policy.check_executables()?;
        let path = std::fs::canonicalize(path)?;
        let audit = AuditChain::open(&scope::audit_log_path(cfg))?;
        let protected = scope::protected_paths(cfg);
        audit.append(
            "policy_applied",
            None,
            json!({ "serial": policy.serial, "source": "file" }),
        )?;
        Ok(Some(Arc::new(Self {
            policy: std::sync::RwLock::new(Arc::new(policy)),
            path,
            keys_dir: cfg.policy_keys_dir.clone(),
            audit,
            protected,
        })))
    }

    pub(super) fn policy(&self) -> Arc<WorkerPolicy> {
        Arc::clone(&self.policy.read().unwrap_or_else(|p| p.into_inner()))
    }

    /// L3 opt-in of the active policy.
    #[cfg(feature = "acp")]
    pub(super) fn allows_scope_leases(&self) -> bool {
        self.policy().allow_scope_leases
    }

    fn is_protected(&self, canonical: &Path) -> bool {
        self.protected.iter().any(|p| canonical.starts_with(p))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum HeldKind {
    Shell,
    Exec,
    Task,
}

/// A long-running capability opened under leases; closed when any of them ends.
pub(super) struct Held {
    /// `(lease_id, task_id)`
    leases: Vec<(String, String)>,
    deadline: Instant,
}

#[derive(Default)]
pub(super) struct LeaseState {
    store: LeaseStore,
    held: HashMap<(HeldKind, String), Held>,
}

fn lease_ref(params: &Value) -> Result<Option<LeaseRef>, Denial> {
    match params.get("lease") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| invalid(format!("lease: {e}"))),
    }
}

fn str_param<'a>(params: &'a Value, key: &str) -> Result<&'a str, Denial> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("missing `{key}`")))
}

/// Lowers `timeout_ms` so a leased command cannot outlive its lease.
pub(super) fn clamp_timeout(params: &mut Value, deadline: Instant) {
    let left = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .max(100) as u64;
    if let Some(obj) = params.as_object_mut() {
        let wanted = obj.get("timeout_ms").and_then(Value::as_u64);
        obj.insert(
            "timeout_ms".to_string(),
            json!(wanted.unwrap_or(30_000).min(left)),
        );
    }
}

impl WorkerRuntime {
    fn lease_state(&self) -> std::sync::MutexGuard<'_, LeaseState> {
        self.leases.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn audit(
        &self,
        event: &str,
        lease: Option<&TaskLease>,
        detail: Value,
    ) -> Result<Option<String>, Denial> {
        let Some(host) = self.host.as_deref() else {
            return Ok(None);
        };
        host.audit
            .append(event, lease, detail)
            .map(Some)
            .map_err(|err| {
                wlog!(self, error: "audit log write failed: {err:#}");
                denied("the local audit log cannot be written")
            })
    }

    /// Checks (and consumes) a lease when the policy requires one or the request names one.
    fn use_lease(
        &self,
        policy: &WorkerPolicy,
        capability: &str,
        reference: Option<&LeaseRef>,
    ) -> Result<Option<LeaseUse>, Denial> {
        if !policy.requires_lease(capability) && reference.is_none() {
            return Ok(None);
        }
        let result = self
            .lease_state()
            .store
            .authorize(capability, reference, Instant::now());
        self.audit_lease_use(capability, result)
    }

    fn audit_lease_use(
        &self,
        capability: &str,
        result: anyhow::Result<LeaseUse>,
    ) -> Result<Option<LeaseUse>, Denial> {
        match result {
            Ok(used) => {
                self.audit(
                    "lease_used",
                    Some(&used.lease),
                    json!({ "exhausted": used.exhausted }),
                )?;
                Ok(Some(used))
            }
            Err(err) => {
                self.audit(
                    "lease_denied",
                    None,
                    json!({ "capability": capability, "reason": err.to_string() }),
                )?;
                Err(denied(format!(
                    "{err} (fix: grant one with POST /api/workers/<id>/leases)"
                )))
            }
        }
    }

    fn require_flag(&self, allowed: bool, capability: &str, flag: &str) -> Result<(), Denial> {
        if allowed {
            return Ok(());
        }
        self.audit(
            "lease_denied",
            None,
            json!({ "capability": capability, "reason": format!("{flag} is false") }),
        )?;
        Err(denied(format!(
            "{capability} is not allowed (`{flag}` is false in the local policy)"
        )))
    }

    fn hold(&self, kind: HeldKind, id: &str, uses: &[LeaseUse]) {
        let Some(deadline) = uses.iter().map(|u| u.deadline).min() else {
            return;
        };
        let held = Held {
            leases: uses
                .iter()
                .map(|u| (u.lease.lease_id.clone(), u.lease.task_id.clone()))
                .collect(),
            deadline,
        };
        // A reused id tracks every lease and the earliest deadline: it can only close sooner.
        match self.lease_state().held.entry((kind, id.to_string())) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let current = entry.get_mut();
                current.deadline = current.deadline.min(held.deadline);
                current.leases.extend(held.leases);
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(held);
            }
        }
    }

    /// Resolves `params.path` against `guard`, applies the policy and rewrites it to the
    /// canonical path.
    fn gate_path(
        &self,
        guard: &WorkspaceGuard,
        host: &PolicyHost,
        policy: &WorkerPolicy,
        params: &mut Value,
        accesses: &[PathAccess],
    ) -> Result<(), Denial> {
        let raw = params
            .get("path")
            .and_then(Value::as_str)
            .filter(|p| !p.trim().is_empty())
            .unwrap_or(".")
            .to_string();
        let resolved = if accesses.contains(&PathAccess::Write) {
            let full = guard.root().join(&raw);
            if std::fs::symlink_metadata(&full).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(invalid("target is a symlink"));
            }
            guard.resolve_for_write(&raw)
        } else {
            guard.resolve_existing(&raw)
        }
        .map_err(|e| (ERR_INVALID_PARAMS, format!("{e:#}")))?;
        let allowed = !host.is_protected(&resolved)
            && accesses.iter().all(|a| policy.allows_path(&resolved, *a));
        let Some(text) = resolved.to_str().filter(|_| allowed) else {
            self.audit(
                "lease_denied",
                None,
                json!({ "path": resolved.to_string_lossy(), "reason": "path not allowed" }),
            )?;
            return Err(denied(format!("path `{raw}` is not allowed by [paths]")));
        };
        let obj = params
            .as_object_mut()
            .ok_or_else(|| invalid("expected an object"))?;
        obj.insert("path".to_string(), json!(text));
        Ok(())
    }

    /// Capabilities that run arbitrary code need every free flag and every required lease.
    fn full_trust_leases(&self, policy: &WorkerPolicy) -> Result<Vec<LeaseUse>, Denial> {
        self.require_flag(policy.allow_free_exec, "agent access", "allow_free_exec")?;
        self.require_flag(policy.allow_free_shell, "agent access", "allow_free_shell")?;
        self.require_flag(policy.allow_free_files, "agent access", "allow_free_files")?;
        let mut uses = Vec::new();
        for capability in [CAP_SHELL, CAP_FILES_READ, CAP_FILES_WRITE] {
            uses.extend(self.use_lease(policy, capability, None)?);
        }
        Ok(uses)
    }

    fn gate_tool_call(
        &self,
        host: &PolicyHost,
        policy: &WorkerPolicy,
        params: &mut Value,
    ) -> Result<(), Denial> {
        let reference = lease_ref(params)?;
        let name = str_param(params, "name")?.to_string();
        if params.get("arguments").is_none_or(Value::is_null) {
            params["arguments"] = json!({});
        }
        let args = &mut params["arguments"];
        match worker_rule_for(name.as_str()) {
            Some(WorkerRule::ReadPath) => {
                str_param(args, "path")?;
                self.gate_path(&self.guard, host, policy, args, &[PathAccess::Read])?;
                self.use_lease(policy, CAP_FILES_READ, reference.as_ref())?;
            }
            Some(WorkerRule::EditPath) => {
                str_param(args, "path")?;
                // The edit result echoes file content, so read access is needed too.
                let accesses = [PathAccess::Read, PathAccess::Write];
                self.gate_path(&self.guard, host, policy, args, &accesses)?;
                self.use_lease(policy, CAP_FILES_WRITE, reference.as_ref())?;
            }
            Some(WorkerRule::Shell) => {
                self.require_flag(policy.allow_free_exec, CAP_SHELL, "allow_free_exec")?;
                if let Some(used) = self.use_lease(policy, CAP_SHELL, reference.as_ref())? {
                    clamp_timeout(args, used.deadline);
                }
            }
            Some(WorkerRule::Traverse) => {
                // Recursive output cannot be filtered, so no protected or denied path may be
                // reachable. `files/list` and `files/read` work with path rules.
                let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
                let dir = self
                    .guard
                    .resolve_existing(raw)
                    .map_err(|e| (ERR_INVALID_PARAMS, format!("{e:#}")))?;
                let clean = policy.allow_free_files
                    && policy.paths.deny.is_empty()
                    && !host
                        .protected
                        .iter()
                        .any(|p| p.starts_with(&dir) || dir.starts_with(p));
                self.require_flag(
                    clean,
                    "recursive listing/search",
                    "allow_free_files (with no deny rules)",
                )?;
                self.use_lease(policy, CAP_FILES_READ, reference.as_ref())?;
            }
            None => {
                self.full_trust_leases(policy)?;
            }
        }
        Ok(())
    }

    /// Applies the live local ceiling to a canonical `target` already resolved by the confined guard.
    /// Policy updates, exact lease checks and consumption share the same lease lock.
    pub(super) fn gate_scoped_tool(
        &self,
        rule: WorkerRule,
        target: &Path,
        reference: Option<&LeaseRef>,
        consume: bool,
    ) -> Result<Option<Instant>, Denial> {
        let host = self.host.as_deref();
        let protected_paths;
        let protected = if let Some(host) = host {
            &host.protected
        } else {
            protected_paths = scope::protected_paths(&self.cfg);
            &protected_paths
        };
        let overlaps = |path: &Path| {
            protected
                .iter()
                .any(|p| p.starts_with(path) || path.starts_with(p))
        };
        let protected_target = match rule {
            WorkerRule::Shell | WorkerRule::Traverse => overlaps(target),
            _ => protected.iter().any(|p| target.starts_with(p)),
        };
        if protected_target {
            return Err(denied("target overlaps a protected worker path"));
        }

        let Some(host) = host else {
            return if reference.is_some() {
                Err(denied("leases need a local policy (--policy-file)"))
            } else {
                Ok(None)
            };
        };
        let mut state = self.lease_state();
        let policy = host.policy();
        let (allowed, capability) = match rule {
            WorkerRule::ReadPath => (policy.allows_path(target, PathAccess::Read), CAP_FILES_READ),
            WorkerRule::EditPath => (
                policy.allows_path(target, PathAccess::Read)
                    && policy.allows_path(target, PathAccess::Write),
                CAP_FILES_WRITE,
            ),
            WorkerRule::Traverse => (
                policy.allow_free_files && policy.paths.deny.is_empty(),
                CAP_FILES_READ,
            ),
            WorkerRule::Shell => (
                policy.allow_free_exec && policy.paths.deny.is_empty(),
                CAP_SHELL,
            ),
        };
        if !allowed {
            return Err(denied("target or tool is not allowed by the local policy"));
        }
        let Some(reference) = reference else {
            return if policy.requires_lease(capability) {
                Err(denied("an exact lease reference is required"))
            } else {
                Ok(None)
            };
        };

        let now = Instant::now();
        if !consume {
            state
                .store
                .check(capability, reference, now)
                .map_err(denied)?;
            return Ok(None);
        }
        let used = state.store.authorize(capability, Some(reference), now);
        drop(state);
        Ok(self
            .audit_lease_use(capability, used)?
            .map(|used| used.deadline))
    }

    /// U3: panel configuration can never raise the worker above the local policy.
    fn gate_configure(&self, policy: &WorkerPolicy, params: &Value) -> Result<(), Denial> {
        let enabled = |key: &str| params.get(key).and_then(Value::as_bool) == Some(true);
        let auto_all = params
            .get("permission")
            .and_then(Value::as_str)
            .and_then(PermissionMode::parse)
            == Some(PermissionMode::AutoAll);
        if auto_all && !policy.allow_free_exec {
            return Err(denied(
                "permission auto-all exceeds the local policy ceiling",
            ));
        }
        if enabled("allow_remote_shell") && !policy.allow_free_shell {
            return Err(denied("remote shell exceeds the local policy ceiling"));
        }
        if enabled("allow_remote_upload") && !policy.allows_capability(CAP_FILES_WRITE) {
            return Err(denied("remote upload exceeds the local policy ceiling"));
        }
        Ok(())
    }

    pub(super) async fn policy_gate(&self, req: &mut IncomingRequest) -> Result<(), Denial> {
        let Some(host) = self.host.clone() else {
            return Ok(());
        };
        let policy = host.policy();
        match req.method.as_str() {
            "ping"
            | "worker/logs"
            | "worker/inventory_collect"
            | "worker/processes"
            | "worker/kill"
            | "worker/control"
            | "fleet/cancel"
            | METHOD_STEER_TASK
            | "fleet/exec_cancel"
            | "shell/close"
            | "tunnel/close"
            | "worker/action"
            | "worker/policy_update"
            | "worker/lease_grant"
            | "worker/lease_revoke"
            | "worker/task_ended"
            | "worker/probe_subdir"
            // Checked against --max-project-escape and [paths].deny by its handler.
            | "scope/grant" => Ok(()),
            "tunnel/open" => Err(denied(
                "port forwarding is not available while --policy-file is active",
            )),
            "worker/configure" => self.gate_configure(&policy, &req.params),
            method @ ("files/list" | "files/stat" | "files/read" | "files/write") => {
                let (access, capability) = if method == "files/write" {
                    (PathAccess::Write, CAP_FILES_WRITE)
                } else {
                    (PathAccess::Read, CAP_FILES_READ)
                };
                let reference = lease_ref(&req.params)?;
                if req.params.is_null() {
                    req.params = json!({});
                }
                // Only `files/write` has a `subdir`: resolve `path` with the guard its handler
                // uses, so the checked path is the written one.
                let subdir = match req.params.get("subdir") {
                    Some(v) if method == "files/write" && !v.is_null() => Some(
                        v.as_str()
                            .ok_or_else(|| invalid("`subdir` must be a string"))?,
                    ),
                    _ => None,
                };
                let guard = files::files_write_guard(&self.guard, subdir)?;
                self.gate_path(&guard, &host, &policy, &mut req.params, &[access])?;
                self.use_lease(&policy, capability, reference.as_ref())?;
                Ok(())
            }
            "harness/tool_call" => self.gate_tool_call(&host, &policy, &mut req.params),
            // The scoped handlers check the live policy against their confined guard.
            METHOD_TOOL_PREFLIGHT_V1 | METHOD_TOOL_CALL_V1 => Ok(()),
            "sessions/list" | "sessions/history" => {
                self.full_trust_leases(&policy)?;
                Ok(())
            }
            "fleet/run_task" => {
                let task_id = str_param(&req.params, "task_id")?.to_string();
                let uses = self.full_trust_leases(&policy)?;
                self.hold(HeldKind::Task, &task_id, &uses);
                Ok(())
            }
            "fleet/exec_stream" => {
                self.require_flag(policy.allow_free_exec, CAP_SHELL, "allow_free_exec")?;
                let reference = lease_ref(&req.params)?;
                let exec_id = str_param(&req.params, "exec_id")?.to_string();
                if let Some(used) = self.use_lease(&policy, CAP_SHELL, reference.as_ref())? {
                    clamp_timeout(&mut req.params, used.deadline);
                    self.hold(HeldKind::Exec, &exec_id, &[used]);
                }
                Ok(())
            }
            "shell/open" => {
                self.require_flag(policy.allow_free_shell, CAP_SHELL, "allow_free_shell")?;
                let reference = lease_ref(&req.params)?;
                let shell_id = str_param(&req.params, "shell_id")?.to_string();
                if let Some(used) = self.use_lease(&policy, CAP_SHELL, reference.as_ref())? {
                    self.hold(HeldKind::Shell, &shell_id, &[used]);
                }
                Ok(())
            }
            "shell/attach" => {
                self.require_flag(policy.allow_free_shell, CAP_SHELL, "allow_free_shell")?;
                let shell_id = str_param(&req.params, "shell_id")?;
                let live = self
                    .lease_state()
                    .held
                    .get(&(HeldKind::Shell, shell_id.to_string()))
                    .is_some_and(|h| h.deadline > Instant::now());
                if policy.requires_lease(CAP_SHELL) && !live {
                    return Err(denied("the lease for this shell has ended"));
                }
                Ok(())
            }
            other => Err((ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))),
        }
    }

    /// Removes denied and protected entries from a `files/list` result.
    pub(super) fn filter_listing(&self, dir: &str, listing: &mut Value) {
        let Some(host) = self.host.as_deref() else {
            return;
        };
        let policy = host.policy();
        if let Some(entries) = listing.get_mut("entries").and_then(Value::as_array_mut) {
            entries.retain(|e| {
                e.get("name").and_then(Value::as_str).is_some_and(|name| {
                    let full = Path::new(dir).join(name);
                    !policy.path_denied(&full) && !host.is_protected(&full)
                })
            });
        }
    }

    // -----------------------------------------------------------------------
    // Lease lifecycle
    // -----------------------------------------------------------------------

    /// Stops shells, execs and tasks matching `pred`.
    async fn close_held(&self, keys: Vec<(HeldKind, String)>) {
        for (kind, id) in keys {
            match kind {
                HeldKind::Shell =>
                {
                    #[cfg(all(unix, feature = "shell-pty"))]
                    if let Some(ctrl) = self.active_shells.lock().await.get(&id) {
                        ctrl.request_close("lease ended");
                    }
                }
                HeldKind::Exec => {
                    if let Some(entry) = self.active_execs.lock().await.get(&id) {
                        let _ = entry.cancel_tx.send(true);
                    }
                }
                HeldKind::Task => {
                    if let Some(entry) = self.active_tasks.lock().await.get(&id) {
                        let _ = entry.cancel_tx.send(true);
                    }
                }
            }
        }
    }

    fn take_held(&self, pred: impl Fn(&Held) -> bool) -> Vec<(HeldKind, String)> {
        let mut state = self.lease_state();
        let keys: Vec<_> = state
            .held
            .iter()
            .filter(|(_, held)| pred(held))
            .map(|(key, _)| key.clone())
            .collect();
        for key in &keys {
            state.held.remove(key);
        }
        keys
    }

    fn audit_removed(&self, event: &str, leases: &[TaskLease], reason: &str) {
        for lease in leases {
            let _ = self.audit(event, Some(lease), json!({ "reason": reason }));
        }
    }

    pub(super) async fn sweep_leases(&self) {
        let now = Instant::now();
        let expired = self.lease_state().store.sweep(now);
        self.audit_removed("lease_expired", &expired, "ttl");
        let keys = self.take_held(|h| h.deadline <= now);
        self.close_held(keys).await;
    }

    async fn revoke_lease(&self, lease_id: &str) -> bool {
        let removed = self.lease_state().store.revoke(lease_id);
        let keys = self.take_held(|h| h.leases.iter().any(|(id, _)| id == lease_id));
        let found = removed.is_some() || !keys.is_empty();
        self.revoke_lease_scopes(removed.as_slice()).await;
        self.audit_removed("lease_revoked", removed.as_slice(), "revoked");
        self.close_held(keys).await;
        found
    }

    pub(super) async fn end_task_leases(&self, task_id: &str) -> usize {
        let removed = self.lease_state().store.end_task(task_id);
        let keys = self.take_held(|h| h.leases.iter().any(|(_, task)| task == task_id));
        self.audit_removed("lease_revoked", &removed, "task_ended");
        self.revoke_lease_scopes(&removed).await;
        self.close_held(keys).await;
        removed.len()
    }

    pub(super) async fn drop_all_leases(&self, reason: &str) {
        let removed = self.lease_state().store.clear();
        self.audit_removed("lease_revoked", &removed, reason);
        self.revoke_lease_scopes(&removed).await;
        let keys = self.take_held(|_| true);
        self.close_held(keys).await;
    }

    pub(super) async fn handle_lease_grant(&self, req: IncomingRequest) {
        let result = match serde_json::from_value::<TaskLease>(req.params) {
            Ok(lease) if lease.scope.is_some() => self.grant_scope_lease(lease).await,
            Ok(lease) => self.grant_lease(lease),
            Err(err) => Err(invalid(err)),
        };
        reply(req.responder, result).await;
    }

    /// L3: a signed path lease, added to the running task's scope.
    async fn grant_scope_lease(&self, lease: TaskLease) -> Result<Value, Denial> {
        // Held while applying so the task cannot end in between.
        let tasks = self.active_tasks.lock().await;
        let result = self.admit_scope_lease(
            &lease,
            tasks
                .get(&lease.task_id)
                .filter(|e| !*e.cancel_tx.borrow())
                .map(|e| &e.scope),
        );
        match result {
            Ok(ttl) => {
                wlog!(
                    self,
                    "scope lease granted id={} capability={} ttl_secs={ttl}",
                    lease.lease_id,
                    lease.capability
                );
                Ok(json!({ "lease_id": lease.lease_id, "ttl_secs": ttl }))
            }
            Err(err) => {
                self.audit_scope_lease_denied(&lease, &format!("{err:#}"));
                Err(denied(format!("lease rejected: {err:#}")))
            }
        }
    }

    fn admit_scope_lease(
        &self,
        lease: &TaskLease,
        scope: Option<&ScopeSet>,
    ) -> anyhow::Result<u64> {
        let host = self
            .host
            .as_deref()
            .context("leases need a local policy (--policy-file)")?;
        let scope = scope.context("the lease's task is not active")?;
        // Policy is read under the lease lock so an update cannot slip in between.
        let mut state = self.lease_state();
        let policy = host.policy();
        let (path, access) = self.check_scope_lease(&policy, lease)?;
        let deadline = state.store.grant(
            lease.clone(),
            &self.cfg.id,
            policy.max_lease_ttl_secs,
            &policy.lease_keys,
            now_ms() / 1000,
            Instant::now(),
        )?;
        self.apply_scope_lease(scope, lease, path, access, deadline)
            .inspect_err(|_| {
                state.store.revoke(&lease.lease_id);
            })?;
        Ok(deadline.saturating_duration_since(Instant::now()).as_secs())
    }

    fn grant_lease(&self, lease: TaskLease) -> Result<Value, Denial> {
        let host = self
            .host
            .as_deref()
            .ok_or_else(|| denied("leases need a local policy (--policy-file)"))?;
        let now_unix = now_ms() / 1000;
        let (policy, result) = {
            // Policy is read under the lease lock so an update cannot slip in between.
            let mut state = self.lease_state();
            let policy = host.policy();
            let result = if policy.allows_capability(&lease.capability) {
                state.store.grant(
                    lease.clone(),
                    &self.cfg.id,
                    policy.max_lease_ttl_secs,
                    &policy.lease_keys,
                    now_unix,
                    Instant::now(),
                )
            } else {
                Err(anyhow!("capability exceeds the local policy"))
            };
            (policy, result)
        };
        match result {
            Ok(deadline) => {
                let ttl = deadline.saturating_duration_since(Instant::now()).as_secs();
                let head = self
                    .audit(
                        "lease_granted",
                        Some(&lease),
                        json!({ "ttl_secs": ttl, "policy_serial": policy.serial }),
                    )
                    .inspect_err(|_| {
                        self.lease_state().store.revoke(&lease.lease_id);
                    })?;
                wlog!(
                    self,
                    "lease granted id={} capability={} ttl_secs={ttl}",
                    lease.lease_id,
                    lease.capability
                );
                Ok(json!({ "lease_id": lease.lease_id, "ttl_secs": ttl, "audit_head": head }))
            }
            Err(err) => {
                self.audit(
                    "lease_denied",
                    Some(&lease),
                    json!({ "reason": format!("{err:#}") }),
                )?;
                Err(denied(format!("lease rejected: {err:#}")))
            }
        }
    }

    pub(super) async fn handle_lease_revoke(&self, req: IncomingRequest) {
        let result = match str_param(&req.params, "lease_id") {
            Ok(id) => Ok(json!({ "revoked": self.revoke_lease(id).await })),
            Err(err) => Err(err),
        };
        reply(req.responder, result).await;
    }

    pub(super) async fn handle_task_ended(&self, req: IncomingRequest) {
        let result = match str_param(&req.params, "task_id") {
            Ok(id) => Ok(json!({ "revoked": self.end_task_leases(id).await })),
            Err(err) => Err(err),
        };
        reply(req.responder, result).await;
    }

    // -----------------------------------------------------------------------
    // Named actions and signed policy updates
    // -----------------------------------------------------------------------

    pub(super) async fn handle_action(&self, req: IncomingRequest) {
        let result = self.run_named_action(req.params).await;
        reply(req.responder, result).await;
    }

    async fn run_named_action(&self, params: Value) -> Result<Value, Denial> {
        let host = self
            .host
            .clone()
            .ok_or_else(|| denied("named actions need a local policy (--policy-file)"))?;
        if self.draining.load(Ordering::SeqCst) {
            return Err((ERR_WORKER_BUSY, "worker is draining".to_string()));
        }
        let _permit = self.inflight_sem.clone().try_acquire_owned().map_err(|_| {
            (
                ERR_WORKER_BUSY,
                "worker inflight capacity reached".to_string(),
            )
        })?;
        let permission = self.permission_mode().await;
        if permission == PermissionMode::Plan {
            return Err(denied("actions are disabled in plan mode"));
        }
        let name = str_param(&params, "action")?.to_string();
        let values = match params.get("params") {
            None | Some(Value::Null) => serde_json::Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => return Err(invalid("`params` must be an object")),
        };
        let reference = lease_ref(&params)?;
        let policy = host.policy();
        let capability = format!("{CAP_ACTION_PREFIX}{name}");
        let argv = match policy.resolve_action(&name, &values) {
            Ok(argv) => argv,
            Err(err) => {
                self.audit(
                    "lease_denied",
                    None,
                    json!({ "capability": capability, "reason": format!("{err:#}") }),
                )?;
                return Err(denied(format!("{err:#}")));
            }
        };
        if argv.iter().skip(1).any(|a| {
            let path = Path::new(a);
            path.is_absolute() && host.is_protected(path)
        }) {
            return Err(denied("argument refers to a protected worker file"));
        }
        // Unlike file and shell requests, actions must name their lease explicitly.
        if policy.requires_lease(&capability) && reference.is_none() {
            return Err(denied(format!(
                "`{capability}` needs a lease reference (task_id, principal, lease_id)"
            )));
        }
        if permission == PermissionMode::Ask
            && !Self::request_remote_exec_approval(
                &self.rpc,
                format!("exec:action-{}", random_hex(8)),
                format!("action: {name}"),
                truncate_chars(&argv.join(" "), APPROVAL_SUMMARY_MAX_CHARS),
                self.cfg.approval_timeout_secs,
            )
            .await
        {
            return Err(denied("remote approval was denied or timed out"));
        }
        let used = self.use_lease(&policy, &capability, reference.as_ref())?;
        let action = &policy.actions[&name];
        let mut timeout = Duration::from_secs(action.timeout_secs);
        if let Some(used) = &used {
            timeout = timeout.min(used.deadline.saturating_duration_since(Instant::now()));
        }
        let argv_sha256 = digest_hex(&ring::digest::digest(
            &ring::digest::SHA256,
            argv.join("\0").as_bytes(),
        ));
        let lease = used.as_ref().map(|u| &u.lease);
        self.audit(
            "action_started",
            lease,
            json!({
                "action": name,
                "action_capability": action.capability,
                "argv_sha256": argv_sha256,
                "params": values.keys().collect::<Vec<_>>(),
            }),
        )?;
        let started = Instant::now();
        let output = run_action(&argv, timeout)
            .await
            .map_err(|e| (-32000, format!("action failed: {e:#}")))?;
        self.audit(
            "action_finished",
            lease,
            json!({
                "action": name,
                "exit": output.exit_code,
                "timed_out": output.timed_out,
                "dur_ms": started.elapsed().as_millis() as u64,
            }),
        )?;
        wlog!(self, "action {name} exit={:?}", output.exit_code);
        serde_json::to_value(output).map_err(|e| (-32000, e.to_string()))
    }

    pub(super) async fn handle_policy_update(&self, req: IncomingRequest) {
        let result = self.apply_policy_update(req.params).await;
        reply(req.responder, result).await;
    }

    async fn apply_policy_update(&self, params: Value) -> Result<Value, Denial> {
        let host = self
            .host
            .clone()
            .ok_or_else(|| denied("this worker has no local policy (--policy-file)"))?;
        let swapped = (|| {
            let keys_dir = host
                .keys_dir
                .as_deref()
                .context("remote updates are disabled (no --policy-keys-dir)")?;
            let envelope: PolicyEnvelope =
                serde_json::from_value(params).context("unsigned or malformed policy envelope")?;
            // Holding the lease lock serializes updates and grants.
            let mut state = self.lease_state();
            let (policy, text) = verify_policy_envelope(
                &envelope,
                keys_dir,
                &self.cfg.id,
                host.policy().serial,
                now_ms() / 1000,
            )?;
            policy.check_executables()?;
            write_atomic_private(&host.path, text.as_bytes())?;
            let serial = policy.serial;
            *host.policy.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(policy);
            let removed = state.store.clear();
            state.held.clear();
            Ok::<_, anyhow::Error>((serial, envelope.key_id, removed))
        })();
        match swapped {
            Ok((serial, key_id, removed)) => {
                self.audit_removed("lease_revoked", &removed, "policy_update");
                self.revoke_lease_scopes(&removed).await;
                // Anything already running was allowed by the old policy: stop it.
                let mut keys: Vec<(HeldKind, String)> = Vec::new();
                #[cfg(all(unix, feature = "shell-pty"))]
                keys.extend(
                    self.active_shells
                        .lock()
                        .await
                        .keys()
                        .map(|id| (HeldKind::Shell, id.clone())),
                );
                keys.extend(
                    self.active_execs
                        .lock()
                        .await
                        .keys()
                        .map(|id| (HeldKind::Exec, id.clone())),
                );
                keys.extend(
                    self.active_tasks
                        .lock()
                        .await
                        .keys()
                        .map(|id| (HeldKind::Task, id.clone())),
                );
                self.close_held(keys).await;
                let head = self.audit(
                    "policy_applied",
                    None,
                    json!({ "serial": serial, "key_id": key_id, "source": "remote" }),
                )?;
                wlog!(self, "policy updated serial={serial} key_id={key_id}");
                Ok(json!({ "serial": serial, "audit_head": head }))
            }
            Err(err) => {
                wlog!(self, warn: "policy update rejected: {err:#}");
                self.audit(
                    "policy_rejected",
                    None,
                    json!({ "reason": format!("{err:#}") }),
                )?;
                Err(denied(format!("policy update rejected: {err:#}")))
            }
        }
    }
}

#[cfg(test)]
impl WorkerRuntime {
    pub(super) fn lease_state_has_exec_lease(&self, exec_id: &str, lease_id: &str) -> bool {
        self.lease_state()
            .held
            .get(&(HeldKind::Exec, exec_id.to_string()))
            .is_some_and(|h| h.leases.iter().any(|(id, _)| id == lease_id))
    }
}

async fn reply(responder: crate::rpc::RpcResponder, result: Result<Value, Denial>) {
    let _ = match result {
        Ok(value) => responder.ok(value).await,
        Err((code, msg)) => responder.err(code, msg).await,
    };
}
