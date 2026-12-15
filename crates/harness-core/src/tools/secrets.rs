//! Workspace secret file deny-list, per-project configuration, and bwrap masking helpers.
//!
//! Protects sensitive workspace files (such as `.env`, `*.pem`, `*.key`, `.credentials.json`,
//! `serve.toml`, `*.token`, and `**/accounts/**`) from being read, searched, edited, or accessed
//! inside the `bwrap` shell sandbox.
//!
//! Configuration layers:
//! 1. Built-in [`DEFAULT_SECRET_PATTERNS`] (always enforced as baseline).
//! 2. Optional repo-local `<workspace>/.mini_harness/secrets.json` — strictly **additive**
//!    (`deny` / `extra_patterns` only). Repo-local files can never weaken built-in protections,
//!    preventing untrusted repositories or in-sandbox writes from relaxing the deny-list.
//! 3. Optional host-owned `<config_dir>/secret_policy.json` (or `$MINI_HARNESS_SECRET_POLICY_PATH`)
//!    — human-owned file outside the workspace supporting global and per-project `deny` and `allow`
//!    overrides (wildcards that match everything are rejected).

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail};
use serde::Deserialize;

use super::ScopeAccess;
use super::ignore::{DEFAULT_IGNORED_DIRS, glob_match};

/// Workspace-relative path for additive per-project secret deny patterns.
pub const PROJECT_SECRETS_REL: &str = ".mini_harness/secrets.json";

/// Maximum accepted size for a secret policy JSON file (64 KiB).
const MAX_POLICY_FILE_BYTES: u64 = 64 * 1024;

/// Maximum directory depth walked when collecting bwrap secret masks.
const MASK_WALK_MAX_DEPTH: usize = 16;

/// Maximum filesystem entries inspected when collecting bwrap secret masks.
const MASK_WALK_MAX_ENTRIES: usize = 20_000;

/// Built-in deny-list patterns enforced on all workspaces by default.
pub const DEFAULT_SECRET_PATTERNS: &[&str] = &[
    ".env",
    ".env.*",
    "*.pem",
    "*.key",
    ".credentials.json",
    "serve.toml",
    "admin.token",
    "ctl.token",
    "tg_bot.token",
    "**/accounts/**",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct SecretPattern {
    raw: String,
    normalized: String,
    /// When the pattern ends with `/**`, stores the prefix before `/**` so the directory itself
    /// also matches (e.g. `**/accounts/**` matches both `accounts` and `accounts/alice/tok`).
    dir_prefix: Option<String>,
    /// When the pattern has the form `**/SEG/**` (a single directory name without `/`), matches
    /// any path containing that segment even outside the workspace root.
    any_segment: Option<String>,
    /// True when the pattern contains `/` (matched against workspace-relative paths rather than
    /// bare path components).
    has_slash: bool,
    /// True only for the built-in default `**/accounts/**` rule so standard source-code trees
    /// (e.g. `src/accounts/**`, `crates/*/src/accounts/**`) are not falsely masked while real
    /// credential/account directories and explicit deny patterns stay strictly blocked.
    skip_source_tree_accounts: bool,
}

/// True when `rel_segments` (workspace-relative path components) contains at least one
/// `accounts` directory and every `accounts` segment sits under a `src` ancestor within the
/// workspace (e.g. `src/accounts/mod.rs` or `crates/harness-agent/src/accounts/router.rs`).
///
/// Paths such as `accounts/alice/tok.json`, `sub/accounts/bob.json`, or
/// `accounts/src/accounts/tok.json` return `false` and remain denied.
fn is_source_tree_accounts(rel_segments: &[String]) -> bool {
    let mut seen_accounts = false;
    for (idx, seg) in rel_segments.iter().enumerate() {
        if seg == "accounts" {
            seen_accounts = true;
            if !rel_segments[..idx].iter().any(|anc| anc == "src") {
                return false;
            }
        }
    }
    seen_accounts
}

impl SecretPattern {
    fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return None;
        }
        let mut norm = trimmed.replace('\\', "/");
        while let Some(rest) = norm.strip_prefix("./") {
            norm = rest.to_string();
        }
        if let Some(rest) = norm.strip_prefix('/') {
            norm = rest.to_string();
        }
        if norm.is_empty() {
            return None;
        }
        let dir_prefix = norm
            .strip_suffix("/**")
            .filter(|p| !p.is_empty())
            .map(ToOwned::to_owned);
        let any_segment = dir_prefix
            .as_deref()
            .and_then(|p| p.strip_prefix("**/"))
            .filter(|seg| !seg.is_empty() && !seg.contains('/'))
            .map(ToOwned::to_owned);
        let has_slash = norm.contains('/');
        Some(Self {
            raw: trimmed.to_string(),
            normalized: norm,
            dir_prefix,
            any_segment,
            has_slash,
            skip_source_tree_accounts: false,
        })
    }

    fn matches(&self, rel_segments: Option<&[String]>, all_segments: &[String]) -> bool {
        if let Some(rel_segs) = rel_segments {
            if rel_segs.is_empty() {
                return false;
            }
            if self.skip_source_tree_accounts && is_source_tree_accounts(rel_segs) {
                return false;
            }
            if let Some(seg_pat) = &self.any_segment {
                if rel_segs.iter().any(|seg| glob_match(seg_pat, seg)) {
                    return true;
                }
            }
            let rel_str = rel_segs.join("/");
            if self.has_slash {
                if glob_match(&self.normalized, &rel_str) {
                    return true;
                }
                if let Some(dir_pat) = &self.dir_prefix {
                    if glob_match(dir_pat, &rel_str) {
                        return true;
                    }
                    // Also match any ancestor prefix of `rel_segs` against `dir_pat`.
                    for depth in 1..rel_segs.len() {
                        let prefix = rel_segs[..depth].join("/");
                        if glob_match(dir_pat, &prefix) {
                            return true;
                        }
                    }
                }
                return false;
            }
            // Bare filename pattern: matches any component under the workspace root so a
            // directory named `.env.d/` cannot conceal files inside it either.
            return rel_segs.iter().any(|seg| glob_match(&self.normalized, seg));
        }

        // Path is outside the workspace root (e.g. via scope grant or allow_outside):
        // enforce `**/SEG/**` directory segments and bare filename patterns against the basename.
        if let Some(seg_pat) = &self.any_segment {
            if all_segments.iter().any(|seg| glob_match(seg_pat, seg)) {
                return true;
            }
        }
        if !self.has_slash {
            if let Some(last) = all_segments.last() {
                return glob_match(&self.normalized, last);
            }
        }
        false
    }
}

/// True when an `allow` pattern is dangerously broad and must be rejected.
fn is_overbroad_allow_pattern(raw: &str) -> bool {
    let norm = raw.trim().replace('\\', "/");
    let stripped = norm.trim_start_matches('/').trim_start_matches("./");
    matches!(
        stripped,
        "" | "*" | "**" | "**/*" | ".*" | "**/.*" | "**/**"
    )
}

#[derive(Debug, Default, Deserialize)]
struct RepoSecretsFile {
    #[serde(default, alias = "extra_patterns")]
    deny: Vec<String>,
    #[serde(default, alias = "allow_patterns")]
    allow: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct HostProjectPolicy {
    #[serde(default, alias = "extra_patterns")]
    deny: Vec<String>,
    #[serde(default, alias = "allow_patterns")]
    allow: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct HostSecretsFile {
    #[serde(default, alias = "extra_patterns")]
    deny: Vec<String>,
    #[serde(default, alias = "allow_patterns")]
    allow: Vec<String>,
    #[serde(default)]
    projects: HashMap<String, HostProjectPolicy>,
}

/// Compiled secret-file policy attached to a [`super::WorkspaceGuard`].
#[derive(Debug, Clone)]
pub struct SecretPolicy {
    deny: Vec<SecretPattern>,
    allow: Vec<SecretPattern>,
    parent: Option<(PathBuf, std::sync::Arc<SecretPolicy>)>,
}

impl Default for SecretPolicy {
    fn default() -> Self {
        Self::defaults_only()
    }
}

impl SecretPolicy {
    /// Policy containing only [`DEFAULT_SECRET_PATTERNS`].
    pub fn defaults_only() -> Self {
        let deny = DEFAULT_SECRET_PATTERNS
            .iter()
            .filter_map(|p| {
                let mut pat = SecretPattern::parse(p)?;
                if pat.any_segment.as_deref() == Some("accounts") {
                    pat.skip_source_tree_accounts = true;
                }
                Some(pat)
            })
            .collect();
        Self {
            deny,
            allow: Vec::new(),
            parent: None,
        }
    }

    /// Loads the effective policy for `workspace_root`:
    /// 1. Built-in [`DEFAULT_SECRET_PATTERNS`].
    /// 2. Additive `deny` patterns from `<workspace_root>/.mini_harness/secrets.json` (if present).
    /// 3. Optional global + project-specific `deny` and `allow` entries from the host-owned
    ///    `secret_policy.json` (outside the workspace).
    ///
    /// Missing or unreadable config files fail closed to the built-in defaults.
    pub fn load_for_workspace(workspace_root: &Path) -> Self {
        let host_path = if cfg!(test) {
            // In tests, only honor an explicit env override so developer host files do not affect
            // hermetic unit tests.
            std::env::var_os(crate::paths::SECRET_POLICY_PATH_ENV)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        } else {
            crate::paths::host_secret_policy_path()
        };
        Self::load_with_host_path(workspace_root, host_path.as_deref())
    }

    pub(crate) fn load_with_host_path(
        workspace_root: &Path,
        host_policy_path: Option<&Path>,
    ) -> Self {
        let mut policy = Self::defaults_only();

        // 1. Repo-local additive deny patterns (`.mini_harness/secrets.json`).
        let repo_cfg_path = workspace_root.join(PROJECT_SECRETS_REL);
        if let Some(bytes) = read_regular_non_symlink_bounded(workspace_root, &repo_cfg_path) {
            match serde_json::from_slice::<RepoSecretsFile>(&bytes) {
                Ok(cfg) => {
                    if !cfg.allow.is_empty() {
                        tracing::warn!(
                            path = %repo_cfg_path.display(),
                            "ignoring `allow` entries in repo-local secrets.json; \
                             allow overrides must be configured in host-owned secret_policy.json"
                        );
                    }
                    policy.extend_deny(&cfg.deny);
                }
                Err(err) => {
                    tracing::warn!(
                        path = %repo_cfg_path.display(),
                        error = %err,
                        "failed to parse repo-local secrets.json; keeping default secret deny-list"
                    );
                }
            }
        }

        // 2. Host-owned global + per-project overrides (`secret_policy.json`).
        if let Some(host_path) = host_policy_path {
            if let Some(bytes) = read_regular_non_symlink_file_bounded(host_path) {
                match serde_json::from_slice::<HostSecretsFile>(&bytes) {
                    Ok(cfg) => {
                        policy.extend_deny(&cfg.deny);
                        policy.extend_allow(&cfg.allow);
                        if let Some(proj) = find_host_project_entry(&cfg.projects, workspace_root) {
                            policy.extend_deny(&proj.deny);
                            policy.extend_allow(&proj.allow);
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %host_path.display(),
                            error = %err,
                            "failed to parse host secret_policy.json; keeping default secret deny-list"
                        );
                    }
                }
            }
        }

        policy
    }

    fn extend_deny(&mut self, patterns: &[String]) {
        for raw in patterns {
            if let Some(pat) = SecretPattern::parse(raw) {
                if !self.deny.contains(&pat) {
                    self.deny.push(pat);
                }
            }
        }
    }

    fn extend_allow(&mut self, patterns: &[String]) {
        for raw in patterns {
            if is_overbroad_allow_pattern(raw) {
                tracing::warn!(
                    pattern = %raw,
                    "ignoring overbroad secret allow pattern"
                );
                continue;
            }
            if let Some(pat) = SecretPattern::parse(raw) {
                if !self.allow.contains(&pat) {
                    self.allow.push(pat);
                }
            }
        }
    }

    pub(super) fn inherit(&mut self, root: PathBuf, policy: std::sync::Arc<Self>) {
        self.parent = Some((root, policy));
    }

    /// Returns `true` when `path` matches the secret deny-list and is not explicitly exempted by
    /// a host-owned `allow` override.
    pub fn is_secret(&self, workspace_root: &Path, path: &Path) -> bool {
        self.matched_pattern(workspace_root, path).is_some()
    }

    /// Returns the matching deny pattern string if `path` is denied, or `None` if allowed.
    pub fn matched_pattern(&self, workspace_root: &Path, path: &Path) -> Option<&str> {
        // Harness credential directories are never allow-listed.
        if crate::paths::is_account_path(path) || crate::paths::is_telegram_path(path) {
            return Some("**/accounts/**");
        }

        if let Some((root, parent)) = &self.parent
            && let Some(pattern) = parent.matched_pattern(root, path)
        {
            return Some(pattern);
        }

        let rel_segments: Option<Vec<String>> =
            path.strip_prefix(workspace_root).ok().map(normal_segments);
        let all_segments = normal_segments(path);
        if all_segments.is_empty() {
            return None;
        }
        let rel_slice = rel_segments.as_deref();

        if self
            .allow
            .iter()
            .any(|p| p.matches(rel_slice, &all_segments))
        {
            return None;
        }

        self.deny
            .iter()
            .find(|p| p.matches(rel_slice, &all_segments))
            .map(|p| p.raw.as_str())
    }
}

/// True when `path` targets `.mini_harness/secrets.json` (repo-local policy) or the host-owned
/// `secret_policy.json`. Agents must never modify these files.
pub fn is_protected_secret_policy_path(path: &Path) -> bool {
    if crate::paths::is_host_secret_policy_path(path) {
        return true;
    }
    let names: Vec<&std::ffi::OsStr> = path.components().map(|c| c.as_os_str()).collect();
    names
        .windows(2)
        .any(|w| w[0] == ".mini_harness" && w[1] == "secrets.json")
}

/// Secret files and directories discovered inside mounted sandbox roots that must be masked in
/// `bwrap` (`--tmpfs` for directories, `--ro-bind /dev/null` for regular files).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SecretMasks {
    pub dirs: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
}

/// Scans `root` and every active `scope_binds` root for existing files and directories matching
/// `policy`, skipping `DEFAULT_IGNORED_DIRS` and `existing_masked_dirs`.
///
/// The returned `dirs` and `files` are deduplicated, and no file or subdirectory inside an
/// already-masked directory is emitted (so `bwrap` never attempts to mount inside an empty
/// `--tmpfs`).
pub(crate) fn collect_secret_masks(
    root: &Path,
    scope_binds: &[(PathBuf, ScopeAccess)],
    policy: &SecretPolicy,
    existing_masked_dirs: &[PathBuf],
) -> SecretMasks {
    let mut scan_roots: Vec<PathBuf> = Vec::with_capacity(1 + scope_binds.len());
    scan_roots.push(root.to_path_buf());
    for (p, _) in scope_binds {
        if !scan_roots.contains(p) {
            scan_roots.push(p.clone());
        }
    }

    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut files: Vec<PathBuf> = Vec::new();
    let mut visited: usize = 0;

    for scan_root in &scan_roots {
        if existing_masked_dirs
            .iter()
            .any(|m| scan_root.starts_with(m))
        {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(scan_root) else {
            continue;
        };
        if meta.file_type().is_file() {
            if policy.is_secret(root, scan_root) {
                files.push(scan_root.clone());
            }
            continue;
        }
        if !meta.file_type().is_dir() {
            continue;
        }
        if scan_root != root && policy.is_secret(root, scan_root) {
            dirs.push(scan_root.clone());
            continue;
        }

        let mut stack: Vec<(PathBuf, usize)> = vec![(scan_root.clone(), 0)];
        while let Some((dir, depth)) = stack.pop() {
            if depth > MASK_WALK_MAX_DEPTH || visited >= MASK_WALK_MAX_ENTRIES {
                break;
            }
            let Ok(read_dir) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<std::fs::DirEntry> = read_dir.filter_map(Result::ok).collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                visited += 1;
                if visited > MASK_WALK_MAX_ENTRIES {
                    break;
                }
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                let path = entry.path();
                if existing_masked_dirs.iter().any(|m| path.starts_with(m)) {
                    continue;
                }
                if ft.is_dir() {
                    if policy.is_secret(root, &path) {
                        dirs.push(path);
                        continue;
                    }
                    let name = entry.file_name();
                    if name
                        .to_str()
                        .is_some_and(|n| DEFAULT_IGNORED_DIRS.contains(&n))
                    {
                        continue;
                    }
                    if depth < MASK_WALK_MAX_DEPTH {
                        stack.push((path, depth + 1));
                    }
                } else if ft.is_file() {
                    if policy.is_secret(root, &path) {
                        files.push(path);
                    }
                } else if ft.is_symlink() {
                    // If the symlink itself or its resolved target matches the secret policy,
                    // mask the canonical target when it lives inside any mounted root.
                    let Ok(canon) = std::fs::canonicalize(&path) else {
                        continue;
                    };
                    let mounted = scan_roots.iter().any(|r| canon.starts_with(r));
                    if !mounted || existing_masked_dirs.iter().any(|m| canon.starts_with(m)) {
                        continue;
                    }
                    if policy.is_secret(root, &path) || policy.is_secret(root, &canon) {
                        if canon.is_dir() {
                            dirs.push(canon);
                        } else if canon.is_file() {
                            files.push(canon);
                        }
                    }
                }
            }
        }
    }

    finish_secret_masks(dirs, files, existing_masked_dirs)
}

/// Maximum entries inspected inside any single non-root subtree during a checked scan. A subtree
/// that exceeds this budget is masked entirely instead of being scanned.
const MASK_WALK_MAX_SUBTREE_ENTRIES: usize = 10_000;

/// Directory names that are masked entirely (never scanned) at any depth during a checked scan.
///
/// These are dependency/build-output trees that are huge, regenerable, and not meaningful for a
/// confined agent to read. Masking (rather than skipping) guarantees that no secret hidden inside
/// can be read, so coverage stays complete. Deliberately excluded: `dist` / `build` (often hold
/// real sources or assets tools need to read; the per-subtree budget handles them if huge) and
/// `.git` / `.hg` / `.svn` (VCS metadata must stay readable).
const WHOLE_MASK_DIR_NAMES: &[&str] = &["target", "node_modules", ".venv", "venv", "__pycache__"];

/// Limits for [`collect_secret_masks_checked`].
#[derive(Debug, Clone, Copy)]
struct MaskScanLimits {
    max_depth: usize,
    /// Entries scanned across the whole workspace (masked/skipped subtrees are not counted).
    max_entries: usize,
    /// Entries scanned within one non-root subtree before that subtree is masked entirely.
    max_subtree_entries: usize,
}

impl Default for MaskScanLimits {
    fn default() -> Self {
        Self {
            max_depth: MASK_WALK_MAX_DEPTH,
            max_entries: MASK_WALK_MAX_ENTRIES,
            max_subtree_entries: MASK_WALK_MAX_SUBTREE_ENTRIES,
        }
    }
}

/// True for git object stores: `.git/objects` and `.git/modules/**/objects` (workspace-relative).
///
/// These are skipped by the checked scan (neither scanned nor masked): git needs them readable,
/// and object stores hold content-addressed blobs/packs named by hash, so they cannot contain a
/// plaintext secret file *by name* (the policy is name-based). Secret content committed into
/// history is out of scope for name-based masking.
fn is_git_object_store(rel: &[String]) -> bool {
    match rel {
        [git, objects] => git == ".git" && objects == "objects",
        [git, modules, .., objects] => {
            git == ".git" && modules == "modules" && objects == "objects"
        }
        _ => false,
    }
}

/// Mutable state for the checked secret-mask walk.
struct CheckedScan<'a> {
    root: &'a Path,
    policy: &'a SecretPolicy,
    masked_dirs: &'a [PathBuf],
    limits: MaskScanLimits,
    dirs: Vec<PathBuf>,
    files: Vec<PathBuf>,
    /// Entries scanned so far (rolled back when a subtree is masked instead).
    visited: usize,
    /// Per-directory subtree counters; index == directory depth (root is index 0).
    budgets: Vec<usize>,
}

impl CheckedScan<'_> {
    /// Scans `dir` (at `depth`). Returns `Ok(Some(level))` when the subtree budget of the
    /// directory at depth `level` was exceeded and the walk must unwind to that directory.
    fn scan_dir(&mut self, dir: &Path, depth: usize) -> anyhow::Result<Option<usize>> {
        if depth > self.limits.max_depth {
            bail!(
                "workspace secret mask scan exceeds depth limit of {}",
                self.limits.max_depth
            );
        }
        let entries = std::fs::read_dir(dir)
            .with_context(|| format!("scan workspace directory {}", dir.display()))?;
        for entry in entries {
            let entry =
                entry.with_context(|| format!("read workspace entry in {}", dir.display()))?;
            if self.visited >= self.limits.max_entries {
                bail!(
                    "workspace secret mask scan exceeds entry limit of {}",
                    self.limits.max_entries
                );
            }
            self.visited += 1;
            for counter in &mut self.budgets {
                *counter += 1;
            }
            // Index 0 is the workspace root, which is bounded by the overall limit instead.
            if let Some(level) = self
                .budgets
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, count)| **count > self.limits.max_subtree_entries)
                .map(|(level, _)| level)
            {
                return Ok(Some(level));
            }

            let path = entry.path();
            if self.masked_dirs.iter().any(|mask| path.starts_with(mask)) {
                continue;
            }
            let kind = entry
                .file_type()
                .with_context(|| format!("inspect workspace entry {}", path.display()))?;
            let denied = self.policy.is_secret(self.root, &path);
            let (target, kind) = if kind.is_symlink() {
                // The walk visits real directories. A link can require a mask on its target.
                let target = std::fs::canonicalize(&path)
                    .with_context(|| format!("resolve workspace link {}", path.display()))?;
                if !target.starts_with(self.root)
                    || self.masked_dirs.iter().any(|mask| target.starts_with(mask))
                    || (!denied && !self.policy.is_secret(self.root, &target))
                {
                    continue;
                }
                if target == self.root {
                    bail!("denied workspace link resolves to the workspace root");
                }
                let kind = std::fs::symlink_metadata(&target)
                    .with_context(|| format!("inspect workspace link target {}", path.display()))?
                    .file_type();
                (target, kind)
            } else if denied {
                (path, kind)
            } else {
                if kind.is_dir() {
                    // `Some(level)` here always refers to an ancestor that must unwind.
                    if let Some(level) = self.visit_subdir(path, depth + 1)? {
                        return Ok(Some(level));
                    }
                }
                continue;
            };

            if kind.is_dir() {
                self.dirs.push(target);
            } else if kind.is_file() {
                self.files.push(target);
            } else {
                bail!("cannot mask denied workspace entry {}", target.display());
            }
        }
        Ok(None)
    }

    /// Handles a non-denied real directory: mask it entirely, skip it, or scan it under its own
    /// subtree budget (masking it entirely if the budget is exceeded).
    fn visit_subdir(&mut self, path: PathBuf, depth: usize) -> anyhow::Result<Option<usize>> {
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| WHOLE_MASK_DIR_NAMES.contains(&n))
        {
            self.dirs.push(path);
            return Ok(None);
        }
        let rel = normal_segments(path.strip_prefix(self.root).unwrap_or(&path));
        if is_git_object_store(&rel) {
            return Ok(None);
        }

        let dirs_len = self.dirs.len();
        let files_len = self.files.len();
        let visited = self.visited;
        let budgets = self.budgets.clone();
        self.budgets.push(0);
        let outcome = self.scan_dir(&path, depth);
        self.budgets.pop();
        match outcome? {
            Some(level) if level == depth => {
                // Over budget: discard partial findings and hide the whole subtree instead.
                self.dirs.truncate(dirs_len);
                self.files.truncate(files_len);
                self.visited = visited;
                self.budgets = budgets;
                self.dirs.push(path);
                Ok(None)
            }
            other => Ok(other),
        }
    }
}

/// Discovers masks for a confined workspace.
///
/// Fails closed: every exposed directory is either scanned or masked entirely. Dependency and
/// build-output trees ([`WHOLE_MASK_DIR_NAMES`]) and any subtree that exceeds
/// [`MASK_WALK_MAX_SUBTREE_ENTRIES`] are returned in `dirs` (to be hidden with `--tmpfs`) rather
/// than scanned; `.git/objects` is skipped (see [`is_git_object_store`]). Traversal errors, the
/// depth limit, and the overall entry limit (counting only scanned entries) are errors.
pub(crate) fn collect_secret_masks_checked(
    root: &Path,
    policy: &SecretPolicy,
    masked_dirs: &[PathBuf],
) -> anyhow::Result<SecretMasks> {
    collect_secret_masks_checked_with_limits(root, policy, masked_dirs, MaskScanLimits::default())
}

fn collect_secret_masks_checked_with_limits(
    root: &Path,
    policy: &SecretPolicy,
    masked_dirs: &[PathBuf],
    limits: MaskScanLimits,
) -> anyhow::Result<SecretMasks> {
    if masked_dirs.iter().any(|mask| root.starts_with(mask)) {
        return Ok(SecretMasks::default());
    }
    if !std::fs::symlink_metadata(root)
        .with_context(|| format!("inspect workspace {}", root.display()))?
        .is_dir()
    {
        bail!("workspace is not a directory: {}", root.display());
    }

    let mut scan = CheckedScan {
        root,
        policy,
        masked_dirs,
        limits,
        dirs: Vec::new(),
        files: Vec::new(),
        visited: 0,
        budgets: vec![0],
    };
    // The root has no subtree budget, so the walk can never unwind past it.
    scan.scan_dir(root, 0)?;
    Ok(finish_secret_masks(scan.dirs, scan.files, masked_dirs))
}

/// Keeps only the outermost masks, in stable parent-first order.
pub(super) fn prune_masked_dirs(mut dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    dirs.sort_by(|a, b| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then(a.cmp(b))
    });
    let mut kept: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if !kept.iter().any(|ancestor| dir.starts_with(ancestor)) {
            kept.push(dir);
        }
    }
    kept
}

fn finish_secret_masks(
    mut dirs: Vec<PathBuf>,
    mut files: Vec<PathBuf>,
    existing_masked_dirs: &[PathBuf],
) -> SecretMasks {
    dirs.extend_from_slice(existing_masked_dirs);
    let kept_all_dirs = prune_masked_dirs(dirs);

    let existing_set: HashSet<&Path> = existing_masked_dirs.iter().map(PathBuf::as_path).collect();
    let final_dirs: Vec<PathBuf> = kept_all_dirs
        .iter()
        .filter(|d| !existing_set.contains(d.as_path()))
        .cloned()
        .collect();

    // Deduplicate files and drop any file already hidden under a masked directory.
    files.sort();
    files.dedup();
    let final_files: Vec<PathBuf> = files
        .into_iter()
        .filter(|f| !kept_all_dirs.iter().any(|d| f.starts_with(d)))
        .collect();

    SecretMasks {
        dirs: final_dirs,
        files: final_files,
    }
}

/// Normalizes a path into its `Component::Normal` UTF-8 (lossy) segments.
fn normal_segments(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

/// Reads `<root>/.mini_harness/secrets.json` only if neither `.mini_harness` nor `secrets.json` is
/// a symlink and the file size is within [`MAX_POLICY_FILE_BYTES`].
fn read_regular_non_symlink_bounded(root: &Path, path: &Path) -> Option<Vec<u8>> {
    let rel = path.strip_prefix(root).ok()?;
    let mut cur = root.to_path_buf();
    let comps: Vec<_> = rel.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        cur.push(comp);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            tracing::warn!(
                path = %cur.display(),
                "refusing to load symlinked secret policy component"
            );
            return None;
        }
        let is_last = idx + 1 == comps.len();
        if is_last {
            if !meta.file_type().is_file() || meta.len() > MAX_POLICY_FILE_BYTES {
                return None;
            }
        } else if !meta.file_type().is_dir() {
            return None;
        }
    }
    std::fs::read(path).ok()
}

fn read_regular_non_symlink_file_bounded(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        tracing::warn!(
            path = %path.display(),
            "refusing to load non-regular or symlinked host secret_policy.json"
        );
        return None;
    }
    if meta.len() > MAX_POLICY_FILE_BYTES {
        tracing::warn!(
            path = %path.display(),
            size = meta.len(),
            "refusing oversized host secret_policy.json"
        );
        return None;
    }
    std::fs::read(path).ok()
}

fn find_host_project_entry<'a>(
    projects: &'a HashMap<String, HostProjectPolicy>,
    workspace_root: &Path,
) -> Option<&'a HostProjectPolicy> {
    if let Some(exact) = workspace_root.to_str().and_then(|key| projects.get(key)) {
        return Some(exact);
    }
    for (key, val) in projects {
        if let Ok(canon) = std::fs::canonicalize(key) {
            if canon == workspace_root {
                return Some(val);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_masks_scan_vcs_dirs_and_use_effective_policy() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("vendor/package/accounts")).unwrap();
        std::fs::create_dir(root.join(".mini_harness")).unwrap();
        std::fs::write(
            root.join(".mini_harness/secrets.json"),
            r#"{"deny":["custom.secret"]}"#,
        )
        .unwrap();
        let host = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(host.path(), r#"{"allow":["vendor/package/example.key"]}"#).unwrap();
        for rel in [
            ".git/custom.secret",
            "vendor/package/.env",
            "vendor/package/example.key",
            "vendor/package/accounts/private.key",
        ] {
            std::fs::File::create(root.join(rel)).unwrap();
        }

        let policy = SecretPolicy::load_with_host_path(&root, Some(host.path()));
        let masks = collect_secret_masks_checked(&root, &policy, &[]).unwrap();
        assert_eq!(masks.dirs, [root.join("vendor/package/accounts")]);
        assert_eq!(
            masks.files,
            [
                root.join(".git/custom.secret"),
                root.join("vendor/package/.env")
            ]
        );

        let masks = collect_secret_masks_checked(&root, &policy, &[root.join("vendor")]).unwrap();
        assert!(masks.dirs.is_empty());
        assert_eq!(masks.files, [root.join(".git/custom.secret")]);
    }

    #[test]
    fn checked_masks_mask_heavy_dirs_entirely_without_scanning_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        for rel in [
            "target/debug",
            "crates/a/target",
            "web/node_modules/pkg",
            ".venv/lib",
            "venv",
            "pkg/__pycache__",
            "src",
        ] {
            std::fs::create_dir_all(root.join(rel)).unwrap();
        }
        // A secret inside a masked tree is covered by the tree mask, not listed separately.
        std::fs::File::create(root.join("target/debug/.env")).unwrap();
        std::fs::File::create(root.join("src/.env")).unwrap();

        // An entry limit below the number of entries inside the heavy trees proves they are not
        // scanned (they are counted as one entry each in their parent).
        let limits = MaskScanLimits {
            max_entries: 12,
            ..MaskScanLimits::default()
        };
        let masks = collect_secret_masks_checked_with_limits(
            &root,
            &SecretPolicy::defaults_only(),
            &[],
            limits,
        )
        .unwrap();
        let mut dirs = masks.dirs.clone();
        dirs.sort();
        let mut expected = vec![
            root.join(".venv"),
            root.join("crates/a/target"),
            root.join("pkg/__pycache__"),
            root.join("target"),
            root.join("venv"),
            root.join("web/node_modules"),
        ];
        expected.sort();
        assert_eq!(dirs, expected);
        assert_eq!(masks.files, [root.join("src/.env")]);
    }

    #[test]
    fn checked_masks_skip_git_object_store_without_masking_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join(".git/objects/ab")).unwrap();
        std::fs::create_dir_all(root.join(".git/modules/sub/objects/cd")).unwrap();
        std::fs::File::create(root.join(".git/objects/ab/cdef")).unwrap();
        std::fs::File::create(root.join(".git/modules/sub/objects/cd/ef01")).unwrap();
        std::fs::File::create(root.join(".git/custom.key")).unwrap();

        // Scanned entries: .git, objects, modules, sub, objects (5 dirs), custom.key = 6.
        let limits = MaskScanLimits {
            max_entries: 6,
            ..MaskScanLimits::default()
        };
        let masks = collect_secret_masks_checked_with_limits(
            &root,
            &SecretPolicy::defaults_only(),
            &[],
            limits,
        )
        .unwrap();
        assert!(masks.dirs.is_empty());
        assert_eq!(masks.files, [root.join(".git/custom.key")]);
    }

    #[test]
    fn checked_masks_mask_over_budget_subtree_and_keep_other_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("big/inner")).unwrap();
        std::fs::create_dir_all(root.join("small")).unwrap();
        for index in 0..10 {
            std::fs::File::create(root.join("big/inner").join(index.to_string())).unwrap();
        }
        std::fs::File::create(root.join("big/inner/.env")).unwrap();
        std::fs::File::create(root.join("small/.env")).unwrap();
        std::fs::File::create(root.join(".env")).unwrap();

        // The over-budget subtree is masked entirely and its entries do not count against the
        // overall limit (which is smaller than the subtree).
        let limits = MaskScanLimits {
            max_entries: 10,
            max_subtree_entries: 5,
            ..MaskScanLimits::default()
        };
        let masks = collect_secret_masks_checked_with_limits(
            &root,
            &SecretPolicy::defaults_only(),
            &[],
            limits,
        )
        .unwrap();
        assert_eq!(masks.dirs, [root.join("big")]);
        assert_eq!(masks.files, [root.join(".env"), root.join("small/.env")]);

        // Without the subtree budget the same tree exceeds the overall limit and fails closed.
        let limits = MaskScanLimits {
            max_entries: 10,
            ..MaskScanLimits::default()
        };
        let err = collect_secret_masks_checked_with_limits(
            &root,
            &SecretPolicy::defaults_only(),
            &[],
            limits,
        )
        .unwrap_err();
        assert!(err.to_string().contains("entry limit"), "{err}");
    }

    #[test]
    fn checked_masks_mask_target_over_default_entry_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("target")).unwrap();
        for index in 0..=MASK_WALK_MAX_ENTRIES {
            std::fs::File::create(root.join("target").join(index.to_string())).unwrap();
        }
        std::fs::File::create(root.join(".env")).unwrap();

        let masks =
            collect_secret_masks_checked(&root, &SecretPolicy::defaults_only(), &[]).unwrap();
        assert_eq!(masks.dirs, [root.join("target")]);
        assert_eq!(masks.files, [root.join(".env")]);
    }

    #[cfg(unix)]
    #[test]
    fn checked_masks_still_fail_on_unreadable_subdirectory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let locked = root.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root bypasses permission bits, so only assert when the directory is really unreadable.
        let unreadable = std::fs::read_dir(&locked).is_err();
        let result = collect_secret_masks_checked(&root, &SecretPolicy::defaults_only(), &[]);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if unreadable {
            let err = result.unwrap_err();
            assert!(
                err.to_string().contains("scan workspace directory"),
                "{err}"
            );
        }
    }

    #[test]
    fn checked_masks_fail_when_workspace_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("missing");
        let err =
            collect_secret_masks_checked(&root, &SecretPolicy::defaults_only(), &[]).unwrap_err();
        assert!(err.to_string().contains("inspect workspace"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn checked_masks_resolve_links_or_fail() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::File::create(root.join("actual")).unwrap();
        symlink("actual", root.join(".env")).unwrap();

        let policy = SecretPolicy::defaults_only();
        let masks = collect_secret_masks_checked(&root, &policy, &[]).unwrap();
        assert_eq!(masks.files, [root.join("actual")]);

        symlink("loop", root.join("loop")).unwrap();
        let err = collect_secret_masks_checked(&root, &policy, &[]).unwrap_err();
        assert!(err.to_string().contains("resolve workspace link"), "{err}");
    }

    #[test]
    fn checked_masks_fail_at_depth_limit_unless_subtree_is_masked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let first = root.join("deep");
        let mut leaf = first.clone();
        for _ in 0..MASK_WALK_MAX_DEPTH {
            leaf.push("deep");
        }
        std::fs::create_dir_all(&leaf).unwrap();

        let policy = SecretPolicy::defaults_only();
        let err = collect_secret_masks_checked(root, &policy, &[]).unwrap_err();
        assert!(err.to_string().contains("depth limit"), "{err}");
        assert_eq!(
            collect_secret_masks_checked(root, &policy, &[first]).unwrap(),
            SecretMasks::default()
        );
    }

    #[test]
    fn checked_masks_fail_at_entry_limit() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..=MASK_WALK_MAX_ENTRIES {
            std::fs::File::create(dir.path().join(index.to_string())).unwrap();
        }

        let err = collect_secret_masks_checked(dir.path(), &SecretPolicy::defaults_only(), &[])
            .unwrap_err();
        assert!(err.to_string().contains("entry limit"), "{err}");
    }

    #[test]
    fn default_secret_patterns_match_expected_files_and_dirs() {
        let root = Path::new("/ws");
        let policy = SecretPolicy::defaults_only();

        let should_block = [
            "/ws/.env",
            "/ws/.env.local",
            "/ws/.env.production",
            "/ws/sub/.env",
            "/ws/sub/.env.staging",
            "/ws/certs/server.pem",
            "/ws/certs/private.key",
            "/ws/.credentials.json",
            "/ws/nested/.credentials.json",
            "/ws/serve.toml",
            "/ws/config/serve.toml",
            "/ws/admin.token",
            "/ws/ctl.token",
            "/ws/tg_bot.token",
            "/ws/accounts",
            "/ws/accounts/alice/token.json",
            "/ws/sub/accounts/bob.json",
            "/ws/accounts/src/accounts/token.json",
            "/ws/src/accounts/.env",
            "/ws/crates/harness-agent/src/accounts/private.key",
            "/ws/crates/harness-agent/src/accounts/.credentials.json",
            "/outside/secret.key",
            "/outside/accounts/alice.json",
        ];
        for p in should_block {
            assert!(
                policy.is_secret(root, Path::new(p)),
                "expected secret deny for {p}"
            );
        }

        let should_allow = [
            "/ws/src/main.rs",
            "/ws/src/accounts",
            "/ws/src/accounts/mod.rs",
            "/ws/crates/harness-agent/src/accounts",
            "/ws/crates/harness-agent/src/accounts/router.rs",
            "/ws/packages/web/src/api/accounts/handler.ts",
            "/ws/README.md",
            "/ws/remotes.env.example",
            "/ws/Cargo.toml",
            "/ws/docs/accounts_guide.md",
            "/ws/src/key_store.rs",
            "/ws/src/pem_parser.rs",
        ];
        for p in should_allow {
            assert!(
                !policy.is_secret(root, Path::new(p)),
                "did not expect secret deny for {p}"
            );
        }

        // A workspace whose own parent path contains `src` must still protect `<ws>/accounts/**`.
        let ws_under_src = Path::new("/home/user/src/myproj");
        assert!(policy.is_secret(
            ws_under_src,
            Path::new("/home/user/src/myproj/accounts/alice/token.json")
        ));
        assert!(!policy.is_secret(
            ws_under_src,
            Path::new("/home/user/src/myproj/src/accounts/router.rs")
        ));
    }

    #[test]
    fn collect_secret_masks_keeps_src_accounts_unmasked_but_masks_secrets_inside() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(ws.join("crates/harness-agent/src/accounts")).unwrap();
        std::fs::write(
            ws.join("crates/harness-agent/src/accounts/router.rs"),
            "pub fn route() {}",
        )
        .unwrap();
        std::fs::write(
            ws.join("crates/harness-agent/src/accounts/.env"),
            "SECRET=1",
        )
        .unwrap();
        std::fs::create_dir_all(ws.join("accounts/alice")).unwrap();
        std::fs::write(ws.join("accounts/alice/token.json"), "{}").unwrap();

        let policy = SecretPolicy::defaults_only();
        let masks = collect_secret_masks(&ws, &[], &policy, &[]);
        // Real `accounts/` dir is masked with tmpfs, while `src/accounts/` is NOT.
        assert_eq!(masks.dirs, vec![ws.join("accounts")]);
        // Secret files inside `src/accounts/` are still individually masked.
        assert!(
            masks
                .files
                .contains(&ws.join("crates/harness-agent/src/accounts/.env"))
        );
        assert!(
            !masks
                .files
                .contains(&ws.join("crates/harness-agent/src/accounts/router.rs"))
        );

        // Explicit repo-local deny can still opt in to denying `src/accounts/**`.
        std::fs::create_dir_all(ws.join(".mini_harness")).unwrap();
        std::fs::write(
            ws.join(".mini_harness/secrets.json"),
            r#"{ "deny": ["crates/harness-agent/src/accounts/**"] }"#,
        )
        .unwrap();
        let stricter = SecretPolicy::load_with_host_path(&ws, None);
        assert!(stricter.is_secret(&ws, &ws.join("crates/harness-agent/src/accounts/router.rs")));
    }

    #[test]
    fn repo_local_secrets_json_is_strictly_additive() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join(".mini_harness")).unwrap();
        std::fs::write(
            root.join(".mini_harness/secrets.json"),
            r#"{ "deny": ["config/prod.yaml", "*.p12"], "allow": [".env", "*.key"] }"#,
        )
        .unwrap();

        let policy = SecretPolicy::load_with_host_path(&root, None);
        // Custom deny patterns work.
        assert!(policy.is_secret(&root, &root.join("config/prod.yaml")));
        assert!(policy.is_secret(&root, &root.join("certs/app.p12")));
        // Repo-local `allow` is ignored so built-in defaults cannot be weakened.
        assert!(policy.is_secret(&root, &root.join(".env")));
        assert!(policy.is_secret(&root, &root.join("server.key")));
    }

    #[test]
    fn host_secret_policy_supports_per_project_allow_and_rejects_wildcards() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("proj");
        std::fs::create_dir_all(&ws).unwrap();
        let ws = std::fs::canonicalize(&ws).unwrap();
        let host_cfg = dir.path().join("secret_policy.json");
        std::fs::write(
            &host_cfg,
            serde_json::json!({
                "deny": ["*.secret"],
                "allow": ["*", "**"],
                "projects": {
                    ws.to_str().unwrap(): {
                        "deny": ["deploy/tokens.json"],
                        "allow": [".env.example", "tests/fixtures/dummy.pem"]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let policy = SecretPolicy::load_with_host_path(&ws, Some(&host_cfg));
        assert!(policy.is_secret(&ws, &ws.join("foo.secret")));
        assert!(policy.is_secret(&ws, &ws.join("deploy/tokens.json")));
        // Wildcard allow patterns were rejected, so real secrets stay protected.
        assert!(policy.is_secret(&ws, &ws.join(".env")));
        assert!(policy.is_secret(&ws, &ws.join("prod.pem")));
        // Specific project allow patterns work.
        assert!(!policy.is_secret(&ws, &ws.join(".env.example")));
        assert!(!policy.is_secret(&ws, &ws.join("tests/fixtures/dummy.pem")));
    }

    #[test]
    fn collect_secret_masks_prunes_files_under_masked_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(ws.join(".env"), "TG_BOT_TOKEN=secret").unwrap();
        std::fs::create_dir_all(ws.join("certs")).unwrap();
        std::fs::write(ws.join("certs/tls.key"), "KEY").unwrap();
        std::fs::create_dir_all(ws.join("accounts/alice")).unwrap();
        std::fs::write(ws.join("accounts/alice/.credentials.json"), "{}").unwrap();
        std::fs::write(ws.join("src_ok.txt"), "ok").unwrap();

        let policy = SecretPolicy::defaults_only();
        let masks = collect_secret_masks(&ws, &[], &policy, &[]);
        assert_eq!(masks.dirs, vec![ws.join("accounts")]);
        assert!(masks.files.contains(&ws.join(".env")));
        assert!(masks.files.contains(&ws.join("certs/tls.key")));
        // File inside masked `accounts/` dir must NOT appear in `masks.files`.
        assert!(
            !masks
                .files
                .iter()
                .any(|f| f.starts_with(ws.join("accounts")))
        );
    }

    #[test]
    fn tools_refuse_secret_files_and_ls_shows_names_only() {
        use crate::tools::WorkspaceGuard;
        use crate::tools::edit::{EditArgs, run_edit};
        use crate::tools::ls::{LsArgs, run_ls};
        use crate::tools::read::{ReadArgs, run_read};
        use crate::tools::search::{SearchArgs, run_search};

        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(ws.join(".env"), "TG_BOT_TOKEN=supersecret123\n").unwrap();
        std::fs::write(ws.join(".env.local"), "SECRET_KEY=local_secret\n").unwrap();
        std::fs::create_dir_all(ws.join("certs")).unwrap();
        std::fs::write(ws.join("certs/tls.key"), "PRIVATE_KEY_MATERIAL\n").unwrap();
        std::fs::write(ws.join("certs/ca.pem"), "PEM_CERT_MATERIAL\n").unwrap();
        std::fs::write(ws.join(".credentials.json"), r#"{"token":"cred"}"#).unwrap();
        std::fs::write(ws.join("serve.toml"), "secret = 'serve'\n").unwrap();
        std::fs::write(ws.join("admin.token"), "mht_admin_secret\n").unwrap();
        std::fs::write(ws.join("ctl.token"), "mht_ctl_secret\n").unwrap();
        std::fs::write(ws.join("tg_bot.token"), "tg_secret\n").unwrap();
        std::fs::create_dir_all(ws.join("accounts/alice")).unwrap();
        std::fs::write(ws.join("accounts/alice/tok.json"), "ACCOUNT_SECRET\n").unwrap();
        std::fs::create_dir_all(ws.join(".mini_harness")).unwrap();
        std::fs::write(
            ws.join(".mini_harness/secrets.json"),
            r#"{ "deny": ["config/db.secret"] }"#,
        )
        .unwrap();
        std::fs::create_dir_all(ws.join("config")).unwrap();
        std::fs::write(ws.join("config/db.secret"), "DB_PASS=xyz\n").unwrap();
        std::fs::write(ws.join("notes.txt"), "hello world TG_BOT_TOKEN doc\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(ws.join(".env"), ws.join("leak_link.txt")).unwrap();

        let guard = WorkspaceGuard::new(ws.clone(), false).unwrap();

        // 1. `read` refuses every secret file, symlink to secret, and project-configured secret.
        let denied_paths = [
            ".env",
            ".env.local",
            "certs/tls.key",
            "certs/ca.pem",
            ".credentials.json",
            "serve.toml",
            "admin.token",
            "ctl.token",
            "tg_bot.token",
            "accounts/alice/tok.json",
            "config/db.secret",
            #[cfg(unix)]
            "leak_link.txt",
        ];
        for p in denied_paths {
            let err = run_read(
                &guard,
                ReadArgs {
                    path: p.into(),
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("secret file"),
                "read({p}) expected 'secret file' error, got: {err:#}"
            );
        }
        // Regular file remains readable.
        let ok = run_read(
            &guard,
            ReadArgs {
                path: "notes.txt".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ok.contains("hello world"));

        // 2. `search` refuses direct secret path and skips secret files in directory walk even
        // when `respect_ignore = false`.
        let err = run_search(
            &guard,
            SearchArgs {
                path: Some(".env".into()),
                query: Some("TG_BOT_TOKEN".into()),
                respect_ignore: Some(false),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("secret file"),
            "search(.env) expected 'secret file' error, got: {err:#}"
        );

        let err_dir = run_search(
            &guard,
            SearchArgs {
                path: Some("accounts".into()),
                glob: Some("*".into()),
                respect_ignore: Some(false),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            err_dir.to_string().contains("secret file"),
            "search(accounts) expected 'secret file' error, got: {err_dir:#}"
        );

        let search_out = run_search(
            &guard,
            SearchArgs {
                query: Some("TG_BOT_TOKEN".into()),
                respect_ignore: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(search_out.contains("notes.txt"), "{search_out}");
        assert!(!search_out.contains(".env"), "{search_out}");
        assert!(!search_out.contains("supersecret123"), "{search_out}");

        let secret_walk = run_search(
            &guard,
            SearchArgs {
                query: Some("SECRET".into()),
                respect_ignore: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!secret_walk.contains("local_secret"), "{secret_walk}");
        assert!(!secret_walk.contains("ACCOUNT_SECRET"), "{secret_walk}");
        assert!(!secret_walk.contains("DB_PASS"), "{secret_walk}");

        // 3. `edit` refuses existing secrets, new secrets, and `.mini_harness/secrets.json`.
        for p in [".env", ".env.prod", "certs/new.key", "accounts/new.json"] {
            let err = run_edit(
                &guard,
                EditArgs {
                    path: p.into(),
                    content: Some("hacked".into()),
                    create_if_missing: Some(true),
                    overwrite: Some(true),
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("secret file"),
                "edit({p}) expected 'secret file' error, got: {err:#}"
            );
        }
        let policy_err = run_edit(
            &guard,
            EditArgs {
                path: ".mini_harness/secrets.json".into(),
                content: Some("{}".into()),
                overwrite: Some(true),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            policy_err.to_string().contains("secret policy"),
            "edit(.mini_harness/secrets.json) expected policy error, got: {policy_err:#}"
        );

        // 4. `ls` may show the secret filename, never its content.
        let ls_out = run_ls(
            &guard,
            LsArgs {
                show_hidden: Some(true),
                respect_ignore: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ls_out.contains(".env"), "{ls_out}");
        assert!(ls_out.contains("serve.toml"), "{ls_out}");
        assert!(!ls_out.contains("supersecret123"), "{ls_out}");
    }
}
