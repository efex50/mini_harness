<!-- synced_at: 61aa028 -->

### projects

[Source](../../src/projects.rs)

`ProjectError` carries the HTTP status and a message. The caller must enforce human authority for permission and escape setters. `allow_outside_workspace` is set through its dedicated entry point.

```rust
pub fn valid_project_id(id: &str) -> bool;
pub fn valid_relative_path(raw: &str) -> bool;
```

- `valid_relative_path` — A relative path made of plain components only (no `..`, no root).

#### ProjectError

```rust
pub type ProjectError = (u16, String);
```

#### ManagerSpec

```rust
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}
```

#### ProjectPermission

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPermission {
    pub mode: PermissionMode,
    #[serde(default)]
    pub unattended_until: Option<u64>,
}
```

```rust
impl Default for ProjectPermission {
    fn default() -> Self;
}
```

```rust
impl ProjectPermission {
    pub fn effective(&self, now: u64) -> PermissionMode;
}
```

#### EscapeMode

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscapeMode {
    Deny,
    Ask,
    Preapproved,
}
```

#### PreapprovedGrant

A human-authored L2 pre-grant; `path` is relative to the worker root.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreapprovedGrant {
    pub path: String,
    pub access: ScopeAccess,
    pub ttl_secs: u64,
}
```

#### EscapePolicy

The network, Podman, host-git, and `allow_outside_workspace` fields change only through `ProjectRegistry::set_net_policy`, `ProjectRegistry::set_podman_policy`, `ProjectRegistry::set_git_policy`, `ProjectRegistry::set_podman_limits`, and `ProjectRegistry::set_allow_outside_workspace`; `create` and `update` never take them from a spec.

```rust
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
    #[serde(default)]
    pub allow_outside_workspace: bool,
}
```

```rust
impl EscapePolicy {
    pub fn preapproved( &self, worker_root: &Path, path: &Path, access: ScopeAccess, ) -> Option<&PreapprovedGrant>;
}
```

#### ProjectStatus

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectStatus {
    Active,
    Paused,
    Archived,
}
```

#### Project

```rust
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confined: bool,
}
```

A `confined` project's tasks reach only its directory. The flag is set by `create`/`update` and never cleared; `manager.backend` is then required, escape mode is `deny`, and Podman, host git and `allow_outside_workspace` cannot be enabled (409), also under YOLO. The server refuses to start its tasks on a worker without `WorkerCaps.confined`.

#### ProjectSpec

Operator-supplied fields of a project.

```rust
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
    #[serde(default)]
    pub confined: bool,
}

impl ProjectSpec {
    pub fn confined(id: &str, name: &str, worker_id: &str, subdir: &str, backend: &str) -> Self;
}
```

#### YoloOverride

Ephemeral in-memory YOLO override for a project; never serialized to disk.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YoloOverride {
    pub expires_at: u64,
    pub approved_by: String,
}
```

#### ProjectRegistry

```rust
pub struct ProjectRegistry { /* opaque */ }
```

```rust
impl ProjectRegistry {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self>;
    pub fn open_with_db( path: Option<PathBuf>, db: Arc<crate::db::ServerDb>, ) -> anyhow::Result<Self>;
    pub fn list(&self) -> Vec<Project>;
    pub fn get(&self, id: &str) -> Option<Project>;
    pub fn validate_spec(spec: &ProjectSpec) -> Result<(), ProjectError>;
    pub fn create(&self, mut spec: ProjectSpec, created_by: &str) -> Result<Project, ProjectError>;
    pub fn update(&self, id: &str, mut spec: ProjectSpec) -> Result<Project, ProjectError>;
    pub fn set_status(&self, id: &str, status: ProjectStatus) -> Result<Project, ProjectError>;
    pub fn set_permission( &self, id: &str, permission: ProjectPermission, ) -> Result<Project, ProjectError>;
    pub fn set_net_policy( &self, id: &str, policy: NetPolicy, ) -> Result<(Project, NetPolicy), ProjectError>;
    pub fn set_podman_policy( &self, id: &str, policy: PodmanPolicy, ) -> Result<(Project, PodmanPolicy), ProjectError>;
    pub fn set_git_policy( &self, id: &str, policy: GitPolicy, ) -> Result<(Project, GitPolicy), ProjectError>;
    pub fn set_podman_limits( &self, id: &str, limits: &PodmanLimits, ) -> Result<Project, ProjectError>;
    pub fn set_allow_outside_workspace( &self, id: &str, allow: bool, ) -> Result<(Project, bool), ProjectError>;
    pub fn set_manager_model( &self, id: &str, model: Option<String>, reasoning: Option<String>, ) -> Result<Project, ProjectError>;
    pub fn set_manager_session(&self, id: &str, session_id: &str) -> Result<(), ProjectError>;
    pub fn clear_manager_session(&self, id: &str) -> Result<(), ProjectError>;
    pub fn set_manager_timeout( &self, id: &str, timeout_secs: Option<u64>, ) -> Result<(Project, Option<u64>), ProjectError>;
    pub fn enable_yolo( &self, id: &str, ttl_secs: u64, approved_by: &str, now: u64, ) -> Result<u64, ProjectError>;
    pub fn disable_yolo(&self, id: &str) -> Result<bool, ProjectError>;
    pub fn yolo_expires_at(&self, id: &str, now: u64) -> Option<u64>;
    pub fn effective_task_policies( &self, id: &str, now: u64, ) -> Option<( PermissionMode, NetPolicy, PodmanPolicy, GitPolicy, PodmanLimits, )>;
    pub fn effective_allow_outside_workspace(&self, id: &str) -> bool;
    pub fn delete(&self, id: &str) -> Result<(), ProjectError>;
}
```

- `set_permission` — Human-initiated only; never call this with model arguments.
- `set_net_policy` — Human-initiated only; never call this with model arguments. Returns the previous value.
- `set_podman_policy` — Human-initiated only; never call this with model arguments. Returns the previous value.
- `set_git_policy` — Human-initiated only; never call this with model arguments. Returns the previous value.
- `set_podman_limits` — Human-initiated only; the limits are clamped to the server-side bounds.
- `set_allow_outside_workspace` — Human-initiated only; never call this with model arguments. Returns the previous value.
- `set_manager_model` — Human-initiated only; changes only `manager.model` and `manager.reasoning`.
- `set_manager_timeout` — Sets or clears a project's Middle Manager timeout in seconds (`Some(0)` = unlimited, `None` = fall back to server default). Returns the updated project and previous value.
- `enable_yolo` — Enables an in-memory-only YOLO override (`AutoAll` + `NetPolicy::On` + `PodmanPolicy::On` + `GitPolicy::On`) for `ttl_secs` (`60..=14400`), returning `expires_at`.
- `yolo_expires_at` — Returns the active YOLO expiration timestamp if not yet expired (`> now`), pruning stale entries.
- `effective_allow_outside_workspace` — Returns whether project `id` has `escape.allow_outside_workspace` enabled (defaults to `false`).

Related server types — [`ServerDb`](../db/API.md#serverdb).

Workspace types → [crates/harness-core/API.md#GitPolicy](../../../harness-core/API.md#gitpolicy), [crates/harness-core/API.md#NetPolicy](../../../harness-core/API.md#netpolicy), [crates/harness-core/API.md#PermissionMode](../../../harness-core/API.md#permissionmode), [crates/harness-core/API.md#PodmanLimits](../../../harness-core/API.md#podmanlimits), [crates/harness-core/API.md#PodmanPolicy](../../../harness-core/API.md#podmanpolicy), [crates/harness-core/API.md#ScopeAccess](../../../harness-core/API.md#scopeaccess).

