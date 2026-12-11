//! Project scoping: subdir tasks, per-task permission ceiling and L2/L3 scope grants.
//!
//! Everything here is bounded by local flags and the local policy. The server can only ask for
//! less than the host allows, never raise it.

use harness_core::lease::{AuditChain, TaskLease};
use harness_core::policy::{
    CAP_FILES_READ, CAP_FILES_WRITE, CAP_SHELL, PathAccess, WorkerPolicy, canonical_policy_path,
};

use super::*;

/// Upper bound on the entries inspected for deny rules below a granted directory.
const DENY_SCAN_MAX_ENTRIES: usize = 20_000;

/// Local ceiling for L2 grants (another path inside the worker `--cwd`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum MaxProjectEscape {
    #[default]
    None,
    Read,
    Write,
}

impl MaxProjectEscape {
    fn allows(self, access: ScopeAccess) -> bool {
        match self {
            Self::None => false,
            Self::Read => access == ScopeAccess::Read,
            Self::Write => true,
        }
    }
}

/// Permission mode of one task: a request can only narrow the worker's mode, except for
/// `auto-all` on a project (subdir) task when the host opted in.
#[cfg(feature = "acp")]
pub(super) fn task_permission(
    requested: Option<PermissionMode>,
    local: PermissionMode,
    allow_project_auto_all: bool,
    has_subdir: bool,
) -> PermissionMode {
    use PermissionMode::{Ask, AutoAll, AutoRead, Plan};
    match (requested, local) {
        (None, _) => local,
        (Some(Plan), _) => Plan,
        (Some(AutoRead), Ask | AutoAll) => AutoRead,
        (Some(Ask), AutoAll) => Ask,
        (Some(AutoAll), _) if has_subdir && allow_project_auto_all => AutoAll,
        _ => local,
    }
}

/// Whether a task may access paths outside its workspace: a project (subdir) task stays
/// confined unless BOTH the project policy (`requested`) and the worker's local
/// `--allow-outside-workspace` flag (`worker_flag`) opt in.
#[cfg(feature = "acp")]
pub(super) fn task_allow_outside(has_subdir: bool, requested: bool, worker_flag: bool) -> bool {
    if has_subdir {
        requested && worker_flag
    } else {
        worker_flag
    }
}

/// Checks whether `subdir` is a valid relative path inside `root` without escaping via `..` or symlinks.
/// When `create` is true and the directory does not yet exist, creates it strictly inside `root`.
pub(super) fn probe_subdir_sync(root: &Path, subdir: &str, create: bool) -> ProbeOutcome {
    if subdir.trim().is_empty() || subdir.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return ProbeOutcome::OutsideRoot;
    }
    let rel = Path::new(subdir);
    if !rel.is_relative()
        || rel.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return ProbeOutcome::OutsideRoot;
    }
    let canonical_root = match std::fs::canonicalize(root) {
        Ok(p) => p,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return ProbeOutcome::NotFound,
        Err(err) => {
            return ProbeOutcome::Error {
                msg: err.to_string(),
            };
        }
    };
    let joined = root.join(rel);
    let canonical_joined = match std::fs::canonicalize(&joined) {
        Ok(p) => p,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return ProbeOutcome::NotFound;
            }
            // Walk up to the nearest existing ancestor and ensure it stays inside `canonical_root`
            // so a symlinked parent can never redirect `create_dir_all` outside the worker root.
            let mut ancestor = joined.as_path();
            while !ancestor.exists() {
                let Some(parent) = ancestor.parent() else {
                    return ProbeOutcome::OutsideRoot;
                };
                ancestor = parent;
            }
            let canonical_ancestor = match std::fs::canonicalize(ancestor) {
                Ok(p) => p,
                Err(err) => {
                    return ProbeOutcome::Error {
                        msg: err.to_string(),
                    };
                }
            };
            if !canonical_ancestor.starts_with(&canonical_root) {
                return ProbeOutcome::OutsideRoot;
            }
            if let Err(err) = std::fs::create_dir_all(&joined) {
                return ProbeOutcome::Error {
                    msg: err.to_string(),
                };
            }
            match std::fs::canonicalize(&joined) {
                Ok(p) => p,
                Err(err) => {
                    return ProbeOutcome::Error {
                        msg: err.to_string(),
                    };
                }
            }
        }
        Err(err) => {
            return ProbeOutcome::Error {
                msg: err.to_string(),
            };
        }
    };
    if !canonical_joined.starts_with(&canonical_root) {
        return ProbeOutcome::OutsideRoot;
    }
    ProbeOutcome::Ok {
        is_dir: canonical_joined.is_dir(),
    }
}

/// Resolves a project directory strictly inside the worker root.
#[cfg(feature = "acp")]
pub(super) fn resolve_subdir(guard: &WorkspaceGuard, rel: &str) -> anyhow::Result<PathBuf> {
    let path = Path::new(rel);
    if rel.trim().is_empty()
        || !path.components().all(|c| {
            matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
    {
        return Err(anyhow!(
            "subdir must be a relative path without `..`: `{rel}`"
        ));
    }
    let resolved = guard.resolve_existing(rel)?;
    // The worker guard may allow outside paths; a project never does.
    if !resolved.starts_with(guard.root()) {
        return Err(anyhow!("subdir escapes the worker root: `{rel}`"));
    }
    if !resolved.is_dir() {
        return Err(anyhow!("subdir is not a directory: `{rel}`"));
    }
    Ok(resolved)
}

/// Drops every grant held by a task's set, whatever created it.
pub(super) fn revoke_all_grants(scope: &ScopeSet) {
    for grant in scope.active_grants() {
        scope.end_task(&grant.task_id);
    }
}

/// Grants created by a lease are tagged so one lease can be revoked on its own.
fn lease_tag(lease_id: &str) -> String {
    format!("lease:{lease_id}")
}

pub(super) fn audit_log_path(cfg: &WorkerConfig) -> PathBuf {
    cfg.audit_log_file.clone().unwrap_or_else(|| {
        cfg.identity_file
            .clone()
            .unwrap_or_else(default_worker_identity_path)
            .parent()
            .map_or_else(PathBuf::new, Path::to_path_buf)
            .join("worker-audit.jsonl")
    })
}

/// Worker secrets and policy material that nothing remote may reach.
pub(super) fn protected_paths(cfg: &WorkerConfig) -> Vec<PathBuf> {
    [
        cfg.policy_file.clone(),
        cfg.policy_keys_dir.clone(),
        Some(audit_log_path(cfg)),
        Some(
            cfg.identity_file
                .clone()
                .unwrap_or_else(default_worker_identity_path),
        ),
        cfg.activation_token_file.clone(),
        cfg.managed_config_file.clone(),
    ]
    .into_iter()
    .flatten()
    .map(|p| {
        std::path::absolute(&p)
            .ok()
            .and_then(|abs| canonical_policy_path(&abs).ok())
            .unwrap_or(p)
    })
    .collect()
}

/// Deny rules win: checks the path, its ancestors and everything below it.
fn hits_deny(policy: &WorkerPolicy, path: &Path) -> bool {
    if policy.paths.deny.is_empty() {
        return false;
    }
    if path.ancestors().any(|p| policy.path_denied(p)) {
        return true;
    }
    let mut stack = vec![path.to_path_buf()];
    let mut seen = 0usize;
    while let Some(next) = stack.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&next) else {
            return true;
        };
        if !meta.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&next) else {
            return true;
        };
        for entry in entries {
            seen += 1;
            let Ok(entry) = entry else { return true };
            let child = entry.path();
            // A tree too large to inspect is refused.
            if seen > DENY_SCAN_MAX_ENTRIES || policy.path_denied(&child) {
                return true;
            }
            stack.push(child);
        }
    }
    false
}

impl WorkerRuntime {
    /// The policy audit chain, or the one opened for `--max-project-escape` without a policy.
    fn scope_audit_chain(&self) -> Option<&AuditChain> {
        match self.host.as_deref() {
            Some(host) => Some(&host.audit),
            None => self.scope_audit.as_ref(),
        }
    }

    pub(super) fn append_scope_audit(
        &self,
        event: &str,
        lease: Option<&TaskLease>,
        detail: Value,
    ) -> Result<(), String> {
        let chain = self
            .scope_audit_chain()
            .ok_or("no local audit log is available")?;
        chain.append(event, lease, detail).map(drop).map_err(|err| {
            wlog!(self, error: "audit log write failed: {err:#}");
            "the local audit log cannot be written".to_string()
        })
    }

    fn overlaps_protected(&self, path: &Path) -> bool {
        self.protected
            .iter()
            .any(|p| path.starts_with(p) || p.starts_with(path))
    }

    pub(super) fn check_l2_grant(
        &self,
        task_id: &str,
        spec: &ScopeGrantSpec,
    ) -> Result<PathBuf, String> {
        if spec.task_id != task_id {
            return Err("grant task_id does not match the task".into());
        }
        // `parent` skips the root-covering check and `lease` needs a signature.
        if !matches!(spec.origin, GrantOrigin::Project | GrantOrigin::Human) {
            return Err("grant origin must be `project` or `human`".into());
        }
        if !self.cfg.max_project_escape.allows(spec.access) {
            return Err("access exceeds this worker's --max-project-escape".into());
        }
        let path = PathBuf::from(&spec.path);
        if !path.is_absolute()
            || !std::fs::canonicalize(&path).is_ok_and(|c| c.as_os_str() == path.as_os_str())
        {
            return Err("path must be absolute, canonical and existing".into());
        }
        let root = self.guard.root();
        if !path.starts_with(root) || path == root {
            return Err("path must be strictly inside the worker root".into());
        }
        if self.overlaps_protected(&path) {
            return Err("path overlaps a protected worker file".into());
        }
        if self
            .host
            .as_deref()
            .is_some_and(|host| hits_deny(&host.policy(), &path))
        {
            return Err("path is denied by the local policy".into());
        }
        Ok(path)
    }

    /// Validates, audits and applies one L2 grant to a task's live scope.
    pub(super) fn admit_l2_grant(
        &self,
        task_id: &str,
        spec: &ScopeGrantSpec,
        scope: &ScopeSet,
    ) -> Result<(), String> {
        let detail = json!({
            "task_id": task_id,
            "grant_id": spec.grant_id,
            "path": spec.path,
            "access": spec.access,
            "origin": spec.origin,
        });
        let result = self.check_l2_grant(task_id, spec).and_then(|_| {
            let grant = spec.to_grant(Instant::now()).map_err(|e| e.to_string())?;
            // Audited first: a grant that cannot be logged is never applied.
            self.append_scope_audit("scope_granted", None, detail.clone())?;
            scope.insert(grant).map_err(|e| format!("{e:#}"))
        });
        if let Err(reason) = &result {
            let mut denied = detail;
            denied["reason"] = json!(reason);
            let _ = self.append_scope_audit("scope_denied", None, denied);
            wlog!(self, warn: "scope grant refused task={task_id}: {reason}");
        }
        result
    }

    /// Server -> worker `worker/probe_subdir`.
    pub(super) async fn handle_probe_subdir(&self, req: IncomingRequest) {
        let params: ProbeSubdirParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let root = self.guard.root().to_path_buf();
        let req_id = params.req_id;
        let subdir = params.subdir;
        let create = params.create;
        let outcome =
            match tokio::task::spawn_blocking(move || probe_subdir_sync(&root, &subdir, create))
                .await
            {
                Ok(outcome) => outcome,
                Err(err) => ProbeOutcome::Error {
                    msg: format!("probe_subdir task failed: {err}"),
                },
            };
        let result = ProbeSubdirResult { req_id, outcome };
        match serde_json::to_value(result) {
            Ok(val) => {
                let _ = req.responder.ok(val).await;
            }
            Err(err) => {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("failed to serialize probe_subdir result: {err}"),
                    )
                    .await;
            }
        }
    }

    /// Server -> worker `scope/grant`.
    pub(super) async fn handle_scope_grant(&self, req: IncomingRequest) {
        let result = match serde_json::from_value::<ScopeGrantRpcParams>(req.params) {
            Err(err) => Err((ERR_INVALID_PARAMS, format!("invalid params: {err}"))),
            Ok(params) => {
                // Held while applying so the task cannot end in between.
                let tasks = self.active_tasks.lock().await;
                match tasks
                    .get(&params.task_id)
                    .filter(|e| !*e.cancel_tx.borrow())
                {
                    None => Err((
                        ERR_INVALID_PARAMS,
                        format!("task `{}` is not active", params.task_id),
                    )),
                    Some(entry) => self
                        .admit_l2_grant(&params.task_id, &params.grant, &entry.scope)
                        .map(|()| json!({ "grant_id": params.grant.grant_id }))
                        .map_err(|e| (ERR_DENIED, format!("scope grant refused: {e}"))),
                }
            }
        };
        let _ = match result {
            Ok(value) => req.responder.ok(value).await,
            Err((code, msg)) => req.responder.err(code, msg).await,
        };
    }

    /// Checks an L3 lease (outside the worker root) against the local policy. Returns the path
    /// and access to grant. The signature is checked again by the lease store.
    pub(super) fn check_scope_lease(
        &self,
        policy: &WorkerPolicy,
        lease: &TaskLease,
    ) -> anyhow::Result<(PathBuf, ScopeAccess)> {
        if !policy.allow_scope_leases {
            return Err(anyhow!("allow_scope_leases is false in the local policy"));
        }
        if !policy.allows_capability(&lease.capability) {
            return Err(anyhow!("capability exceeds the local policy"));
        }
        if !policy.lease_keys.iter().any(|k| lease.verify(k)) {
            return Err(anyhow!("scoped leases need a trusted lease signature"));
        }
        let access = match lease.capability.as_str() {
            CAP_FILES_READ => ScopeAccess::Read,
            CAP_FILES_WRITE | CAP_SHELL => ScopeAccess::Write,
            other => return Err(anyhow!("capability `{other}` cannot carry a path scope")),
        };
        let scope = lease.scope.as_deref().context("lease has no scope")?;
        let path = canonical_policy_path(Path::new(scope))?;
        if path.as_os_str() != Path::new(scope).as_os_str() {
            return Err(anyhow!("lease scope is not canonical"));
        }
        let root = self.guard.root();
        if path.starts_with(root) || root.starts_with(&path) {
            return Err(anyhow!("lease scope must be disjoint from the worker root"));
        }
        if self.overlaps_protected(&path) {
            return Err(anyhow!("lease scope overlaps a protected worker file"));
        }
        let allowed = policy.allows_path(&path, PathAccess::Read)
            && (access == ScopeAccess::Read || policy.allows_path(&path, PathAccess::Write));
        if !allowed || hits_deny(policy, &path) {
            return Err(anyhow!("lease scope is not allowed by [paths]"));
        }
        Ok((path, access))
    }

    /// Applies a stored L3 lease to the task's scope.
    pub(super) fn apply_scope_lease(
        &self,
        scope: &ScopeSet,
        lease: &TaskLease,
        path: PathBuf,
        access: ScopeAccess,
        deadline: Instant,
    ) -> anyhow::Result<()> {
        let tag = lease_tag(&lease.lease_id);
        self.append_scope_audit(
            "scope_granted",
            Some(lease),
            json!({ "path": path.to_string_lossy(), "access": access, "origin": "lease" }),
        )
        .map_err(|e| anyhow!(e))?;
        scope.insert(ScopeGrant {
            grant_id: tag.clone(),
            path,
            access,
            origin: GrantOrigin::Lease,
            task_id: tag,
            expires_at: deadline,
            max_uses: lease.max_uses,
            uses: 0,
        })
    }

    pub(super) fn audit_scope_lease_denied(&self, lease: &TaskLease, reason: &str) {
        let _ = self.append_scope_audit(
            "scope_denied",
            Some(lease),
            json!({ "path": lease.scope, "reason": reason }),
        );
    }

    /// Removes the grants of ended or revoked leases from their running tasks.
    pub(super) async fn revoke_lease_scopes(&self, leases: &[TaskLease]) {
        let tasks = self.active_tasks.lock().await;
        for lease in leases.iter().filter(|l| l.scope.is_some()) {
            if let Some(entry) = tasks.get(&lease.task_id) {
                entry.scope.end_task(&lease_tag(&lease.lease_id));
                // Also the copies an escalation made of this lease's access.
                let path = lease.scope.as_deref().map(Path::new);
                for grant in entry.scope.active_grants() {
                    if grant.origin == GrantOrigin::Lease
                        && path.is_some_and(|p| grant.path.starts_with(p))
                    {
                        entry.scope.end_task(&grant.task_id);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "acp")]
    use super::*;

    #[cfg(feature = "acp")]
    #[test]
    fn task_permission_never_fails_open() {
        use PermissionMode::{Ask, AutoAll, AutoRead, Plan};
        assert_eq!(task_permission(None, Ask, true, true), Ask);
        assert_eq!(task_permission(Some(AutoAll), Ask, false, true), Ask);
        assert_eq!(task_permission(Some(AutoAll), Ask, true, false), Ask);
        assert_eq!(task_permission(Some(AutoAll), Ask, true, true), AutoAll);
        assert_eq!(
            task_permission(Some(AutoAll), AutoAll, false, true),
            AutoAll
        );
        assert_eq!(task_permission(Some(Plan), AutoRead, false, false), Plan);
        assert_eq!(task_permission(Some(Ask), AutoRead, true, true), AutoRead);
        assert_eq!(task_permission(Some(AutoRead), Plan, true, true), Plan);
        assert_eq!(task_permission(Some(AutoRead), Ask, false, false), AutoRead);
    }

    #[cfg(feature = "acp")]
    #[test]
    fn subdir_must_stay_inside_the_root() {
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        std::fs::create_dir_all(ws.join("proj")).unwrap();
        std::fs::write(ws.join("file"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.path(), ws.join("out")).unwrap();
        let guard = WorkspaceGuard::new(ws.clone(), true).unwrap();
        assert!(resolve_subdir(&guard, "proj").is_ok());
        for bad in ["", "..", "proj/..", "/tmp", "file", "missing", "out"] {
            assert!(resolve_subdir(&guard, bad).is_err(), "{bad}");
        }
    }

    #[cfg(feature = "acp")]
    #[test]
    fn task_allow_outside_requires_both_flags_for_subdir() {
        assert!(!task_allow_outside(true, false, false));
        assert!(!task_allow_outside(true, true, false));
        assert!(!task_allow_outside(true, false, true));
        assert!(task_allow_outside(true, true, true));

        assert!(!task_allow_outside(false, false, false));
        assert!(!task_allow_outside(false, true, false));
        assert!(task_allow_outside(false, false, true));
        assert!(task_allow_outside(false, true, true));
    }
}
