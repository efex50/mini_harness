pub mod browser;
pub mod container;
mod contract;
pub mod edit;
pub mod ignore;
pub mod ls;
pub mod read;
pub mod search;
pub mod secrets;
pub mod shell;
mod shell_chain;
pub mod toolset;
pub mod web;
mod workspace;

pub use contract::*;
pub use toolset::*;
pub use workspace::*;

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::net_policy::{
    BrowserGrant, GitPolicy, NetGrant, NetMode, NetPolicy, PodmanLimits, PodmanPolicy,
    effective_net,
};

pub const HARNESS_MCP_SERVER_NAME: &str = "mini-harness";

/// Upper bounds shared by the core file-oriented tools.
///
/// The defaults match the historical per-tool constants; callers may raise or lower
/// them through set_tool_output_limits to fit a single context budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolOutputLimits {
    /// Maximum bytes returned by the read tool.
    pub read_max_bytes: usize,
    /// Default maximum captured bytes per stream for the shell tool.
    pub shell_max_bytes: usize,
    /// Maximum characters per matched line returned by the search tool.
    pub search_max_line_chars: usize,
    /// Maximum bytes returned by the search tool.
    pub search_max_bytes: usize,
}

impl Default for ToolOutputLimits {
    fn default() -> Self {
        Self {
            read_max_bytes: 65_536,
            shell_max_bytes: 20_480,
            search_max_line_chars: 200,
            search_max_bytes: 65_536,
        }
    }
}

static TOOL_OUTPUT_LIMITS: OnceLock<RwLock<ToolOutputLimits>> = OnceLock::new();

fn tool_output_limits_lock() -> &'static RwLock<ToolOutputLimits> {
    TOOL_OUTPUT_LIMITS.get_or_init(|| RwLock::new(ToolOutputLimits::default()))
}

/// Current process-wide tool output limits.
pub fn tool_output_limits() -> ToolOutputLimits {
    *tool_output_limits_lock()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Replace the process-wide tool output limits.
pub fn set_tool_output_limits(limits: ToolOutputLimits) {
    *tool_output_limits_lock()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = limits;
}

/// Alias kept for API clarity: result of executing a harness tool.
pub type ToolOutput = ToolResult;

/// Upper bound on the lifetime of a grant built from a wire [`ScopeGrantSpec`].
pub const SCOPE_GRANT_MAX_TTL_SECS: u64 = 3600;
/// Upper bound on the grants held by one [`ScopeSet`].
pub const SCOPE_MAX_GRANTS: usize = 64;

/// Credential directories (relative to `$HOME`) that no grant may touch or contain.
const CREDENTIAL_DIRS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".config/mini_harness",
    ".config/gcloud",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeAccess {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantOrigin {
    Parent,
    Project,
    Human,
    Lease,
}

/// Wire form of a [`ScopeGrant`]. `path` must be absolute and canonical on the receiving host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScopeGrantSpec {
    pub grant_id: String,
    pub path: String,
    pub access: ScopeAccess,
    pub origin: GrantOrigin,
    pub task_id: String,
    pub ttl_secs: u64,
    pub max_uses: Option<u32>,
}

impl ScopeGrantSpec {
    /// Starts the grant's monotonic deadline at `now`; the TTL is capped at
    /// [`SCOPE_GRANT_MAX_TTL_SECS`]. Path validation happens in [`ScopeSet::insert`].
    pub fn to_grant(&self, now: Instant) -> anyhow::Result<ScopeGrant> {
        if self.ttl_secs == 0 {
            bail!("scope grant ttl_secs must be positive");
        }
        let ttl = Duration::from_secs(self.ttl_secs.min(SCOPE_GRANT_MAX_TTL_SECS));
        Ok(ScopeGrant {
            grant_id: self.grant_id.clone(),
            path: PathBuf::from(&self.path),
            access: self.access,
            origin: self.origin,
            task_id: self.task_id.clone(),
            expires_at: now + ttl,
            max_uses: self.max_uses,
            uses: 0,
        })
    }
}

/// One time-boxed permission to reach a path outside the workspace root.
#[derive(Debug, Clone)]
pub struct ScopeGrant {
    pub grant_id: String,
    pub path: PathBuf,
    pub access: ScopeAccess,
    pub origin: GrantOrigin,
    pub task_id: String,
    pub expires_at: Instant,
    pub max_uses: Option<u32>,
    pub uses: u32,
}

impl ScopeGrant {
    fn is_active(&self, now: Instant) -> bool {
        self.expires_at > now && self.max_uses.is_none_or(|max| self.uses < max)
    }

    fn covers(&self, path: &Path, access: ScopeAccess) -> bool {
        (self.access == ScopeAccess::Write || access == ScopeAccess::Read)
            && path.starts_with(&self.path)
    }
}

/// Shared set of [`ScopeGrant`]s. Clones share state; [`ScopeSet::attenuate`] builds a child.
#[derive(Debug, Clone, Default)]
pub struct ScopeSet {
    grants: Arc<RwLock<Vec<ScopeGrant>>>,
    /// Roots of the guards using this set; no grant may be an ancestor of (or equal to) one.
    roots: Arc<RwLock<Vec<PathBuf>>>,
    /// Parent set and the child root used to filter what is inherited from it.
    parent: Option<(Arc<ScopeSet>, PathBuf)>,
    /// Network and container policy. Independent of the path grants above.
    net: Arc<RwLock<NetState>>,
}

/// `None` means "off" on a root set and "inherit" on a child set.
#[derive(Debug, Default)]
struct NetState {
    net_policy: Option<NetPolicy>,
    /// The grant and the parent's revocation epoch at the time it was made.
    net_grant: Option<(NetGrant, u64)>,
    podman_policy: Option<PodmanPolicy>,
    podman_limits: Option<PodmanLimits>,
    git_policy: Option<GitPolicy>,
    session_id: Option<String>,
    /// Bumped on every revocation so descendants' grants die with it.
    epoch: u64,
    /// Never inherited. The number is the parent's browser epoch at the time of the grant.
    browser_grant: Option<(BrowserGrant, u64)>,
    browser_epoch: u64,
}

impl NetState {
    fn drop_browser_grant(&mut self) {
        self.browser_grant = None;
        self.browser_epoch = self.browser_epoch.wrapping_add(1);
    }
}

fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|p| p.into_inner())
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|p| p.into_inner())
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// True for `.git/hooks`, `.git/config` and anything below them.
fn is_protected_git_path(path: &Path) -> bool {
    let mut after_git = false;
    for comp in path.components() {
        let name = comp.as_os_str();
        if after_git && (name == "hooks" || name == "config") {
            return true;
        }
        after_git = name == ".git";
    }
    false
}

/// True for `.mini_harness/skills`, `.mini_harness/manager/skills` and anything below them.
/// Agents must not write these: repo-local skills would otherwise poison future sessions.
fn is_protected_skill_path(path: &Path) -> bool {
    let names: Vec<&std::ffi::OsStr> = path.components().map(|c| c.as_os_str()).collect();
    names
        .windows(2)
        .any(|w| w[0] == ".mini_harness" && w[1] == "skills")
        || names
            .windows(3)
            .any(|w| w[0] == ".mini_harness" && w[1] == "manager" && w[2] == "skills")
}

fn credential_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(home) = home_dir() {
        out.extend(CREDENTIAL_DIRS.iter().map(|rel| home.join(rel)));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        out.push(PathBuf::from(xdg).join("mini_harness"));
    }
    if let Some(accounts) = crate::paths::accounts_dir() {
        out.push(accounts);
    }
    if let Some(telegram) = crate::paths::telegram_dir() {
        out.push(telegram);
    }
    // A credential directory may itself be a symlink: deny its target too.
    let targets: Vec<PathBuf> = out
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect();
    out.extend(targets);
    out
}

/// True when `path` still names a canonical, existing, non-symlink file or directory.
fn is_canonical_target(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() || m.is_dir())
        && std::fs::canonicalize(path).is_ok_and(|c| c.as_os_str() == path.as_os_str())
}

fn validate_grant_path(path: &Path) -> anyhow::Result<()> {
    let shown = path.display();
    if !path.is_absolute() || !is_canonical_target(path) {
        bail!(
            "scope grant path must be a canonical, existing, non-symlink file or directory: {shown}"
        );
    }
    if path.parent().is_none() {
        bail!("scope grant cannot cover the filesystem root");
    }
    if let Some(home) = home_dir() {
        let home = std::fs::canonicalize(&home).unwrap_or(home);
        if home.starts_with(path) {
            bail!("scope grant cannot cover $HOME or an ancestor of it: {shown}");
        }
    }
    if is_protected_git_path(path) {
        bail!("scope grant cannot target .git/hooks or .git/config: {shown}");
    }
    if credential_paths()
        .iter()
        .any(|deny| path.starts_with(deny) || deny.starts_with(path))
    {
        bail!("scope grant overlaps a credential directory: {shown}");
    }
    Ok(())
}

impl ScopeSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates and stores a grant.
    pub fn insert(&self, grant: ScopeGrant) -> anyhow::Result<()> {
        if grant.grant_id.is_empty() || grant.task_id.is_empty() {
            bail!("scope grant needs a grant_id and a task_id");
        }
        if grant.max_uses == Some(0) {
            bail!("scope grant max_uses must be positive");
        }
        validate_grant_path(&grant.path)?;
        // Held across the push so a concurrent `register_root` cannot slip in between.
        // L1 (`GrantOrigin::Parent`) grants may widen a subagent rooted at `projA/sub` up to
        // its parent's scope (e.g. `projA`), while non-Parent grants (L2/L3) may never cover
        // this guard's own workspace root. Parent-origin grants still cannot cover the parent's
        // ancestor roots or `$HOME`/`/`.
        let roots = read_lock(&self.roots);
        if grant.origin != GrantOrigin::Parent {
            if let Some(root) = roots.iter().find(|r| r.starts_with(&grant.path)) {
                bail!(
                    "scope grant {} covers the workspace root {}",
                    grant.path.display(),
                    root.display()
                );
            }
        } else if let Some((parent, _)) = &self.parent {
            let parent_roots = read_lock(&parent.roots);
            if let Some(root) = parent_roots
                .iter()
                .find(|r| r.starts_with(&grant.path) && r.as_path() != grant.path.as_path())
            {
                bail!(
                    "parent scope grant {} covers an ancestor of parent root {}",
                    grant.path.display(),
                    root.display()
                );
            }
        }
        let mut grants = write_lock(&self.grants);
        if grants.iter().any(|g| g.grant_id == grant.grant_id) {
            bail!("scope grant id `{}` is already in use", grant.grant_id);
        }
        if grants.len() >= SCOPE_MAX_GRANTS {
            bail!("too many scope grants");
        }
        grants.push(grant);
        Ok(())
    }

    fn register_root(&self, root: &Path) -> anyhow::Result<()> {
        let mut roots = write_lock(&self.roots);
        if let Some(grant) = read_lock(&self.grants)
            .iter()
            .find(|g| g.origin != GrantOrigin::Parent && root.starts_with(&g.path))
        {
            bail!(
                "scope grant {} covers the workspace root {}",
                grant.path.display(),
                root.display()
            );
        }
        if !roots.iter().any(|r| r == root) {
            roots.push(root.to_path_buf());
        }
        Ok(())
    }

    /// Drops expired grants from this set (a parent sweeps its own).
    pub fn sweep_expired(&self) {
        let now = Instant::now();
        write_lock(&self.grants).retain(|g| g.expires_at > now);
    }

    /// Revokes every grant of `task_id` held by this set; children lose inherited ones too.
    pub fn end_task(&self, task_id: &str) {
        write_lock(&self.grants).retain(|g| g.task_id != task_id);
    }

    /// Unexpired, unexhausted grants, including those inherited from a parent.
    pub fn active_grants(&self) -> Vec<ScopeGrant> {
        let now = Instant::now();
        let mut out: Vec<ScopeGrant> = read_lock(&self.grants)
            .iter()
            .filter(|g| g.is_active(now))
            .cloned()
            .collect();
        if let Some((parent, sub_root)) = &self.parent {
            out.extend(
                parent
                    .active_grants()
                    .into_iter()
                    .filter(|g| !sub_root.starts_with(&g.path)),
            );
        }
        out
    }

    /// Finds an active grant covering `path`, preferring one without a use limit.
    fn find(&self, path: &Path, access: ScopeAccess, consume: bool, below: &[&Path]) -> bool {
        let now = Instant::now();
        {
            let mut grants = write_lock(&self.grants);
            let usable = |g: &ScopeGrant| {
                g.is_active(now)
                    && g.covers(path, access)
                    && !below.iter().any(|root| root.starts_with(&g.path))
            };
            let found = grants
                .iter()
                .position(|g| g.max_uses.is_none() && usable(g))
                .or_else(|| grants.iter().position(usable));
            if let Some(index) = found {
                if consume {
                    grants[index].uses = grants[index].uses.saturating_add(1);
                }
                return true;
            }
        }
        let Some((parent, sub_root)) = &self.parent else {
            return false;
        };
        let mut below = below.to_vec();
        below.push(sub_root);
        parent.find(path, access, consume, &below)
    }

    fn check(&self, path: &Path, access: ScopeAccess, consume: bool) -> bool {
        if access == ScopeAccess::Write
            && (is_protected_git_path(path) || is_protected_skill_path(path))
        {
            return false;
        }
        self.find(path, access, consume, &[])
    }

    /// Whether a grant covers `canonical_path`; a match consumes one use.
    pub fn allows(&self, canonical_path: &Path, access: ScopeAccess) -> bool {
        self.check(canonical_path, access, true)
    }

    /// Like [`ScopeSet::allows`] without consuming a use (attenuation check). `path` must be
    /// canonical.
    pub fn is_subset(&self, path: &Path, access: ScopeAccess) -> bool {
        self.check(path, access, false)
    }

    /// Child set for an agent rooted at `sub_root`. It sees this set's live grants (sharing their
    /// expiry, revocation and use budget) except those covering `sub_root` itself; grants
    /// inserted into the child never reach the parent.
    pub fn attenuate(&self, sub_root: &Path) -> ScopeSet {
        let sub_root = std::fs::canonicalize(sub_root).unwrap_or_else(|_| sub_root.to_path_buf());
        ScopeSet {
            grants: Arc::default(),
            roots: Arc::new(RwLock::new(vec![sub_root.clone()])),
            parent: Some((Arc::new(self.clone()), sub_root)),
            net: Arc::default(),
        }
    }

    /// Sets the network policy. Anything other than `Ask` drops the active grant. On a child set
    /// this can only tighten what the parent allows.
    pub fn set_net_policy(&self, policy: NetPolicy) {
        let mut net = write_lock(&self.net);
        net.net_policy = Some(policy);
        if policy == NetPolicy::Off {
            net.drop_browser_grant();
        }
        if policy != NetPolicy::Ask {
            net.net_grant = None;
            net.epoch = net.epoch.wrapping_add(1);
        }
    }

    /// Effective policy: a child never exceeds its parent.
    pub fn net_policy(&self) -> NetPolicy {
        let own = read_lock(&self.net).net_policy;
        match &self.parent {
            None => own.unwrap_or_default(),
            Some((parent, _)) => {
                let inherited = parent.net_policy();
                own.map_or(inherited, |p| p.min(inherited))
            }
        }
    }

    fn parent_net_epoch(&self) -> u64 {
        self.parent.as_ref().map_or(0, |(parent, _)| {
            let own = read_lock(&parent.net).epoch;
            own.wrapping_add(parent.parent_net_epoch())
        })
    }

    /// Stores a human-approved grant. Only valid while the policy is `Ask`.
    pub fn grant_net(&self, grant: NetGrant) -> anyhow::Result<()> {
        grant.validate(Instant::now())?;
        // Read before the policy check: a concurrent parent revocation then voids this grant.
        let epoch = self.parent_net_epoch();
        let policy = self.net_policy();
        if policy != NetPolicy::Ask {
            bail!("net grant refused: net policy is {policy}, not ask");
        }
        let mut net = write_lock(&self.net);
        if net.net_policy.is_some_and(|p| p != NetPolicy::Ask) {
            bail!("net grant refused: net policy changed");
        }
        net.net_grant = Some((grant, epoch));
        Ok(())
    }

    /// Drops the grant of this set and voids those of its children.
    pub fn revoke_net(&self) {
        let mut net = write_lock(&self.net);
        net.net_grant = None;
        net.epoch = net.epoch.wrapping_add(1);
    }

    fn live_net_grant(&self) -> Option<NetGrant> {
        let (grant, epoch) = read_lock(&self.net).net_grant.clone()?;
        (epoch == self.parent_net_epoch()).then_some(grant)
    }

    pub fn net_mode(&self, session_id: &str) -> NetMode {
        effective_net(
            self.net_policy(),
            self.live_net_grant().as_ref(),
            Instant::now(),
            session_id,
        )
    }

    /// Time left on the grant that gives `session_id` its network. `None` when there is no
    /// time limit (policy `On`) or no network at all.
    pub fn net_remaining(&self, session_id: &str) -> Option<Duration> {
        if self.net_policy() != NetPolicy::Ask {
            return None;
        }
        let grant = self.live_net_grant()?;
        if session_id.is_empty() || grant.session_id != session_id {
            return None;
        }
        grant
            .expires_at
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    }

    /// Names the session whose grants the shell tool acts under. Never inherited by children.
    pub fn bind_net_session(&self, session_id: impl Into<String>) {
        write_lock(&self.net).session_id = Some(session_id.into());
    }

    /// Network mode and remaining TTL for the bound session, taken as one snapshot. Without a
    /// bound session an `Ask` policy yields no network.
    pub fn current_net(&self) -> (NetMode, Option<Duration>) {
        let session = read_lock(&self.net).session_id.clone().unwrap_or_default();
        match self.net_policy() {
            NetPolicy::Off => (NetMode::None, None),
            NetPolicy::On => (NetMode::UserNet, None),
            NetPolicy::Ask => match self.net_remaining(&session) {
                Some(left) => (NetMode::UserNet, Some(left)),
                None => (NetMode::None, None),
            },
        }
    }

    pub fn set_podman_policy(&self, policy: PodmanPolicy) {
        let mut net = write_lock(&self.net);
        net.podman_policy = Some(policy);
        if policy == PodmanPolicy::Off {
            net.drop_browser_grant();
        }
    }

    fn parent_browser_epoch(&self) -> u64 {
        self.parent.as_ref().map_or(0, |(parent, _)| {
            let own = read_lock(&parent.net).browser_epoch;
            own.wrapping_add(parent.parent_browser_epoch())
        })
    }

    fn browser_ceiling_open(&self) -> bool {
        self.net_policy() != NetPolicy::Off && self.podman_policy() != PodmanPolicy::Off
    }

    /// Stores an approved browser grant for this set. Refused while either ceiling is `off`.
    pub fn grant_browser(&self, grant: BrowserGrant) -> anyhow::Result<()> {
        grant.validate(Instant::now())?;
        // Read before the policy check: a concurrent parent revocation then voids this grant.
        let epoch = self.parent_browser_epoch();
        if !self.browser_ceiling_open() {
            bail!("browser grant refused: net or podman policy is off");
        }
        let mut net = write_lock(&self.net);
        if net.net_policy == Some(NetPolicy::Off) || net.podman_policy == Some(PodmanPolicy::Off) {
            bail!("browser grant refused: policy changed");
        }
        net.browser_grant = Some((grant, epoch));
        Ok(())
    }

    /// Drops the browser grant of this set and voids those of its children.
    pub fn revoke_browser(&self) {
        write_lock(&self.net).drop_browser_grant();
    }

    pub fn has_browser_grant(&self, session_id: &str) -> bool {
        if !self.browser_ceiling_open() {
            return false;
        }
        let epoch = self.parent_browser_epoch();
        read_lock(&self.net)
            .browser_grant
            .as_ref()
            .is_some_and(|(g, at)| *at == epoch && g.permits(session_id, Instant::now()))
    }

    /// Spends one browser action, re-checking the ceilings, the holder and the deadline.
    pub fn consume_browser_action(&self, session_id: &str) -> anyhow::Result<()> {
        if !self.browser_ceiling_open() {
            bail!("browser denied: net or podman policy is off");
        }
        let epoch = self.parent_browser_epoch();
        let mut net = write_lock(&self.net);
        match net.browser_grant.as_mut() {
            Some((grant, at)) if *at == epoch && grant.permits(session_id, Instant::now()) => {
                grant.actions_used = grant.actions_used.saturating_add(1);
                Ok(())
            }
            _ => bail!("browser denied: no active grant (missing, expired or used up)"),
        }
    }

    pub fn podman_policy(&self) -> PodmanPolicy {
        let own = read_lock(&self.net).podman_policy;
        match &self.parent {
            None => own.unwrap_or_default(),
            Some((parent, _)) => {
                let inherited = parent.podman_policy();
                own.map_or(inherited, |p| p.min(inherited))
            }
        }
    }

    pub fn set_git_policy(&self, policy: GitPolicy) {
        write_lock(&self.net).git_policy = Some(policy);
    }

    /// Effective policy: a child never exceeds its parent.
    pub fn git_policy(&self) -> GitPolicy {
        let own = read_lock(&self.net).git_policy;
        match &self.parent {
            None => own.unwrap_or_default(),
            Some((parent, _)) => {
                let inherited = parent.git_policy();
                own.map_or(inherited, |p| p.min(inherited))
            }
        }
    }

    /// Limits are clamped to the server-side bounds on the way in.
    pub fn set_podman_limits(&self, limits: &PodmanLimits) {
        write_lock(&self.net).podman_limits = Some(limits.clamped());
    }

    pub fn podman_limits(&self) -> PodmanLimits {
        let own = read_lock(&self.net).podman_limits.clone();
        match &self.parent {
            None => own.unwrap_or_default(),
            Some((parent, _)) => {
                let inherited = parent.podman_limits();
                match own {
                    Some(own) => own.intersect(&inherited),
                    None => inherited,
                }
            }
        }
    }

    /// Grants to bind into a shell sandbox rooted at `root`, consuming one use of each.
    /// Paths that are no longer canonical non-symlinks are left out. Sorted parents first.
    pub(crate) fn take_shell_binds(&self, root: &Path) -> Vec<(PathBuf, ScopeAccess)> {
        let mut active = self.active_grants();
        // Parents before children; Write before Read on the same path.
        active.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then((a.access == ScopeAccess::Read).cmp(&(b.access == ScopeAccess::Read)))
        });
        let mut binds: Vec<(PathBuf, ScopeAccess)> = Vec::new();
        for grant in active {
            // Inside the root is already bound; a narrower grant must not downgrade a wider one.
            let redundant = grant.path.starts_with(root)
                || binds.iter().any(|(path, access)| {
                    grant.path.starts_with(path)
                        && (*access == ScopeAccess::Write || grant.access == ScopeAccess::Read)
                });
            if redundant || !is_canonical_target(&grant.path) {
                continue;
            }
            if self.find(&grant.path, grant.access, true, &[]) {
                binds.push((grant.path, grant.access));
            }
        }
        binds
    }
}

#[derive(Debug, Clone)]
pub struct WorkspaceGuard {
    root: PathBuf,
    allow_outside: bool,
    scope: ScopeSet,
    secret_policy: Arc<secrets::SecretPolicy>,
}

impl WorkspaceGuard {
    pub fn new(root: PathBuf, allow_outside: bool) -> anyhow::Result<Self> {
        Self::with_scope(root, allow_outside, ScopeSet::new())
    }

    /// Guard whose reach is `root` plus the grants in `scope`. Fails if a grant covers `root`.
    /// For a child agent pass `parent.scope().attenuate(&root)` rather than a clone.
    pub fn with_scope(root: PathBuf, allow_outside: bool, scope: ScopeSet) -> anyhow::Result<Self> {
        let canonical = std::fs::canonicalize(&root)
            .with_context(|| format!("failed to canonicalize workspace root {}", root.display()))?;
        Self::from_canonical(canonical, allow_outside, scope)
    }

    fn from_canonical(
        canonical: PathBuf,
        allow_outside: bool,
        scope: ScopeSet,
    ) -> anyhow::Result<Self> {
        if crate::paths::is_account_path(&canonical) {
            bail!(
                "access to accounts directory is forbidden: {}",
                canonical.display()
            );
        }
        if crate::paths::is_telegram_path(&canonical) {
            bail!(
                "access to telegram directory is forbidden: {}",
                canonical.display()
            );
        }
        scope.register_root(&canonical)?;
        let secret_policy = Arc::new(secrets::SecretPolicy::load_for_workspace(&canonical));
        Ok(Self {
            root: canonical,
            allow_outside,
            scope,
            secret_policy,
        })
    }

    /// Creates a confined guard rooted at a canonical directory inside this workspace.
    /// Inherits secret restrictions and starts with an empty set of scope grants.
    pub fn confined_child(&self, root: &Path) -> anyhow::Result<Self> {
        let canonical = root.canonicalize()?;
        if canonical != root || !canonical.starts_with(&self.root) || !canonical.is_dir() {
            bail!("invalid confined workspace root: {}", root.display());
        }
        self.check_not_secret(&canonical, &root.to_string_lossy())?;
        let mut child = Self::from_canonical(canonical, false, ScopeSet::new())?;
        Arc::make_mut(&mut child.secret_policy)
            .inherit(self.root.clone(), Arc::clone(&self.secret_policy));
        Ok(child)
    }

    pub fn secret_policy(&self) -> &secrets::SecretPolicy {
        &self.secret_policy
    }

    /// Returns `true` when `path` matches the workspace secret file deny-list.
    pub fn is_secret_path(&self, path: &Path) -> bool {
        self.secret_policy.is_secret(&self.root, path)
    }

    /// Fails with a clear "secret file" error when either the canonical target or the normalized
    /// requested path matches the workspace secret deny-list.
    pub fn check_not_secret(&self, canonical: &Path, raw: &str) -> anyhow::Result<()> {
        if let Some(pat) = self.secret_policy.matched_pattern(&self.root, canonical) {
            bail!(
                "refusing access to secret file `{raw}` (matched secret deny-list pattern `{pat}`)"
            );
        }
        let normalized = lexical_normalize(&self.join_raw(raw));
        if let Some(pat) = self.secret_policy.matched_pattern(&self.root, &normalized) {
            bail!(
                "refusing access to secret file `{raw}` (matched secret deny-list pattern `{pat}`)"
            );
        }
        Ok(())
    }

    pub fn scope(&self) -> &ScopeSet {
        &self.scope
    }

    pub fn has_active_grants(&self) -> bool {
        !self.scope.active_grants().is_empty()
    }

    /// Whether this guard could delegate `canonical_path` to a child (consumes no use).
    pub fn can_delegate(&self, canonical_path: &Path, access: ScopeAccess) -> bool {
        canonical_path.starts_with(&self.root) || self.scope.is_subset(canonical_path, access)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn allow_outside(&self) -> bool {
        self.allow_outside
    }

    pub fn resolve_existing(&self, raw: &str) -> anyhow::Result<PathBuf> {
        self.resolve_existing_with(raw, true)
    }

    /// `consume = false` checks grants without spending a use.
    pub fn resolve_existing_with(&self, raw: &str, consume: bool) -> anyhow::Result<PathBuf> {
        if raw.trim().is_empty() {
            bail!("path cannot be empty");
        }
        let candidate = self.join_raw(raw);
        let normalized = lexical_normalize(&candidate);
        if !self.allow_outside
            && !normalized.starts_with(&self.root)
            && !self.scope.is_subset(&normalized, ScopeAccess::Read)
        {
            bail!("path escapes workspace root: {raw}");
        }
        let canonical = match std::fs::canonicalize(&candidate) {
            Ok(p) => p,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                bail!("not found: {raw}");
            }
            Err(err) => {
                return Err(err).with_context(|| format!("failed to resolve path: {raw}"));
            }
        };
        self.check_scope(&canonical, ScopeAccess::Read, raw, consume)?;
        Ok(canonical)
    }

    pub fn resolve_for_write(&self, raw: &str) -> anyhow::Result<PathBuf> {
        self.resolve_for_write_inner(raw, false)
    }

    /// Like [`WorkspaceGuard::resolve_for_write`], but permits writes into `.mini_harness/skills`
    /// and `.mini_harness/manager/skills` inside the workspace after explicit human approval.
    pub fn resolve_for_skill_write(&self, raw: &str) -> anyhow::Result<PathBuf> {
        self.resolve_for_write_inner(raw, true)
    }

    fn resolve_for_write_inner(
        &self,
        raw: &str,
        allow_skill_write: bool,
    ) -> anyhow::Result<PathBuf> {
        if raw.trim().is_empty() {
            bail!("path cannot be empty");
        }
        let candidate = self.join_raw(raw);

        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => {
                if candidate.exists() {
                    let canonical = std::fs::canonicalize(&candidate)
                        .with_context(|| format!("failed to resolve path: {raw}"))?;
                    self.check_scope_inner(
                        &canonical,
                        ScopeAccess::Write,
                        raw,
                        true,
                        allow_skill_write,
                    )?;
                    return Ok(canonical);
                }
                bail!("refusing to write through dangling symlink: {raw}");
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("failed to inspect path: {raw}"));
            }
        }

        let mut tail: Vec<OsString> = Vec::new();
        let mut cur = candidate.as_path();

        while !cur.exists() {
            if cur.components().next_back() == Some(Component::ParentDir) {
                bail!("path contains '..' in non-existent tail: {raw}");
            }
            let Some(name) = cur.file_name() else {
                bail!("cannot resolve path for write: {raw}");
            };
            if name == ".." {
                bail!("path contains '..' in non-existent tail: {raw}");
            }
            tail.push(name.to_os_string());
            let Some(parent) = cur.parent() else {
                bail!("cannot find existing ancestor for path: {raw}");
            };
            cur = parent;
        }

        let canon_ancestor = std::fs::canonicalize(cur)
            .with_context(|| format!("failed to canonicalize ancestor for path: {raw}"))?;
        let mut resolved = canon_ancestor;
        for part in tail.into_iter().rev() {
            if part == ".." {
                bail!("path contains '..' in non-existent tail: {raw}");
            }
            resolved.push(part);
        }
        // Checked on the full path so a new `.git/hooks/...` tail cannot slip through a grant.
        self.check_scope_inner(&resolved, ScopeAccess::Write, raw, true, allow_skill_write)?;
        Ok(resolved)
    }

    pub fn display_rel(&self, abs: &Path) -> String {
        match abs.strip_prefix(&self.root) {
            Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
            Ok(rel) => rel.display().to_string(),
            Err(_) => abs.display().to_string(),
        }
    }

    fn join_raw(&self, raw: &str) -> PathBuf {
        let p = Path::new(raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.root.join(p)
        }
    }

    /// Read-access form of [`WorkspaceGuard::ensure_within_scope`].
    pub fn ensure_within_root(&self, path: &Path) -> anyhow::Result<()> {
        self.ensure_within_scope(path, ScopeAccess::Read)
    }

    /// Checks an already canonical path against the root and the grants (consumes a use when a
    /// grant is what allows it).
    pub fn ensure_within_scope(&self, path: &Path, access: ScopeAccess) -> anyhow::Result<()> {
        if !self.allow_outside
            && (!path.is_absolute() || path.components().any(|c| c == Component::ParentDir))
        {
            bail!("scope check needs a canonical path: {}", path.display());
        }
        self.check_scope(path, access, &path.display().to_string(), true)
    }

    fn check_scope(
        &self,
        canonical: &Path,
        access: ScopeAccess,
        raw: &str,
        consume: bool,
    ) -> anyhow::Result<()> {
        self.check_scope_inner(canonical, access, raw, consume, false)
    }

    fn check_scope_inner(
        &self,
        canonical: &Path,
        access: ScopeAccess,
        raw: &str,
        consume: bool,
        allow_skill_write: bool,
    ) -> anyhow::Result<()> {
        if crate::paths::is_account_path(canonical) {
            bail!("access to accounts directory is forbidden: {raw}");
        }
        if crate::paths::is_telegram_path(canonical) {
            bail!("access to telegram directory is forbidden: {raw}");
        }
        if access == ScopeAccess::Write && crate::paths::is_role_candidates_path(canonical) {
            bail!("refusing write to protected role candidates file: {raw}");
        }
        if access == ScopeAccess::Write && secrets::is_protected_secret_policy_path(canonical) {
            bail!("refusing write to protected secret policy file: {raw}");
        }
        if access == ScopeAccess::Write {
            self.check_not_secret(canonical, raw)?;
        }
        if access == ScopeAccess::Write && !allow_skill_write && is_protected_skill_path(canonical)
        {
            bail!("refusing write to protected harness skill path: {raw}");
        }
        if self.allow_outside
            || canonical.starts_with(&self.root)
            || self.scope.check(canonical, access, consume)
        {
            return Ok(());
        }
        bail!(
            "path escapes workspace root ({}): {raw}",
            self.root.display()
        );
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => stack.push(comp),
            },
            Component::RootDir | Component::Prefix(_) => {
                stack.clear();
                stack.push(comp);
            }
            Component::Normal(_) => stack.push(comp),
        }
    }
    stack.iter().collect()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolResult {
    pub output: String,
    pub is_error: bool,
}

impl ToolResult {
    pub fn ok(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: false,
        }
    }

    pub fn err(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: true,
        }
    }
}

const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

/// Incremental 64-bit FNV-1a content hasher producing 16 lowercase hex chars.
#[derive(Debug, Clone)]
pub struct ContentHasher(u64);

impl Default for ContentHasher {
    fn default() -> Self {
        Self(FNV1A_OFFSET_BASIS)
    }
}

impl ContentHasher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(FNV1A_PRIME);
        }
    }

    pub fn finish(self) -> String {
        format!("{:016x}", self.0)
    }
}

/// Compute 64-bit FNV-1a content hash formatted as 16 lowercase hex chars.
pub fn content_hash(bytes: &[u8]) -> String {
    let mut hasher = ContentHasher::new();
    hasher.update(bytes);
    hasher.finish()
}

pub fn core_tool_schemas() -> Vec<serde_json::Value> {
    let mut schemas = legacy_tool_schemas();
    schemas.extend(workspace_tool_schemas(WorkspaceSurface::LocalMcp));
    schemas.sort_by_key(|schema| {
        CORE_WORKSPACE_TOOLS
            .iter()
            .position(|name| schema["name"].as_str() == Some(*name))
    });
    schemas
}

fn legacy_tool_schemas() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({
            "name": "ls",
            "description": "List files and directories inside the workspace in tree order (or inspect a single file, returning 1 entry), respecting .gitignore and skipping .git/target/node_modules/__pycache__ by default.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory or single file path relative to the workspace root (default '.'); passing a file returns 1 entry."
                    },
                    "depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 4,
                        "description": "Maximum directory traversal depth (1..=4, default 1)."
                    },
                    "show_hidden": {
                        "type": "boolean",
                        "description": "Include dotfiles and dot-directories (default false; ignored paths like .git remain excluded unless respect_ignore=false)."
                    },
                    "max_entries": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 2000,
                        "description": "Maximum entries to return (1..=2000, default 200)."
                    },
                    "respect_ignore": {
                        "type": "boolean",
                        "description": "Respect .gitignore and default ignored directories (.git, target, node_modules, __pycache__, .venv, .hg, .svn) (default true)."
                    }
                },
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "edit",
            "description": "Edit an existing file via single or atomic multi-edit replacements (edits[]), or overwrite/create a file atomically (overwrite/content). Supports expected_hash staleness checks, CRLF auto-normalization/preservation, rejects no-op edits (old_text == new_text), and returns byte delta, new hash=<hex>, and a two-column unified diff preview.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File path to edit or create."
                    },
                    "old_text": {
                        "type": "string",
                        "description": "Exact existing text to replace (empty when creating with create_if_missing=true or using overwrite/edits)."
                    },
                    "new_text": {
                        "type": "string",
                        "description": "Replacement text (or initial content when creating/overwriting if content is omitted)."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "Replace all occurrences of old_text instead of requiring a unique match (default false)."
                    },
                    "create_if_missing": {
                        "type": "boolean",
                        "description": "Create the file with new_text when it does not exist and old_text is empty (default false)."
                    },
                    "overwrite": {
                        "type": "boolean",
                        "description": "Explicitly overwrite an existing file or create a new file atomically using content (or new_text) (default false)."
                    },
                    "content": {
                        "type": "string",
                        "description": "Full file content to write when overwrite=true (falls back to new_text)."
                    },
                    "expected_hash": {
                        "type": "string",
                        "description": "Optional 16-char hex content hash from read (hash=<hex>) for optimistic staleness verification; fails if the file changed or is missing."
                    },
                    "edits": {
                        "type": "array",
                        "description": "Apply multiple {old_text, new_text, replace_all?} replacements atomically in sequence; fails all if any edit fails.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": { "type": "string" },
                                "new_text": { "type": "string" },
                                "replace_all": { "type": "boolean" }
                            },
                            "required": ["old_text", "new_text"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "shell",
            "description": "Run a shell command via `sh -c` with cwd inside the workspace, LC_ALL=C for predictable English errors, timeout (default 30s), and a 20 KiB per-stream head+tail line-aware output cap (configurable via max_output). When workspace confinement is enabled, sandbox defaults to true and passing sandbox=false is REJECTED unless started with --allow-outside-workspace. Under bwrap sandbox: read-only /usr, /bin, /sbin, /lib, /lib64, /etc/ssl, /etc/ca-certificates, /etc/resolv.conf, /etc/hosts, /etc/alternatives; /dev, /proc, /tmp; workspace bound read-write with .git/hooks and .git/config protected read-only; --unshare-net network isolation when supported; /home and /etc/passwd omitted. Do NOT invoke external agent CLIs via `-p` (e.g. `agy -p`, `claude -p`, `codex -p`, `codex exec`, `mini_harness -p`) on your own; ONLY invoke them if explicitly requested by the user/prompt, and otherwise use the `subagent` tool.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command string to execute via `sh -c`."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Working directory relative to the workspace root (default '.')."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 300000,
                        "description": "Timeout in milliseconds (100..=300000, default 30000)."
                    },
                    "max_output": {
                        "type": "integer",
                        "minimum": 1024,
                        "maximum": 262144,
                        "description": "Maximum captured output bytes per stream (stdout and stderr each capped up to max_output; default 20480)."
                    },
                    "sandbox": {
                        "type": "boolean",
                        "description": "Confine the command via bwrap (read-only /usr, /bin, /sbin, /lib, /lib64, /etc/ssl, /etc/ca-certificates, /etc/resolv.conf, /etc/hosts, /etc/alternatives; /dev, /proc, /tmp; workspace read-write with .git/hooks and .git/config protected read-only; --unshare-net network isolation when supported; /home and /etc/passwd omitted). Defaults to true when workspace confinement is enabled; passing sandbox=false is rejected unless started with --allow-outside-workspace."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "search",
            "description": "Search workspace files by content (plain substring by default, or regular expression with regex=true) and/or relative file path glob, respecting .gitignore and default ignore rules. Supports context_lines and files_only modes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Pattern to search for inside text files (plain substring by default, or regular expression when regex=true; case-insensitive by default)."
                    },
                    "glob": {
                        "type": "string",
                        "description": "File path glob filter (e.g. '*.rs', 'src/**/*.rs')."
                    },
                    "path": {
                        "type": "string",
                        "description": "Directory or file path relative to the workspace root (default '.')."
                    },
                    "case_sensitive": {
                        "type": "boolean",
                        "description": "Perform case-sensitive matching for query (default false)."
                    },
                    "regex": {
                        "type": "boolean",
                        "description": "Treat query as a regular expression instead of a plain substring (default false)."
                    },
                    "context_lines": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 10,
                        "description": "Number of surrounding context lines to include before and after each match in grep mode (0..=10, default 0)."
                    },
                    "files_only": {
                        "type": "boolean",
                        "description": "In grep mode, return matching relative file paths with match counts instead of matching lines (default false)."
                    },
                    "max_results": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 500,
                        "description": "Maximum matches or files to return (1..=500, default 50)."
                    },
                    "respect_ignore": {
                        "type": "boolean",
                        "description": "Respect .gitignore and default ignored directories (default true)."
                    }
                },
                "additionalProperties": false
            }
        }),
    ]
}

pub async fn execute_core_tool(
    guard: &WorkspaceGuard,
    name: &str,
    args: serde_json::Value,
) -> ToolResult {
    execute_workspace_tool(WorkspaceSurface::LocalMcp, guard, name, args).await
}

/// Runs a workspace tool through the selected adapter's binding.
pub async fn execute_workspace_tool(
    surface: WorkspaceSurface,
    guard: &WorkspaceGuard,
    name: &str,
    args: serde_json::Value,
) -> ToolResult {
    if let Some(entry) = workspace_tool_descriptor(name) {
        if !entry.supports(surface) {
            return Denied::new(format!("unknown tool: {name}")).into_result();
        }
        return workspace::dispatch(surface, guard, name, args).await;
    }

    let result = match name {
        "ls" => {
            let parsed: ls::LsArgs = if args.is_null() {
                ls::LsArgs::default()
            } else {
                match serde_json::from_value(args) {
                    Ok(v) => v,
                    Err(e) => return ToolResult::err(format!("invalid arguments for ls: {e}")),
                }
            };
            ls::run_ls(guard, parsed)
        }
        "edit" => {
            let parsed: edit::EditArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolResult::err(format!("invalid arguments for edit: {e}")),
            };
            edit::run_edit(guard, parsed)
        }
        "shell" => {
            let parsed: shell::ShellArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolResult::err(format!("invalid arguments for shell: {e}")),
            };
            shell::run_shell(guard, parsed).await
        }
        "search" => {
            let parsed: search::SearchArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolResult::err(format!("invalid arguments for search: {e}")),
            };
            search::run_search(guard, parsed)
        }
        _ => return ToolResult::err(format!("unknown tool: {name}")),
    };

    match result {
        Ok(output) => ToolResult::ok(output),
        Err(err) => ToolResult::err(format!("{err:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvGuard {
        key: &'static str,
        previous: Option<OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, val: &Path) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: callers hold `crate::paths::TEST_ENV_LOCK` for the guard's lifetime.
            unsafe { std::env::set_var(key, val) };
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                // SAFETY: restores the value saved in `set`, under `TEST_ENV_LOCK`.
                Some(v) => unsafe { std::env::set_var(self.key, v) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    #[test]
    fn accounts_dir_is_denied_to_guards() {
        let _lock = crate::paths::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let accounts = base.join("accounts");
        let ws = base.join("ws");
        std::fs::create_dir_all(accounts.join("alice")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(accounts.join("alice").join("token.json"), "{}").unwrap();

        let _env = EnvGuard::set(crate::paths::ACCOUNTS_DIR_ENV, &accounts);

        let forbidden = |err: anyhow::Error| {
            let msg = err.to_string();
            assert!(msg.contains("forbidden"), "unexpected error: {msg}");
        };
        let guard = WorkspaceGuard::new(ws.clone(), true).unwrap();
        let token = accounts.join("alice").join("token.json");
        forbidden(guard.resolve_existing(token.to_str().unwrap()).unwrap_err());
        forbidden(
            guard
                .resolve_for_write(token.to_str().unwrap())
                .unwrap_err(),
        );
        forbidden(
            guard
                .resolve_for_write(accounts.join("new.json").to_str().unwrap())
                .unwrap_err(),
        );
        std::fs::write(ws.join("notes.txt"), "ok").unwrap();
        assert!(guard.resolve_existing("notes.txt").is_ok());

        forbidden(WorkspaceGuard::new(accounts.clone(), false).err().unwrap());
        forbidden(
            WorkspaceGuard::new(accounts.join("alice"), false)
                .err()
                .unwrap(),
        );
    }

    #[test]
    fn role_candidates_json_is_write_protected_even_with_allow_outside() {
        let _lock = crate::paths::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let ws = base.join("ws");
        let main_agent = base.join("cfg/server/main_agent");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&main_agent).unwrap();
        let rc_file = main_agent.join(crate::paths::ROLE_CANDIDATES_FILE);
        std::fs::write(&rc_file, "{}").unwrap();

        let _env = EnvGuard::set(crate::paths::ROLE_CANDIDATES_PATH_ENV, &rc_file);
        let guard = WorkspaceGuard::new(ws, true).unwrap();
        let err = guard
            .resolve_for_write(rc_file.to_str().unwrap())
            .unwrap_err();
        assert!(
            err.to_string().contains("protected role candidates file"),
            "unexpected error: {err}"
        );

        // Also denied for a non-existent file under an alternate main_agent directory.
        let other = base.join("custom/main_agent/role_candidates.json");
        let err2 = guard
            .resolve_for_write(other.to_str().unwrap())
            .unwrap_err();
        assert!(
            err2.to_string().contains("protected role candidates file"),
            "unexpected error: {err2}"
        );
    }

    #[test]
    fn telegram_dir_is_denied_to_guards() {
        let _lock = crate::paths::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let data_dir = base.join("mini_harness");
        let telegram = data_dir.join("telegram");
        let ws = base.join("ws");
        std::fs::create_dir_all(&telegram).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let acl = telegram.join("acl.json");
        std::fs::write(&acl, "{}").unwrap();

        let _env = EnvGuard::set("XDG_DATA_HOME", &base);

        let forbidden = |err: anyhow::Error| {
            let msg = err.to_string();
            assert!(msg.contains("forbidden"), "unexpected error: {msg}");
        };
        let guard = WorkspaceGuard::new(ws.clone(), true).unwrap();
        forbidden(guard.resolve_existing(acl.to_str().unwrap()).unwrap_err());
        forbidden(guard.resolve_for_write(acl.to_str().unwrap()).unwrap_err());
        forbidden(
            guard
                .resolve_for_write(telegram.join("new.json").to_str().unwrap())
                .unwrap_err(),
        );
        forbidden(
            guard
                .ensure_within_scope(&acl, ScopeAccess::Read)
                .unwrap_err(),
        );
        std::fs::write(ws.join("notes.txt"), "ok").unwrap();
        assert!(guard.resolve_existing("notes.txt").is_ok());

        // Even when the workspace root is `<data>` itself, `<data>/telegram/acl.json` is denied.
        let data_guard = WorkspaceGuard::new(data_dir, true).unwrap();
        forbidden(
            data_guard
                .resolve_existing("telegram/acl.json")
                .unwrap_err(),
        );
        forbidden(WorkspaceGuard::new(telegram, false).err().unwrap());
    }

    #[test]
    fn guard_blocks_traversal_and_symlinks() {
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "top secret").unwrap();
        std::fs::write(ws.join("inside.txt"), "ok").unwrap();

        let guard = WorkspaceGuard::new(ws.clone(), false).unwrap();

        assert!(guard.resolve_existing("inside.txt").is_ok());
        assert!(guard.resolve_existing("../outside/secret.txt").is_err());
        assert!(
            guard
                .resolve_existing(outside.join("secret.txt").to_str().unwrap())
                .is_err()
        );

        // Traversal outside workspace must report escape even when target does not exist.
        let escape_err = guard
            .resolve_existing("../../../etc/nonexistent_mini_harness_test")
            .unwrap_err()
            .to_string();
        assert!(escape_err.contains("path escapes workspace root"));

        // Missing path inside workspace must report crisp "not found: <raw>" without raw os error.
        let missing_err = guard
            .resolve_existing("src/nope.rs")
            .unwrap_err()
            .to_string();
        assert_eq!(missing_err, "not found: src/nope.rs");

        // Non-existent traversal must be rejected.
        assert!(
            guard
                .resolve_for_write("missing/../../outside/evil.txt")
                .is_err()
        );
        assert!(
            guard
                .resolve_for_write("sub/../../outside/evil.txt")
                .is_err()
        );
        assert!(guard.resolve_for_write("missing/..").is_err());
        // Valid non-existent path inside workspace works, even via existing sub/..
        let valid_new = guard.resolve_for_write("sub/../newdir/file.txt").unwrap();
        assert_eq!(valid_new, guard.root().join("newdir/file.txt"));
        assert_eq!(guard.display_rel(&valid_new), "newdir/file.txt");
        assert_eq!(guard.display_rel(guard.root()), ".");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, ws.join("escape_link")).unwrap();
            std::os::unix::fs::symlink(outside.join("secret.txt"), ws.join("file_link")).unwrap();
            std::os::unix::fs::symlink(outside.join("nonexistent.txt"), ws.join("dangling_link"))
                .unwrap();

            assert!(guard.resolve_existing("file_link").is_err());
            assert!(guard.resolve_existing("escape_link/secret.txt").is_err());
            assert!(guard.resolve_for_write("escape_link/new.txt").is_err());
            assert!(guard.resolve_for_write("file_link").is_err());
            assert!(guard.resolve_for_write("dangling_link").is_err());
        }
    }

    #[test]
    fn guard_allow_outside_permits_external_paths() {
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("ext.txt"), "ext").unwrap();

        let guard = WorkspaceGuard::new(ws, true).unwrap();
        assert!(guard.allow_outside());
        assert!(guard.resolve_existing("../outside/ext.txt").is_ok());
        assert!(guard.resolve_for_write("../outside/new_ext.txt").is_ok());
    }

    #[tokio::test]
    async fn scope_grant_smoke() {
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let (ws, other) = (base.join("ws"), base.join("other"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(other.join(".git/hooks")).unwrap();
        std::fs::write(other.join("a.txt"), "one").unwrap();
        let guard = WorkspaceGuard::new(ws, false).unwrap();
        let spec = |id: &str, path: &Path, max_uses| ScopeGrantSpec {
            grant_id: id.into(),
            path: path.display().to_string(),
            access: ScopeAccess::Write,
            origin: GrantOrigin::Human,
            task_id: "t1".into(),
            ttl_secs: 60,
            max_uses,
        };
        let insert = |s: ScopeGrantSpec| guard.scope().insert(s.to_grant(Instant::now()).unwrap());
        assert!(insert(spec("root", &base, None)).is_err());
        assert!(insert(spec("hooks", &other.join(".git/hooks"), None)).is_err());
        insert(spec("once", &other, Some(1))).unwrap();

        // One edit call spends exactly one use.
        let target = other.join("a.txt").display().to_string();
        let args = serde_json::json!({"path": target, "old_text": "one", "new_text": "two"});
        let first = execute_core_tool(&guard, "edit", args).await;
        assert!(!first.is_error, "{}", first.output);
        assert!(guard.resolve_existing(&target).is_err());

        insert(spec("many", &other, None)).unwrap();
        assert!(guard.resolve_for_write(&target).is_ok());
        let hook = other.join(".git/hooks/pre-commit").display().to_string();
        assert!(guard.resolve_for_write(&hook).is_err());
        let child = guard.scope().attenuate(guard.root());
        assert!(child.is_subset(&other, ScopeAccess::Write));

        let shell = shell::ShellArgs {
            command: format!("cat {target}"),
            ..Default::default()
        };
        match shell::run_shell(&guard, shell).await {
            Ok(out) => assert!(out.contains("two") && out.contains("bwrap"), "{out}"),
            Err(err) => assert!(format!("{err:#}").contains("bwrap"), "{err:#}"),
        }

        guard.scope().end_task("t1");
        assert!(!guard.has_active_grants() && child.active_grants().is_empty());
        assert!(guard.resolve_existing(&target).is_err());
    }

    #[test]
    fn core_tool_schemas_cover_core_tools() {
        let schemas = core_tool_schemas();
        let names: Vec<&str> = schemas
            .iter()
            .filter_map(|s| s.get("name").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(names, ["ls", "read", "edit", "shell", "search"]);
    }

    #[test]
    fn content_hash_matches_fnv1a_64() {
        assert_eq!(content_hash(b""), "cbf29ce484222325");
        assert_eq!(content_hash(b"hello"), "a430d84680aabd0b");
        assert_eq!(content_hash(b"hello\n"), "a9bc80cca21f28b3");
        let mut h = ContentHasher::new();
        h.update(b"hel");
        h.update(b"lo\n");
        assert_eq!(h.finish(), content_hash(b"hello\n"));
    }

    // -----------------------------------------------------------------------------------------
    // ScopeSet security coverage
    // -----------------------------------------------------------------------------------------

    use GrantOrigin::{Human, Lease, Parent, Project};
    use ScopeAccess::{Read, Write};

    struct Fx {
        _tmp: tempfile::TempDir,
        base: PathBuf,
        ws: PathBuf,
        other: PathBuf,
    }

    fn fixture() -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let ws = base.join("ws");
        let other = base.join("other");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(other.join(".git/hooks")).unwrap();
        std::fs::write(other.join(".git/config"), "[core]\n").unwrap();
        std::fs::write(other.join(".git/hooks/pre-commit"), "#!/bin/sh\n").unwrap();
        std::fs::write(other.join("a.txt"), "a").unwrap();
        Fx {
            _tmp: tmp,
            base,
            ws,
            other,
        }
    }

    fn grant(
        id: &str,
        path: &Path,
        access: ScopeAccess,
        origin: GrantOrigin,
        task: &str,
        max_uses: Option<u32>,
    ) -> ScopeGrant {
        ScopeGrant {
            grant_id: id.into(),
            path: path.to_path_buf(),
            access,
            origin,
            task_id: task.into(),
            expires_at: Instant::now() + Duration::from_secs(60),
            max_uses,
            uses: 0,
        }
    }

    fn s(p: &Path) -> String {
        p.display().to_string()
    }

    #[test]
    fn scope_rejects_dangerous_paths_for_every_origin() {
        let fx = fixture();
        let guard = WorkspaceGuard::new(fx.ws.clone(), false).unwrap();
        let mut bad: Vec<(PathBuf, &str)> = vec![
            (PathBuf::from("/"), "filesystem root"),
            (PathBuf::from("other"), "relative path"),
            (fx.ws.join("..").join("other"), "`..` component"),
            (fx.base.join("missing"), "non-existent"),
            (fx.other.join(".git/hooks"), ".git/hooks"),
            (
                fx.other.join(".git/hooks/pre-commit"),
                "file below .git/hooks",
            ),
            (fx.other.join(".git/config"), ".git/config"),
        ];
        #[cfg(unix)]
        {
            let dir_link = fx.base.join("dir_link");
            let file_link = fx.base.join("file_link");
            std::os::unix::fs::symlink(&fx.other, &dir_link).unwrap();
            std::os::unix::fs::symlink(fx.other.join("a.txt"), &file_link).unwrap();
            bad.push((dir_link, "symlinked dir"));
            bad.push((file_link, "symlinked file"));
        }
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let home = PathBuf::from(home);
            if let Ok(canon) = std::fs::canonicalize(&home) {
                if let Some(parent) = canon.parent() {
                    bad.push((parent.to_path_buf(), "ancestor of $HOME"));
                }
                bad.push((canon, "$HOME"));
            }
            bad.push((home.join(".ssh"), "~/.ssh"));
            bad.push((home.join(".ssh/id_ed25519"), "~/.ssh key"));
            bad.push((home.join(".aws"), "~/.aws"));
        }
        let mut n = 0;
        for origin in [Parent, Project, Human, Lease] {
            for access in [Read, Write] {
                for (path, why) in &bad {
                    n += 1;
                    let got = guard.scope().insert(grant(
                        &format!("g{n}"),
                        path,
                        access,
                        origin,
                        "t1",
                        None,
                    ));
                    assert!(
                        got.is_err(),
                        "{why} ({origin:?}/{access:?}) must be rejected"
                    );
                }
            }
        }
        assert!(!guard.has_active_grants());

        // `$HOME` gets a dedicated, explicit error.
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
            && let Ok(canon) = std::fs::canonicalize(home)
        {
            let err = guard
                .scope()
                .insert(grant("home", &canon, Read, Human, "t1", None))
                .unwrap_err()
                .to_string();
            assert!(err.contains("$HOME"), "{err}");
        }
        let err = guard
            .scope()
            .insert(grant("slash", Path::new("/"), Read, Human, "t1", None))
            .unwrap_err()
            .to_string();
        assert!(err.contains("filesystem root"), "{err}");
    }

    #[test]
    fn scope_insert_rejects_malformed_grants() {
        let fx = fixture();
        let guard = WorkspaceGuard::new(fx.ws.clone(), false).unwrap();
        let scope = guard.scope();
        assert!(
            scope
                .insert(grant("", &fx.other, Read, Human, "t1", None))
                .is_err()
        );
        assert!(
            scope
                .insert(grant("g", &fx.other, Read, Human, "", None))
                .is_err()
        );
        assert!(
            scope
                .insert(grant("g", &fx.other, Read, Human, "t1", Some(0)))
                .is_err()
        );
        scope
            .insert(grant("g", &fx.other, Read, Human, "t1", None))
            .unwrap();
        assert!(
            scope
                .insert(grant("g", &fx.other, Write, Human, "t1", None))
                .is_err(),
            "duplicate grant id"
        );
        for i in 1..SCOPE_MAX_GRANTS {
            scope
                .insert(grant(
                    &format!("cap{i}"),
                    &fx.other,
                    Read,
                    Human,
                    "t1",
                    None,
                ))
                .unwrap();
        }
        assert!(
            scope
                .insert(grant("overflow", &fx.other, Read, Human, "t1", None))
                .is_err(),
            "grant count is capped"
        );
    }

    #[test]
    fn scope_l2_l3_cannot_cover_guard_root_but_l1_parent_can_widen() {
        let fx = fixture();
        let proj = fx.base.join("projA");
        let sub = proj.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(proj.join("shared.txt"), "s").unwrap();
        let shared = s(&proj.join("shared.txt"));

        let parent = WorkspaceGuard::new(proj.clone(), false).unwrap();
        for (i, origin) in [Project, Human, Lease].into_iter().enumerate() {
            for (j, path) in [&proj, &fx.base].into_iter().enumerate() {
                let got = parent.scope().insert(grant(
                    &format!("p{i}{j}"),
                    path,
                    Read,
                    origin,
                    "t",
                    None,
                ));
                assert!(got.is_err(), "{origin:?} grant on {path:?} covers the root");
            }
        }

        let child =
            WorkspaceGuard::with_scope(sub.clone(), false, parent.scope().attenuate(&sub)).unwrap();
        assert!(
            child.resolve_existing(&shared).is_err(),
            "child starts confined"
        );

        // L2/L3 grants may not cover the child's own root.
        for (i, origin) in [Project, Human, Lease].into_iter().enumerate() {
            let got = child
                .scope()
                .insert(grant(&format!("c{i}"), &proj, Read, origin, "t", None));
            assert!(got.is_err(), "{origin:?}");
        }
        // L1 can never reach above the parent's root.
        let err = child
            .scope()
            .insert(grant("up", &fx.base, Read, Parent, "t", None))
            .unwrap_err()
            .to_string();
        assert!(err.contains("ancestor of parent root"), "{err}");

        // L1 widening up to the parent's own root is allowed.
        child
            .scope()
            .insert(grant("l1", &proj, Read, Parent, "t", None))
            .unwrap();
        assert!(child.resolve_existing(&shared).is_ok());
        assert!(child.resolve_for_write(&shared).is_err(), "read grant only");
        // It never leaks back into the parent's set.
        assert!(!parent.has_active_grants());
        assert!(child.has_active_grants());

        // A grant registered before the root is refused when a guard tries to adopt it.
        let pre = ScopeSet::new();
        pre.insert(grant("pre", &proj, Read, Human, "t", None))
            .unwrap();
        assert!(WorkspaceGuard::with_scope(sub.clone(), false, pre).is_err());
    }

    #[test]
    fn attenuated_child_never_inherits_grants_covering_its_root() {
        let fx = fixture();
        let parent = WorkspaceGuard::new(fx.ws.clone(), false).unwrap();
        parent
            .scope()
            .insert(grant("other", &fx.other, Write, Human, "t1", None))
            .unwrap();
        let sub = fx.ws.join("sub");
        let child = parent.scope().attenuate(&sub);
        assert!(child.is_subset(&fx.other.join("a.txt"), Write));
        // A child-local grant is invisible to the parent.
        let third = fx.base.join("third");
        std::fs::create_dir_all(&third).unwrap();
        child
            .insert(grant("c-only", &third, Read, Human, "t1", None))
            .unwrap();
        assert!(child.is_subset(&third, Read));
        assert!(!parent.scope().is_subset(&third, Read));
        assert_eq!(child.active_grants().len(), 2);
        assert_eq!(parent.scope().active_grants().len(), 1);

        // A child rooted at (or below) a granted path does not inherit that grant.
        let at_grant = parent.scope().attenuate(&fx.other);
        assert!(at_grant.active_grants().is_empty());
        assert!(!at_grant.is_subset(&fx.other.join("a.txt"), Write));
        assert!(!at_grant.is_subset(&fx.other.join("a.txt"), Read));
    }

    #[test]
    fn scope_expiry_max_uses_and_end_task() {
        let fx = fixture();
        let guard = WorkspaceGuard::new(fx.ws.clone(), false).unwrap();
        let scope = guard.scope();
        let a = fx.other.join("a.txt");

        // Expired grants are inert and swept.
        let mut expired = grant("old", &fx.other, Read, Human, "t1", None);
        expired.expires_at = Instant::now();
        scope.insert(expired).unwrap();
        assert!(!guard.has_active_grants());
        assert!(!scope.allows(&a, Read));
        assert!(guard.resolve_existing(&s(&a)).is_err());
        scope.sweep_expired();
        // Swept, so the id is free again.
        scope
            .insert(grant("old", &fx.other, Read, Human, "t1", Some(2)))
            .unwrap();

        // Probing (is_subset) never spends a use; allows() does.
        for _ in 0..5 {
            assert!(scope.is_subset(&a, Read));
        }
        assert!(!scope.is_subset(&a, Write), "read grant never allows write");
        assert!(scope.allows(&a, Read));
        assert!(scope.allows(&a, Read));
        assert!(!scope.allows(&a, Read), "max_uses exhausted");
        assert!(!guard.has_active_grants());
        assert!(guard.resolve_existing(&s(&a)).is_err());

        // Wire TTLs are capped at SCOPE_GRANT_MAX_TTL_SECS; zero is invalid.
        let now = Instant::now();
        let mut spec = ScopeGrantSpec {
            grant_id: "wire".into(),
            path: s(&fx.other),
            access: Read,
            origin: Lease,
            task_id: "t2".into(),
            ttl_secs: 30 * 86_400,
            max_uses: None,
        };
        let g = spec.to_grant(now).unwrap();
        assert_eq!(
            g.expires_at,
            now + Duration::from_secs(SCOPE_GRANT_MAX_TTL_SECS)
        );
        assert_eq!(g.uses, 0);
        spec.ttl_secs = 0;
        assert!(spec.to_grant(now).is_err());

        // Unlimited grants are preferred so use-limited ones are not burnt needlessly.
        scope
            .insert(grant("limited", &fx.other, Read, Human, "t2", Some(1)))
            .unwrap();
        scope.insert(g).unwrap();
        for _ in 0..3 {
            assert!(scope.allows(&a, Read));
        }
        let limited = scope
            .active_grants()
            .into_iter()
            .find(|g| g.grant_id == "limited")
            .expect("limited grant still active");
        assert_eq!(limited.uses, 0);

        // end_task revokes exactly that task's grants, for children too.
        let third = fx.base.join("third");
        std::fs::create_dir_all(&third).unwrap();
        scope
            .insert(grant("t3", &third, Write, Project, "t3", None))
            .unwrap();
        let child = scope.attenuate(&fx.ws.join("sub"));
        assert_eq!(child.active_grants().len(), 3);
        scope.end_task("t2");
        assert!(!scope.allows(&a, Read));
        let left: Vec<String> = child
            .active_grants()
            .into_iter()
            .map(|g| g.grant_id)
            .collect();
        assert_eq!(left, vec!["t3".to_string()]);
        scope.end_task("t3");
        assert!(!guard.has_active_grants());
        assert!(child.active_grants().is_empty());
        assert!(!child.is_subset(&third, Read));
    }

    #[test]
    fn write_grant_still_protects_git_hooks_and_config() {
        let fx = fixture();
        let guard = WorkspaceGuard::new(fx.ws.clone(), false).unwrap();
        guard
            .scope()
            .insert(grant("w", &fx.other, Write, Human, "t1", None))
            .unwrap();
        assert!(guard.resolve_for_write(&s(&fx.other.join("a.txt"))).is_ok());
        assert!(
            guard
                .resolve_for_write(&s(&fx.other.join("new.txt")))
                .is_ok()
        );
        for target in [
            ".git/config",
            ".git/hooks/pre-commit",
            ".git/hooks/post-checkout",
            ".git/hooks/nested/x",
        ] {
            let raw = s(&fx.other.join(target));
            assert!(guard.resolve_for_write(&raw).is_err(), "write to {target}");
        }
        // Reading them is fine.
        assert!(
            guard
                .resolve_existing(&s(&fx.other.join(".git/config")))
                .is_ok()
        );
    }

    #[test]
    fn shell_bind_list_is_sorted_deduped_and_consumes_uses() {
        let fx = fixture();
        let guard = WorkspaceGuard::new(fx.ws.clone(), false).unwrap();
        let third = fx.base.join("third");
        let fourth = fx.base.join("fourth");
        let inner = fx.other.join("inner");
        let swap = fx.base.join("swap");
        for d in [&third, &fourth, &inner, &swap] {
            std::fs::create_dir_all(d).unwrap();
        }
        let scope = guard.scope();
        scope
            .insert(grant("w-other", &fx.other, Write, Human, "t", None))
            .unwrap();
        scope
            .insert(grant("r-inner", &inner, Read, Human, "t", None))
            .unwrap();
        scope
            .insert(grant("r-third", &third, Read, Project, "t", None))
            .unwrap();
        scope
            .insert(grant("in-root", &fx.ws.join("sub"), Read, Human, "t", None))
            .unwrap();
        scope
            .insert(grant("once", &fourth, Read, Lease, "t", Some(1)))
            .unwrap();
        scope
            .insert(grant("swap", &swap, Write, Human, "t", None))
            .unwrap();
        #[cfg(unix)]
        {
            // Swapped for a symlink after the grant: must not be bound.
            std::fs::remove_dir(&swap).unwrap();
            std::os::unix::fs::symlink(&fx.other, &swap).unwrap();
        }

        let binds = scope.take_shell_binds(guard.root());
        let mut expected = vec![
            (fourth.clone(), Read),
            (fx.other.clone(), Write),
            (third.clone(), Read),
        ];
        if !cfg!(unix) {
            expected.insert(2, (swap.clone(), Write));
        }
        assert_eq!(binds, expected);
        // The use-limited grant was spent by the first sandbox.
        let binds = scope.take_shell_binds(guard.root());
        assert!(!binds.iter().any(|(p, _)| *p == fourth));
        assert!(binds.contains(&(fx.other.clone(), Write)));

        scope.end_task("t");
        assert!(scope.take_shell_binds(guard.root()).is_empty());
        assert!(!guard.has_active_grants());
    }

    const SKILL_TARGETS: &[&str] = &[
        ".mini_harness/skills/x/SKILL.md",
        ".mini_harness/manager/skills/x/SKILL.md",
    ];

    #[test]
    fn write_grant_never_covers_skill_directories() {
        let fx = fixture();
        let guard = WorkspaceGuard::new(fx.ws.clone(), false).unwrap();
        guard
            .scope()
            .insert(grant("w", &fx.other, Write, Human, "t1", None))
            .unwrap();
        for target in SKILL_TARGETS {
            let raw = s(&fx.other.join(target));
            assert!(guard.resolve_for_write(&raw).is_err(), "new {target}");
        }
        // Same for files that already exist; reading them stays allowed.
        for target in SKILL_TARGETS {
            let path = fx.other.join(target);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "x").unwrap();
            assert!(guard.resolve_for_write(&s(&path)).is_err(), "{target}");
            assert!(guard.resolve_existing(&s(&path)).is_ok(), "{target}");
        }
    }

    /// The agent's own workspace is where repo skills live, so the refusal must hold there too,
    /// not only for paths reached through a scope grant.
    #[test]
    fn workspace_root_writes_into_skill_directories_are_refused() {
        let fx = fixture();
        let guard = WorkspaceGuard::new(fx.ws.clone(), false).unwrap();
        for target in SKILL_TARGETS {
            assert!(
                guard.resolve_for_write(target).is_err(),
                "new file accepted: {target}"
            );
            let path = fx.ws.join(target);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "x").unwrap();
            assert!(
                guard.resolve_for_write(target).is_err(),
                "overwrite accepted: {target}"
            );
        }
        #[cfg(unix)]
        {
            // An innocently named alias must not get around the check.
            std::os::unix::fs::symlink(fx.ws.join(".mini_harness/skills"), fx.ws.join("notes"))
                .unwrap();
            assert!(guard.resolve_for_write("notes/y/SKILL.md").is_err());
        }
        // Neighbouring paths stay writable.
        assert!(
            guard
                .resolve_for_write(".mini_harness/designs/d.md")
                .is_ok()
        );
        assert!(guard.resolve_for_write("skills/x/SKILL.md").is_ok());
    }

    fn net_grant(session: &str) -> NetGrant {
        NetGrant {
            project_id: "p".into(),
            session_id: session.into(),
            expires_at: Instant::now() + Duration::from_secs(60),
            approved_by: "admin".into(),
            request_id: [1; 16],
        }
    }

    #[test]
    fn net_grant_needs_ask_policy_and_off_revokes_it() {
        let scope = ScopeSet::new();
        assert_eq!(scope.net_policy(), NetPolicy::Off);
        assert_eq!(scope.podman_policy(), PodmanPolicy::Off);
        assert!(scope.grant_net(net_grant("s")).is_err());

        scope.set_net_policy(NetPolicy::Ask);
        assert_eq!(scope.net_mode("s"), NetMode::None);
        scope.grant_net(net_grant("s")).unwrap();
        assert_eq!(scope.net_mode("s"), NetMode::UserNet);
        assert_eq!(scope.net_mode("other"), NetMode::None);
        assert!(scope.net_remaining("s").is_some_and(|d| d.as_secs() <= 60));
        assert_eq!(scope.current_net().0, NetMode::None, "no bound session");
        scope.bind_net_session("s");
        assert_eq!(scope.current_net().0, NetMode::UserNet);

        scope.set_net_policy(NetPolicy::Off);
        assert_eq!(scope.net_mode("s"), NetMode::None);
        // The old grant must not come back with the policy.
        scope.set_net_policy(NetPolicy::Ask);
        assert_eq!(scope.net_mode("s"), NetMode::None);
        assert!(scope.net_remaining("s").is_none());

        scope.grant_net(net_grant("s")).unwrap();
        scope.revoke_net();
        assert_eq!(scope.net_mode("s"), NetMode::None);
    }

    #[test]
    fn child_scope_does_not_inherit_net_grants_and_cannot_widen_policy() {
        let fx = fixture();
        let parent = ScopeSet::new();
        parent.set_net_policy(NetPolicy::Ask);
        parent.grant_net(net_grant("s")).unwrap();
        parent.bind_net_session("s");
        let child = parent.attenuate(&fx.ws);
        assert_eq!(child.net_policy(), NetPolicy::Ask);
        assert_eq!(child.net_mode("s"), NetMode::None);
        assert_eq!(child.current_net().0, NetMode::None);

        // A child's own grant dies with a parent revocation and does not revive.
        child.grant_net(net_grant("c")).unwrap();
        assert_eq!(child.net_mode("c"), NetMode::UserNet);
        assert_eq!(parent.net_mode("c"), NetMode::None);
        parent.set_net_policy(NetPolicy::Off);
        parent.set_net_policy(NetPolicy::Ask);
        assert_eq!(child.net_mode("c"), NetMode::None);

        parent.set_net_policy(NetPolicy::Off);
        child.set_net_policy(NetPolicy::On);
        assert_eq!(child.net_policy(), NetPolicy::Off);
        child.set_podman_policy(PodmanPolicy::On);
        assert_eq!(child.podman_policy(), PodmanPolicy::Off);

        parent.set_podman_limits(&PodmanLimits {
            max_pids: 64,
            ..Default::default()
        });
        child.set_podman_limits(&PodmanLimits::default());
        assert_eq!(child.podman_limits().max_pids, 64);
    }

    #[test]
    fn telegram_group_is_opt_in_only() {
        assert_eq!(ToolGroup::Telegram.tools(), &["telegram"]);
        for toolset in [
            Toolset::Worker,
            Toolset::ReadOnly,
            Toolset::DesignReview,
            Toolset::DesignEdit,
            Toolset::Admin,
            Toolset::Cli,
            Toolset::Interactive,
            Toolset::All,
        ] {
            assert!(
                !toolset.groups().contains(&ToolGroup::Telegram),
                "{toolset}"
            );
            assert!(!toolset.tool_names().contains(&"telegram"), "{toolset}");
            assert!(
                !toolset.harness_tools().iter().any(|t| t == "telegram"),
                "{toolset}"
            );
        }
        assert!(!HARNESS_TOOL_NAMES.contains(&"telegram"));
        assert_eq!(parse_tool_spec("@telegram").unwrap(), vec!["telegram"]);
        assert!(parse_harness_tool_spec("@telegram").is_err());
    }
}
