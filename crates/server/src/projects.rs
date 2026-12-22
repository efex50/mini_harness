//! `ProjectRegistry` (orchestrator plan §4): which directory of which worker a Middle Manager
//! owns, and the human-authored permission and escape policy that apply to it.
//!
//! Only humans write these: the admin HTTP API (admin + fresh step-up) for `permission` and
//! `escape`, and the Telegram admin `/mode` command for `permission`. No model facing code path
//! constructs either from model arguments.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use harness_core::net_policy::{GitPolicy, NetPolicy, PodmanLimits, PodmanPolicy};
use harness_core::permission::PermissionMode;
use harness_core::sync::lock_or_recover;
use harness_core::tools::ScopeAccess;
use serde::{Deserialize, Serialize};

use crate::fleet::store_util::{self, now_unix};
use crate::project_naming::project_id_from_path;

pub type ProjectError = (u16, String);

const MAX_PROJECTS: usize = 256;
const MAX_GRANTS: usize = 32;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagerSpec {
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub max_subagents: Option<u32>,
    /// Per-turn/handoff timeout in seconds for this project's Middle Manager (`Some(0)` = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPermission {
    pub mode: PermissionMode,
    /// Unix seconds after which `auto-all` falls back to `ask`.
    #[serde(default)]
    pub unattended_until: Option<u64>,
}

impl Default for ProjectPermission {
    fn default() -> Self {
        Self {
            mode: PermissionMode::Ask,
            unattended_until: None,
        }
    }
}

impl ProjectPermission {
    pub fn effective(&self, now: u64) -> PermissionMode {
        match self.mode {
            PermissionMode::AutoAll if self.unattended_until.is_some_and(|t| t <= now) => {
                PermissionMode::Ask
            }
            mode => mode,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscapeMode {
    Deny,
    #[default]
    Ask,
    Preapproved,
}

/// A human-authored L2 pre-grant; `path` is relative to the worker root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreapprovedGrant {
    pub path: String,
    pub access: ScopeAccess,
    pub ttl_secs: u64,
}

/// The network, Podman, host-git, and `allow_outside_workspace` fields change only through
/// [`ProjectRegistry::set_net_policy`], [`ProjectRegistry::set_podman_policy`],
/// [`ProjectRegistry::set_git_policy`], [`ProjectRegistry::set_podman_limits`], and
/// [`ProjectRegistry::set_allow_outside_workspace`]; `create` and `update` never take them from
/// a spec.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EscapePolicy {
    #[serde(default)]
    pub mode: EscapeMode,
    #[serde(default)]
    pub grants: Vec<PreapprovedGrant>,
    #[serde(default)]
    pub net_policy: NetPolicy,
    #[serde(default)]
    pub podman_policy: PodmanPolicy,
    #[serde(default)]
    pub git_policy: GitPolicy,
    #[serde(default)]
    pub podman_limits: PodmanLimits,
    /// Human-authored flag permitting this project's tasks to access paths outside the project workspace
    /// (still bounded by the worker's `--allow-outside-workspace` flag and `<data>/accounts` hard-deny).
    #[serde(default)]
    pub allow_outside_workspace: bool,
}

impl EscapePolicy {
    /// The pre-grant covering `path` (canonical, absolute on the worker), if any.
    pub fn preapproved(
        &self,
        worker_root: &Path,
        path: &Path,
        access: ScopeAccess,
    ) -> Option<&PreapprovedGrant> {
        if self.mode != EscapeMode::Preapproved {
            return None;
        }
        self.grants.iter().find(|g| {
            (g.access == ScopeAccess::Write || access == ScopeAccess::Read)
                && path.starts_with(worker_root.join(&g.path))
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectStatus {
    #[default]
    Active,
    Paused,
    Archived,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub worker_id: String,
    pub subdir: String,
    #[serde(default)]
    pub manager: ManagerSpec,
    #[serde(default)]
    pub manager_session_id: Option<String>,
    #[serde(default)]
    pub permission: ProjectPermission,
    #[serde(default)]
    pub escape: EscapePolicy,
    #[serde(default)]
    pub workflow_default: Option<String>,
    pub created_by: String,
    pub created_at: u64,
    #[serde(default)]
    pub status: ProjectStatus,
    /// Tasks may reach only the project directory on the worker (personal workspaces). Set at
    /// creation or by `update`, never cleared. Git, Podman, scope grants and outside access
    /// stay off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confined: bool,
}

/// Operator-supplied fields of a project.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectSpec {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub worker_id: String,
    pub subdir: String,
    #[serde(default)]
    pub manager: ManagerSpec,
    #[serde(default)]
    pub permission: ProjectPermission,
    #[serde(default)]
    pub escape: EscapePolicy,
    #[serde(default)]
    pub workflow_default: Option<String>,
    #[serde(default)]
    pub status: ProjectStatus,
    /// See [`Project::confined`]; requires an explicit `manager.backend`.
    #[serde(default)]
    pub confined: bool,
}

impl ProjectSpec {
    /// A confined project (such as a personal workspace) run by `backend`.
    pub fn confined(id: &str, name: &str, worker_id: &str, subdir: &str, backend: &str) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            worker_id: worker_id.to_string(),
            subdir: subdir.to_string(),
            manager: ManagerSpec {
                backend: Some(backend.to_string()),
                ..ManagerSpec::default()
            },
            confined: true,
            ..Self::default()
        }
    }
}

/// Refuses widening a confined project.
fn refuse_confined(project: Option<Project>, what: &str) -> Result<(), ProjectError> {
    match project {
        Some(p) if p.confined => Err((
            409,
            format!("project `{}` is confined: {what} cannot be enabled", p.id),
        )),
        _ => Ok(()),
    }
}

pub fn valid_project_id(id: &str) -> bool {
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    (1..=48).contains(&id.len())
        && id.bytes().next().is_some_and(alnum)
        && id.bytes().all(|b| alnum(b) || b == b'-' || b == b'_')
}

/// A relative path made of plain components only (no `..`, no root).
pub fn valid_relative_path(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 512
        && !raw.contains('\\')
        && !raw.chars().any(char::is_control)
        && Path::new(raw)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

fn validate(spec: &ProjectSpec) -> Result<(), ProjectError> {
    let bad = |msg: &str| Err((400, msg.to_string()));
    if !valid_project_id(&spec.id) {
        return bad("id must match [a-z0-9][a-z0-9_-]{0,47}");
    }
    if spec.name.trim().is_empty() || spec.name.len() > 128 {
        return bad("name must be 1..=128 bytes");
    }
    if spec.worker_id.trim().is_empty() || spec.worker_id.len() > 128 {
        return bad("worker_id must be 1..=128 bytes");
    }
    if !valid_relative_path(&spec.subdir) {
        return bad("subdir must be a relative path without `..`");
    }
    if spec.confined
        && spec
            .manager
            .backend
            .as_deref()
            .is_none_or(|b| b.trim().is_empty())
    {
        return bad("a confined project needs an explicit manager.backend");
    }
    if spec.escape.grants.len() > MAX_GRANTS {
        return bad("too many escape grants");
    }
    for grant in &spec.escape.grants {
        if !valid_relative_path(&grant.path) || !(1..=3600).contains(&grant.ttl_secs) {
            return bad("escape grants need a relative path and ttl_secs 1..=3600");
        }
    }
    if spec
        .workflow_default
        .as_deref()
        .is_some_and(|w| !matches!(w, "direct" | "design_loop"))
    {
        return bad("workflow_default must be `direct` or `design_loop`");
    }
    Ok(())
}

/// Ephemeral in-memory YOLO override for a project; never serialized to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YoloOverride {
    pub expires_at: u64,
    pub approved_by: String,
}

const YOLO_MIN_TTL_SECS: u64 = 60;
const YOLO_MAX_TTL_SECS: u64 = 14_400;

pub struct ProjectRegistry {
    path: Option<PathBuf>,
    db: Option<Arc<crate::db::ServerDb>>,
    projects: Mutex<BTreeMap<String, Project>>,
    yolo_overrides: Mutex<BTreeMap<String, YoloOverride>>,
}

impl ProjectRegistry {
    /// Loads `path` (`<data>/projects.json`); `None` keeps everything in memory.
    /// Automatically attaches to an adjacent `mini_harness.db` if already initialized.
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        if let Some(p) = path.as_deref()
            && let Some(db) = crate::db::ServerDb::existing_for_store_path(p)?
        {
            return Self::open_with_db(path, db);
        }
        let projects = store_util::load(path.as_deref())?;
        Ok(Self {
            path,
            db: None,
            projects: Mutex::new(projects),
            yolo_overrides: Mutex::new(BTreeMap::new()),
        })
    }

    /// Opens a `ProjectRegistry` backed by `db`.
    pub fn open_with_db(
        path: Option<PathBuf>,
        db: Arc<crate::db::ServerDb>,
    ) -> anyhow::Result<Self> {
        let projects = db.load_projects()?;
        Ok(Self {
            path,
            db: Some(db),
            projects: Mutex::new(projects),
            yolo_overrides: Mutex::new(BTreeMap::new()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Project>> {
        lock_or_recover(&self.projects, "projects")
    }

    /// Persists `project` first; memory only changes when the write succeeded.
    fn commit_upsert(
        &self,
        current: &mut BTreeMap<String, Project>,
        project: &Project,
        next: BTreeMap<String, Project>,
    ) -> Result<(), ProjectError> {
        if let Some(ref db) = self.db {
            db.upsert_project(project)
                .map_err(|e| (500, format!("failed to persist project: {e:#}")))?;
        } else {
            store_util::save(self.path.as_deref(), &next)
                .map_err(|e| (500, format!("failed to persist projects: {e:#}")))?;
        }
        *current = next;
        Ok(())
    }

    /// Persists deletion of `id` first; memory only changes when the write succeeded.
    fn commit_delete(
        &self,
        current: &mut BTreeMap<String, Project>,
        id: &str,
        next: BTreeMap<String, Project>,
    ) -> Result<(), ProjectError> {
        if let Some(ref db) = self.db {
            db.delete_project(id)
                .map_err(|e| (500, format!("failed to delete project: {e:#}")))?;
        } else {
            store_util::save(self.path.as_deref(), &next)
                .map_err(|e| (500, format!("failed to persist projects: {e:#}")))?;
        }
        *current = next;
        Ok(())
    }

    pub fn list(&self) -> Vec<Project> {
        self.lock().values().cloned().collect()
    }

    pub fn get(&self, id: &str) -> Option<Project> {
        self.lock().get(id).cloned()
    }

    pub fn validate_spec(spec: &ProjectSpec) -> Result<(), ProjectError> {
        validate(spec)
    }

    /// An empty `spec.id` is derived from the basename of `spec.subdir`.
    pub fn create(&self, mut spec: ProjectSpec, created_by: &str) -> Result<Project, ProjectError> {
        if spec.id.is_empty() {
            spec.id = project_id_from_path(&spec.subdir)?;
        }
        validate(&spec)?;
        let mut projects = self.lock();
        if projects.contains_key(&spec.id) {
            return Err((409, format!("project `{}` already exists", spec.id)));
        }
        if projects.len() >= MAX_PROJECTS {
            return Err((409, "project limit reached".into()));
        }
        let project = Project {
            id: spec.id,
            name: spec.name,
            worker_id: spec.worker_id,
            subdir: spec.subdir,
            manager: spec.manager,
            manager_session_id: None,
            permission: spec.permission,
            escape: if spec.confined {
                EscapePolicy {
                    mode: EscapeMode::Deny,
                    ..EscapePolicy::default()
                }
            } else {
                EscapePolicy {
                    mode: spec.escape.mode,
                    grants: spec.escape.grants,
                    ..EscapePolicy::default()
                }
            },
            workflow_default: spec.workflow_default,
            created_by: created_by.to_string(),
            created_at: now_unix(),
            status: spec.status,
            confined: spec.confined,
        };
        let mut next = projects.clone();
        next.insert(project.id.clone(), project.clone());
        self.commit_upsert(&mut projects, &project, next)?;
        Ok(project)
    }

    pub fn update(&self, id: &str, mut spec: ProjectSpec) -> Result<Project, ProjectError> {
        if spec.id.is_empty() {
            spec.id = id.to_string();
        }
        if spec.id != id {
            return Err((400, "project id cannot be changed".into()));
        }
        // One-way: an update that omits the flag must not loosen the project.
        spec.confined |= self.get(id).is_some_and(|p| p.confined);
        validate(&spec)?;
        self.modify(id, |p| {
            // A manager session belongs to one directory of one worker.
            if p.worker_id != spec.worker_id || p.subdir != spec.subdir {
                p.manager_session_id = None;
            }
            p.name = spec.name;
            p.worker_id = spec.worker_id;
            p.subdir = spec.subdir;
            p.manager = spec.manager;
            p.permission = spec.permission;
            p.confined |= spec.confined;
            if p.confined {
                p.escape = EscapePolicy {
                    mode: EscapeMode::Deny,
                    net_policy: p.escape.net_policy,
                    ..EscapePolicy::default()
                };
            } else {
                p.escape.mode = spec.escape.mode;
                p.escape.grants = spec.escape.grants;
            }
            p.workflow_default = spec.workflow_default;
            p.status = spec.status;
        })
    }

    pub fn set_status(&self, id: &str, status: ProjectStatus) -> Result<Project, ProjectError> {
        self.modify(id, |p| p.status = status)
    }

    /// Human-initiated only; never call this with model arguments.
    pub fn set_permission(
        &self,
        id: &str,
        permission: ProjectPermission,
    ) -> Result<Project, ProjectError> {
        self.modify(id, |p| p.permission = permission)
    }

    /// Human-initiated only; never call this with model arguments. Returns the previous value.
    pub fn set_net_policy(
        &self,
        id: &str,
        policy: NetPolicy,
    ) -> Result<(Project, NetPolicy), ProjectError> {
        let mut previous = NetPolicy::default();
        let project = self.modify(id, |p| {
            previous = std::mem::replace(&mut p.escape.net_policy, policy);
        })?;
        Ok((project, previous))
    }

    /// Human-initiated only; never call this with model arguments. Returns the previous value.
    pub fn set_podman_policy(
        &self,
        id: &str,
        policy: PodmanPolicy,
    ) -> Result<(Project, PodmanPolicy), ProjectError> {
        if policy != PodmanPolicy::Off {
            refuse_confined(self.get(id), "podman")?;
        }
        let mut previous = PodmanPolicy::default();
        let project = self.modify(id, |p| {
            previous = std::mem::replace(&mut p.escape.podman_policy, policy);
        })?;
        Ok((project, previous))
    }

    /// Human-initiated only; never call this with model arguments. Returns the previous value.
    pub fn set_git_policy(
        &self,
        id: &str,
        policy: GitPolicy,
    ) -> Result<(Project, GitPolicy), ProjectError> {
        if policy != GitPolicy::Off {
            refuse_confined(self.get(id), "host git")?;
        }
        let mut previous = GitPolicy::default();
        let project = self.modify(id, |p| {
            previous = std::mem::replace(&mut p.escape.git_policy, policy);
        })?;
        Ok((project, previous))
    }

    /// Human-initiated only; the limits are clamped to the server-side bounds.
    pub fn set_podman_limits(
        &self,
        id: &str,
        limits: &PodmanLimits,
    ) -> Result<Project, ProjectError> {
        let limits = limits.clamped();
        self.modify(id, |p| p.escape.podman_limits = limits)
    }

    /// Human-initiated only; never call this with model arguments. Returns the previous value.
    pub fn set_allow_outside_workspace(
        &self,
        id: &str,
        allow: bool,
    ) -> Result<(Project, bool), ProjectError> {
        if allow {
            refuse_confined(self.get(id), "access outside the workspace")?;
        }
        let mut previous = false;
        let project = self.modify(id, |p| {
            previous = std::mem::replace(&mut p.escape.allow_outside_workspace, allow);
        })?;
        Ok((project, previous))
    }

    /// Changes only the manager's model and reasoning. Human-initiated only.
    pub fn set_manager_model(
        &self,
        id: &str,
        model: Option<String>,
        reasoning: Option<String>,
    ) -> Result<Project, ProjectError> {
        self.modify(id, |p| {
            p.manager.model = model;
            p.manager.reasoning = reasoning;
        })
    }

    pub fn set_manager_session(&self, id: &str, session_id: &str) -> Result<(), ProjectError> {
        self.modify(id, |p| p.manager_session_id = Some(session_id.to_string()))
            .map(drop)
    }

    pub fn clear_manager_session(&self, id: &str) -> Result<(), ProjectError> {
        self.modify(id, |p| p.manager_session_id = None).map(drop)
    }

    /// Sets or clears a project's Middle Manager timeout in seconds (`Some(0)` = unlimited,
    /// `None` = fall back to server default). Returns the updated project and previous value.
    pub fn set_manager_timeout(
        &self,
        id: &str,
        timeout_secs: Option<u64>,
    ) -> Result<(Project, Option<u64>), ProjectError> {
        let mut previous = None;
        let project = self.modify(id, |p| {
            previous = std::mem::replace(&mut p.manager.timeout_secs, timeout_secs);
        })?;
        Ok((project, previous))
    }

    fn modify(&self, id: &str, change: impl FnOnce(&mut Project)) -> Result<Project, ProjectError> {
        let mut projects = self.lock();
        let mut next = projects.clone();
        let project = next
            .get_mut(id)
            .ok_or_else(|| (404, format!("unknown project `{id}`")))?;
        change(project);
        let out = project.clone();
        self.commit_upsert(&mut projects, &out, next)?;
        Ok(out)
    }

    /// Enables an in-memory-only YOLO override
    /// (`AutoAll` + `NetPolicy::On` + `PodmanPolicy::On` + `GitPolicy::On`)
    /// for `ttl_secs` (`60..=14400`), returning `expires_at`.
    pub fn enable_yolo(
        &self,
        id: &str,
        ttl_secs: u64,
        approved_by: &str,
        now: u64,
    ) -> Result<u64, ProjectError> {
        if !(YOLO_MIN_TTL_SECS..=YOLO_MAX_TTL_SECS).contains(&ttl_secs) {
            return Err((
                400,
                format!("ttl_secs must be in {YOLO_MIN_TTL_SECS}..={YOLO_MAX_TTL_SECS}"),
            ));
        }
        if !self.lock().contains_key(id) {
            return Err((404, format!("unknown project `{id}`")));
        }
        let expires_at = now.saturating_add(ttl_secs);
        lock_or_recover(&self.yolo_overrides, "yolo_overrides").insert(
            id.to_string(),
            YoloOverride {
                expires_at,
                approved_by: approved_by.to_string(),
            },
        );
        Ok(expires_at)
    }

    /// Disables an active in-memory YOLO override for `id`, returning whether one was active.
    pub fn disable_yolo(&self, id: &str) -> Result<bool, ProjectError> {
        if !self.lock().contains_key(id) {
            return Err((404, format!("unknown project `{id}`")));
        }
        Ok(lock_or_recover(&self.yolo_overrides, "yolo_overrides")
            .remove(id)
            .is_some())
    }

    /// Returns the active YOLO expiration timestamp if not yet expired (`> now`), pruning stale entries.
    pub fn yolo_expires_at(&self, id: &str, now: u64) -> Option<u64> {
        let mut overrides = lock_or_recover(&self.yolo_overrides, "yolo_overrides");
        match overrides.get(id).map(|ov| ov.expires_at) {
            Some(expires_at) if expires_at <= now => {
                overrides.remove(id);
                None
            }
            other => other,
        }
    }

    /// Resolves effective task policies for `id` at `now`, applying active YOLO overrides if present.
    pub fn effective_task_policies(
        &self,
        id: &str,
        now: u64,
    ) -> Option<(
        PermissionMode,
        NetPolicy,
        PodmanPolicy,
        GitPolicy,
        PodmanLimits,
    )> {
        let project = self.lock().get(id).cloned()?;
        if self.yolo_expires_at(id, now).is_some() {
            let (podman, git) = if project.confined {
                (PodmanPolicy::Off, GitPolicy::Off)
            } else {
                (PodmanPolicy::On, GitPolicy::On)
            };
            Some((
                PermissionMode::AutoAll,
                NetPolicy::On,
                podman,
                git,
                project.escape.podman_limits.clamped(),
            ))
        } else {
            Some((
                project.permission.effective(now),
                project.escape.net_policy,
                project.escape.podman_policy,
                project.escape.git_policy,
                project.escape.podman_limits.clamped(),
            ))
        }
    }

    /// Returns whether project `id` has `escape.allow_outside_workspace` enabled (defaults to `false`).
    pub fn effective_allow_outside_workspace(&self, id: &str) -> bool {
        self.lock()
            .get(id)
            .is_some_and(|p| !p.confined && p.escape.allow_outside_workspace)
    }

    pub fn delete(&self, id: &str) -> Result<(), ProjectError> {
        let mut projects = self.lock();
        let mut next = projects.clone();
        next.remove(id)
            .ok_or_else(|| (404, format!("unknown project `{id}`")))?;
        self.commit_delete(&mut projects, id, next)?;
        drop(projects);
        lock_or_recover(&self.yolo_overrides, "yolo_overrides").remove(id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ProjectSpec {
        ProjectSpec {
            id: "proj-a".into(),
            name: "A".into(),
            worker_id: "w-1".into(),
            subdir: "projA".into(),
            ..ProjectSpec::default()
        }
    }

    #[test]
    fn set_manager_model_persists_and_changes_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("projects.json");
        let reg = ProjectRegistry::open(Some(path.clone())).unwrap();
        let mut confined = ProjectSpec::confined("u1", "U", "w-1", "users/1", "claude");
        confined.permission.mode = PermissionMode::AutoAll;
        reg.create(confined, "me").unwrap();
        reg.set_net_policy("u1", NetPolicy::On).unwrap();
        reg.set_manager_session("u1", "sess").unwrap();
        let before = reg.get("u1").unwrap();

        for (model, reasoning) in [(Some("opus"), Some("high")), (None, None)] {
            let model = model.map(String::from);
            let reasoning = reasoning.map(String::from);
            reg.set_manager_model("u1", model.clone(), reasoning.clone())
                .unwrap();
            let mut expected = before.clone();
            expected.manager.model = model;
            expected.manager.reasoning = reasoning;
            let reloaded = ProjectRegistry::open(Some(path.clone())).unwrap();
            assert_eq!(reloaded.get("u1").unwrap(), expected);
        }
    }

    #[test]
    fn validates_persists_and_expires_auto_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("projects.json");
        let reg = ProjectRegistry::open(Some(path.clone())).unwrap();
        for bad in ["../x", "/abs", "", "a/../b", "./a"] {
            let mut s = spec();
            s.subdir = bad.into();
            assert!(reg.create(s, "me").is_err(), "{bad}");
        }
        reg.create(spec(), "me").unwrap();
        reg.set_manager_session("proj-a", "sess").unwrap();
        let mut moved = spec();
        moved.subdir = "other".into();
        assert_eq!(
            reg.update("proj-a", moved).unwrap().manager_session_id,
            None
        );
        assert!(
            ProjectRegistry::open(Some(path))
                .unwrap()
                .get("proj-a")
                .is_some()
        );

        let perm = ProjectPermission {
            mode: PermissionMode::AutoAll,
            unattended_until: Some(10),
        };
        assert_eq!(perm.effective(9), PermissionMode::AutoAll);
        assert_eq!(perm.effective(10), PermissionMode::Ask);
    }

    #[test]
    fn project_id_charset_and_derivation_on_create() {
        for good in ["a", "9x", "mini_harness", "a-b_c"] {
            assert!(valid_project_id(good), "{good}");
        }
        for bad in ["", "-a", "_a", "A", "a.b", "a/b", "ç", &"a".repeat(49)] {
            assert!(!valid_project_id(bad), "{bad}");
        }

        let reg = ProjectRegistry::open(None).unwrap();
        let mut derived = spec();
        derived.id = String::new();
        derived.subdir = "projeler/mini_harness".into();
        assert_eq!(
            reg.create(derived.clone(), "me").unwrap().id,
            "mini_harness"
        );
        assert_eq!(reg.create(derived.clone(), "me").unwrap_err().0, 409);
        derived.subdir = "main".into();
        assert_eq!(reg.create(derived, "me").unwrap_err().0, 400);
    }

    #[test]
    fn set_permission_updates_and_persists_with_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("projects.json");
        let reg = ProjectRegistry::open(Some(path.clone())).unwrap();
        reg.create(spec(), "me").unwrap();
        let permission = ProjectPermission {
            mode: PermissionMode::AutoAll,
            unattended_until: Some(1_000),
        };
        reg.set_permission("proj-a", permission.clone()).unwrap();

        let reloaded = ProjectRegistry::open(Some(path))
            .unwrap()
            .get("proj-a")
            .unwrap();
        assert_eq!(reloaded.permission, permission);
        assert_eq!(reloaded.permission.effective(999), PermissionMode::AutoAll);
        assert_eq!(reloaded.permission.effective(1_001), PermissionMode::Ask);
    }

    #[test]
    fn old_project_json_defaults_network_and_podman_to_off() {
        let old = r#"{"id":"proj-a","name":"A","worker_id":"w-1","subdir":"a",
            "escape":{"mode":"ask","grants":[]},"created_by":"me","created_at":1}"#;
        let project: Project = serde_json::from_str(old).unwrap();
        assert_eq!(project.escape.net_policy, NetPolicy::Off);
        assert_eq!(project.escape.podman_policy, PodmanPolicy::Off);
        assert_eq!(project.escape.git_policy, GitPolicy::Off);
        assert_eq!(project.escape.podman_limits, PodmanLimits::default());
        assert!(!project.escape.allow_outside_workspace);
    }

    #[test]
    fn network_and_podman_change_only_through_their_setters() {
        let reg = ProjectRegistry::open(None).unwrap();
        let mut wide = spec();
        wide.escape.net_policy = NetPolicy::On;
        wide.escape.podman_policy = PodmanPolicy::On;
        wide.escape.git_policy = GitPolicy::On;
        let created = reg.create(wide.clone(), "me").unwrap();
        assert_eq!(created.escape, EscapePolicy::default());

        let (_, previous) = reg.set_net_policy("proj-a", NetPolicy::Ask).unwrap();
        assert_eq!(previous, NetPolicy::Off);
        reg.set_podman_policy("proj-a", PodmanPolicy::Ask).unwrap();
        let (_, prev_git) = reg.set_git_policy("proj-a", GitPolicy::On).unwrap();
        assert_eq!(prev_git, GitPolicy::Off);
        let limits = PodmanLimits {
            max_pids: 64,
            max_memory_mb: u32::MAX,
            ..PodmanLimits::default()
        };
        reg.set_podman_limits("proj-a", &limits).unwrap();

        let updated = reg.update("proj-a", wide).unwrap();
        assert_eq!(updated.escape.net_policy, NetPolicy::Ask);
        assert_eq!(updated.escape.podman_policy, PodmanPolicy::Ask);
        assert_eq!(updated.escape.git_policy, GitPolicy::On);
        assert_eq!(updated.escape.podman_limits, limits.clamped());
        assert!(reg.set_net_policy("nope", NetPolicy::On).is_err());
        assert!(reg.set_git_policy("nope", GitPolicy::On).is_err());
    }

    #[test]
    fn preapproved_matching_is_bounded() {
        let policy = EscapePolicy {
            mode: EscapeMode::Preapproved,
            grants: vec![PreapprovedGrant {
                path: "shared".into(),
                access: ScopeAccess::Read,
                ttl_secs: 60,
            }],
            ..EscapePolicy::default()
        };
        let root = Path::new("/srv/work");
        let hit = |p: &str, a| policy.preapproved(root, Path::new(p), a).is_some();
        assert!(hit("/srv/work/shared/x", ScopeAccess::Read));
        assert!(!hit("/srv/work/shared/x", ScopeAccess::Write));
        assert!(!hit("/srv/work/shared-not", ScopeAccess::Read));
    }

    #[test]
    fn yolo_override_is_in_memory_only_and_ttl_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("projects.json");
        let reg = ProjectRegistry::open(Some(path.clone())).unwrap();
        reg.create(spec(), "me").unwrap();

        // Unknown project & out-of-range TTLs are rejected.
        assert_eq!(
            reg.enable_yolo("missing", 60, "tg:1", 1_000).unwrap_err().0,
            404
        );
        assert_eq!(
            reg.enable_yolo("proj-a", 59, "tg:1", 1_000).unwrap_err().0,
            400
        );
        assert_eq!(
            reg.enable_yolo("proj-a", 14_401, "tg:1", 1_000)
                .unwrap_err()
                .0,
            400
        );

        // Baseline effective policies are safe defaults.
        let (perm, net, podman, git, _) = reg.effective_task_policies("proj-a", 1_000).unwrap();
        assert_eq!(perm, PermissionMode::Ask);
        assert_eq!(net, NetPolicy::Off);
        assert_eq!(podman, PodmanPolicy::Off);
        assert_eq!(git, GitPolicy::Off);

        // Enabling YOLO overrides permission, net, podman, and git until expiry.
        let exp = reg.enable_yolo("proj-a", 60, "tg:1", 1_000).unwrap();
        assert_eq!(exp, 1_060);
        assert_eq!(reg.yolo_expires_at("proj-a", 1_059), Some(1_060));
        let (perm, net, podman, git, _) = reg.effective_task_policies("proj-a", 1_059).unwrap();
        assert_eq!(perm, PermissionMode::AutoAll);
        assert_eq!(net, NetPolicy::On);
        assert_eq!(podman, PodmanPolicy::On);
        assert_eq!(git, GitPolicy::On);

        // Restarting / opening a fresh registry from disk does NOT persist YOLO.
        let reloaded = ProjectRegistry::open(Some(path)).unwrap();
        assert_eq!(reloaded.yolo_expires_at("proj-a", 1_059), None);
        let (perm, net, podman, git, _) =
            reloaded.effective_task_policies("proj-a", 1_059).unwrap();
        assert_eq!(perm, PermissionMode::Ask);
        assert_eq!(net, NetPolicy::Off);
        assert_eq!(podman, PodmanPolicy::Off);
        assert_eq!(git, GitPolicy::Off);

        // Reaching expires_at prunes the override and reverts to safe defaults.
        assert_eq!(reg.yolo_expires_at("proj-a", 1_060), None);
        let (perm, net, podman, git, _) = reg.effective_task_policies("proj-a", 1_060).unwrap();
        assert_eq!(perm, PermissionMode::Ask);
        assert_eq!(net, NetPolicy::Off);
        assert_eq!(podman, PodmanPolicy::Off);
        assert_eq!(git, GitPolicy::Off);

        // disable_yolo clears active override and validates project existence.
        reg.enable_yolo("proj-a", 14_400, "tg:1", 2_000).unwrap();
        assert_eq!(reg.disable_yolo("proj-a"), Ok(true));
        assert_eq!(reg.disable_yolo("proj-a"), Ok(false));
        assert_eq!(reg.disable_yolo("missing").unwrap_err().0, 404);
        let (perm, net, podman, git, _) = reg.effective_task_policies("proj-a", 2_001).unwrap();
        assert_eq!(perm, PermissionMode::Ask);
        assert_eq!(net, NetPolicy::Off);
        assert_eq!(podman, PodmanPolicy::Off);
        assert_eq!(git, GitPolicy::Off);
    }

    #[test]
    fn manager_timeout_secs_persists_zero_positive_and_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("projects.json");
        let reg = ProjectRegistry::open(Some(path.clone())).unwrap();
        reg.create(spec(), "me").unwrap();
        assert_eq!(reg.get("proj-a").unwrap().manager.timeout_secs, None);

        let (updated, prev) = reg.set_manager_timeout("proj-a", Some(0)).unwrap();
        assert_eq!(prev, None);
        assert_eq!(updated.manager.timeout_secs, Some(0));

        let reloaded = ProjectRegistry::open(Some(path.clone())).unwrap();
        assert_eq!(
            reloaded.get("proj-a").unwrap().manager.timeout_secs,
            Some(0)
        );

        let (updated2, prev2) = reloaded.set_manager_timeout("proj-a", Some(900)).unwrap();
        assert_eq!(prev2, Some(0));
        assert_eq!(updated2.manager.timeout_secs, Some(900));

        let (cleared, prev3) = reloaded.set_manager_timeout("proj-a", None).unwrap();
        assert_eq!(prev3, Some(900));
        assert_eq!(cleared.manager.timeout_secs, None);

        assert_eq!(
            reloaded
                .set_manager_timeout("missing", Some(0))
                .unwrap_err()
                .0,
            404
        );
    }

    #[test]
    fn allow_outside_workspace_is_human_only_persists_and_defaults_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("projects.json");
        let reg = ProjectRegistry::open(Some(path.clone())).unwrap();

        assert!(!reg.effective_allow_outside_workspace("missing"));

        let mut wide = spec();
        wide.escape.allow_outside_workspace = true;
        let created = reg.create(wide.clone(), "me").unwrap();
        assert!(!created.escape.allow_outside_workspace);
        assert!(!reg.effective_allow_outside_workspace("proj-a"));

        let updated_false = reg.update("proj-a", wide).unwrap();
        assert!(!updated_false.escape.allow_outside_workspace);
        assert!(!reg.effective_allow_outside_workspace("proj-a"));

        let (enabled, prev) = reg.set_allow_outside_workspace("proj-a", true).unwrap();
        assert!(!prev);
        assert!(enabled.escape.allow_outside_workspace);
        assert!(reg.effective_allow_outside_workspace("proj-a"));

        let reloaded = ProjectRegistry::open(Some(path)).unwrap();
        assert!(reloaded.effective_allow_outside_workspace("proj-a"));
        assert!(
            reloaded
                .get("proj-a")
                .unwrap()
                .escape
                .allow_outside_workspace
        );

        let mut narrow = spec();
        narrow.escape.allow_outside_workspace = false;
        let updated_true = reloaded.update("proj-a", narrow).unwrap();
        assert!(updated_true.escape.allow_outside_workspace);
        assert!(reloaded.effective_allow_outside_workspace("proj-a"));

        let (disabled, prev) = reloaded
            .set_allow_outside_workspace("proj-a", false)
            .unwrap();
        assert!(prev);
        assert!(!disabled.escape.allow_outside_workspace);
        assert!(!reloaded.effective_allow_outside_workspace("proj-a"));

        assert_eq!(
            reloaded
                .set_allow_outside_workspace("missing", true)
                .unwrap_err()
                .0,
            404
        );
    }

    #[test]
    fn clear_manager_session_clears_persists_and_rejects_unknown_project() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("projects.json");
        let reg = ProjectRegistry::open(Some(path.clone())).unwrap();
        reg.create(spec(), "me").unwrap();

        reg.set_manager_session("proj-a", "sess-123").unwrap();
        assert_eq!(
            reg.get("proj-a").unwrap().manager_session_id.as_deref(),
            Some("sess-123")
        );

        let r2 = ProjectRegistry::open(Some(path.clone())).unwrap();
        let p2 = r2.get("proj-a").unwrap();
        assert_eq!(p2.manager_session_id.as_deref(), Some("sess-123"));

        r2.clear_manager_session("proj-a").unwrap();
        assert_eq!(r2.get("proj-a").unwrap().manager_session_id, None);

        let r3 = ProjectRegistry::open(Some(path)).unwrap();
        assert_eq!(r3.get("proj-a").unwrap().manager_session_id, None);
        assert_eq!(r3.clear_manager_session("missing").unwrap_err().0, 404);
    }

    #[test]
    fn confined_persists_loads_old_rows_and_cannot_be_loosened() {
        let old = r#"{"id":"proj-a","name":"A","worker_id":"w-1","subdir":"a",
            "created_by":"me","created_at":1}"#;
        assert!(!serde_json::from_str::<Project>(old).unwrap().confined);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("projects.json");
        let reg = ProjectRegistry::open(Some(path.clone())).unwrap();
        let mut no_backend = spec();
        no_backend.confined = true;
        let err = reg.create(no_backend, "me").unwrap_err();
        assert!(err.1.contains("explicit manager.backend"), "{}", err.1);

        let wanted = ProjectSpec::confined("u1", "U1", "w-1", "users/1", "claude");
        assert!(reg.create(wanted.clone(), "me").unwrap().confined);
        let reg = ProjectRegistry::open(Some(path)).unwrap();
        assert!(reg.get("u1").unwrap().confined);

        for err in [
            reg.set_git_policy("u1", GitPolicy::On).unwrap_err(),
            reg.set_podman_policy("u1", PodmanPolicy::Ask).unwrap_err(),
            reg.set_allow_outside_workspace("u1", true).unwrap_err(),
        ] {
            assert_eq!(err.0, 409);
            assert!(err.1.contains("is confined"), "{}", err.1);
        }

        let mut loosen = wanted;
        loosen.confined = false;
        loosen.escape.mode = EscapeMode::Ask;
        let updated = reg.update("u1", loosen).unwrap();
        assert!(updated.confined);
        assert_eq!(updated.escape.mode, EscapeMode::Deny);

        reg.enable_yolo("u1", 60, "tg:1", 1_000).unwrap();
        let (_, net, podman, git, _) = reg.effective_task_policies("u1", 1_001).unwrap();
        assert_eq!(net, NetPolicy::On);
        assert_eq!(podman, PodmanPolicy::Off);
        assert_eq!(git, GitPolicy::Off);
        assert!(!reg.effective_allow_outside_workspace("u1"));
    }
}
