//! `ProjectRegistry` (orchestrator plan §4): which directory of which worker a Middle Manager
//! owns, and the human-authored permission and escape policy that apply to it.
//!
//! Only humans write these: the admin HTTP API (admin + fresh step-up) for `permission` and
//! `escape`, and the Telegram admin `/mode` command for `permission`. No model facing code path
//! constructs either from model arguments.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use harness_core::permission::PermissionMode;
use harness_core::tools::ScopeAccess;
use serde::{Deserialize, Serialize};

use crate::fleet::store_util::{self, now_unix};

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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EscapePolicy {
    #[serde(default)]
    pub mode: EscapeMode,
    #[serde(default)]
    pub grants: Vec<PreapprovedGrant>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
}

pub fn valid_project_id(id: &str) -> bool {
    (1..=48).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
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
        return bad("id must match [a-z0-9-]{1,48}");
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

pub struct ProjectRegistry {
    path: Option<PathBuf>,
    projects: Mutex<BTreeMap<String, Project>>,
}

impl ProjectRegistry {
    /// Loads `path` (`<data>/projects.json`); `None` keeps everything in memory.
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let projects = store_util::load(path.as_deref())?;
        Ok(Self {
            path,
            projects: Mutex::new(projects),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Project>> {
        self.projects.lock().expect("projects lock poisoned")
    }

    /// Persists `next` first; memory only changes when the write succeeded.
    fn commit(
        &self,
        current: &mut BTreeMap<String, Project>,
        next: BTreeMap<String, Project>,
    ) -> Result<(), ProjectError> {
        store_util::save(self.path.as_deref(), &next)
            .map_err(|e| (500, format!("failed to persist projects: {e:#}")))?;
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

    pub fn create(&self, spec: ProjectSpec, created_by: &str) -> Result<Project, ProjectError> {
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
            escape: spec.escape,
            workflow_default: spec.workflow_default,
            created_by: created_by.to_string(),
            created_at: now_unix(),
            status: spec.status,
        };
        let mut next = projects.clone();
        next.insert(project.id.clone(), project.clone());
        self.commit(&mut projects, next)?;
        Ok(project)
    }

    pub fn update(&self, id: &str, mut spec: ProjectSpec) -> Result<Project, ProjectError> {
        if spec.id.is_empty() {
            spec.id = id.to_string();
        }
        if spec.id != id {
            return Err((400, "project id cannot be changed".into()));
        }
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
            p.escape = spec.escape;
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

    pub fn set_manager_session(&self, id: &str, session_id: &str) -> Result<(), ProjectError> {
        self.modify(id, |p| p.manager_session_id = Some(session_id.to_string()))
            .map(drop)
    }

    fn modify(&self, id: &str, change: impl FnOnce(&mut Project)) -> Result<Project, ProjectError> {
        let mut projects = self.lock();
        let mut next = projects.clone();
        let project = next
            .get_mut(id)
            .ok_or_else(|| (404, format!("unknown project `{id}`")))?;
        change(project);
        let out = project.clone();
        self.commit(&mut projects, next)?;
        Ok(out)
    }

    pub fn delete(&self, id: &str) -> Result<(), ProjectError> {
        let mut projects = self.lock();
        let mut next = projects.clone();
        next.remove(id)
            .ok_or_else(|| (404, format!("unknown project `{id}`")))?;
        self.commit(&mut projects, next)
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
    fn preapproved_matching_is_bounded() {
        let policy = EscapePolicy {
            mode: EscapeMode::Preapproved,
            grants: vec![PreapprovedGrant {
                path: "shared".into(),
                access: ScopeAccess::Read,
                ttl_secs: 60,
            }],
        };
        let root = Path::new("/srv/work");
        let hit = |p: &str, a| policy.preapproved(root, Path::new(p), a).is_some();
        assert!(hit("/srv/work/shared/x", ScopeAccess::Read));
        assert!(!hit("/srv/work/shared/x", ScopeAccess::Write));
        assert!(!hit("/srv/work/shared-not", ScopeAccess::Read));
    }
}
