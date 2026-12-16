//! Named provider accounts: a private registry, one home directory per account, routing and usage.

mod chatgpt;
mod isolation;
mod launch;
mod router;
#[cfg(test)]
mod tests;
mod usage;
mod weight;

pub use isolation::*;
pub use launch::*;
pub use router::*;
#[cfg(test)]
pub(crate) use usage::seed_quota;
pub use usage::*;
pub use weight::*;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::config::BackendPreset;

const REGISTRY_VERSION: u32 = 1;
const REGISTRY_FILE: &str = "registry.json";
const STATE_FILE: &str = "state.json";
const USAGE_FILE: &str = "usage.json";
/// Cached provider quota snapshots (percentages, reset times and labels only; no secrets).
pub(super) const QUOTA_FILE: &str = "quota.json";
const LOCK_FILE: &str = ".lock";
/// Priority given to new accounts; lower runs first.
pub const DEFAULT_PRIORITY: i32 = 100;
/// Accepted priority values.
pub const PRIORITY_RANGE: std::ops::RangeInclusive<i32> = 0..=9999;

pub(super) fn default_priority() -> i32 {
    DEFAULT_PRIORITY
}

/// Fails unless `priority` lies within [`PRIORITY_RANGE`].
pub fn validate_priority(priority: i32) -> anyhow::Result<()> {
    if !PRIORITY_RANGE.contains(&priority) {
        bail!(
            "priority {priority} is out of range ({}..={})",
            PRIORITY_RANGE.start(),
            PRIORITY_RANGE.end()
        );
    }
    Ok(())
}
const RESERVED_NAMES: [&str; 3] = ["default", "tag", "all"];
const MAX_NAME_LEN: usize = 32;
const MAX_TAGS: usize = 16;

/// Provider family an account belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum AccountBackend {
    Claude,
    Agy,
    Chatgpt,
}

impl AccountBackend {
    /// Account family for a backend preset; `None` when accounts do not apply to it.
    pub fn from_preset(preset: BackendPreset) -> Option<Self> {
        match preset {
            BackendPreset::Claude | BackendPreset::ClaudeAdapter => Some(Self::Claude),
            BackendPreset::Agy | BackendPreset::Gemini => Some(Self::Agy),
            BackendPreset::Codex => Some(Self::Chatgpt),
            BackendPreset::OpenCode | BackendPreset::Custom => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::Chatgpt => "chatgpt",
        }
    }

    /// Maximum age of cached quota snapshots before a pre-launch refresh is triggered.
    pub fn quota_max_age(self) -> std::time::Duration {
        match self {
            Self::Claude | Self::Chatgpt => std::time::Duration::from_secs(120),
            Self::Agy => std::time::Duration::from_secs(300),
        }
    }

    /// Whether adding an account of this family requires local interactive device login
    /// (and therefore cannot be completed remotely, e.g. via Telegram).
    pub fn requires_local_device_login(self) -> bool {
        matches!(self, Self::Chatgpt)
    }
}

/// One registered account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub name: String,
    pub backend: AccountBackend,
    #[serde(default)]
    pub tags: BTreeSet<String>,
    pub enabled: bool,
    pub created_at: u64,
    /// Selection order; lower is preferred. Old registries without the field load as 100.
    #[serde(default = "default_priority")]
    pub priority: i32,
}

/// Account as shown to users, with its cooldown if one is active.
#[derive(Debug, Clone, Serialize)]
pub struct AccountSummary {
    pub name: String,
    pub backend: AccountBackend,
    pub tags: BTreeSet<String>,
    pub enabled: bool,
    pub cooldown_until: Option<u64>,
    pub priority: i32,
}

/// Bound cache-affinity entry kept in `state.json` for `cache_robin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AffinityEntry {
    pub account: String,
    pub last_used_at: u64,
}

/// Mutable runtime state kept in `state.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct State {
    /// Session id to account name, oldest first.
    pub(super) sessions: Vec<(String, String)>,
    /// Rotation counter per account family label.
    pub(super) round_robin: BTreeMap<String, u64>,
    /// Account name to unix time at which it may be used again.
    pub(super) cooldowns: BTreeMap<String, u64>,
    /// Per-(account, quota-group) cooldowns (`"<account>:<group>"` -> unix time), e.g. agy's
    /// independent `gemini` and `claude/gpt` buckets.
    #[serde(default)]
    pub(super) model_cooldowns: BTreeMap<String, u64>,
    /// Affinity key to sticky account binding and last-used unix timestamp.
    #[serde(default)]
    pub(super) affinity: BTreeMap<String, AffinityEntry>,
}

impl State {
    /// Active cooldown for display/summaries: max of account-wide and any per-group cooldown.
    pub(super) fn effective_summary_cooldown(&self, account: &str, now: u64) -> Option<u64> {
        let prefix = format!("{account}:");
        let account_cd = self.cooldowns.get(account).copied().filter(|&u| u > now);
        let group_cd = self
            .model_cooldowns
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(_, &u)| u)
            .filter(|&u| u > now)
            .max();
        match (account_cd, group_cd) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Registry {
    version: u32,
    accounts: Vec<Account>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            version: REGISTRY_VERSION,
            accounts: Vec::new(),
        }
    }
}

/// Root directory holding the registry, runtime files and account homes.
#[derive(Debug, Clone)]
pub struct AccountStore {
    root: PathBuf,
}

#[cfg(test)]
tokio::task_local! {
    /// Per-task accounts directory override used by unit tests to stay hermetic.
    pub(crate) static TEST_ACCOUNTS_DIR: Option<PathBuf>;
}

impl AccountStore {
    pub fn open_default() -> anyhow::Result<Self> {
        #[cfg(test)]
        if let Ok(Some(dir)) = TEST_ACCOUNTS_DIR.try_with(Clone::clone) {
            let root =
                std::path::absolute(dir).context("cannot resolve the test accounts directory")?;
            return Ok(Self::open(root));
        }
        let root = harness_core::paths::accounts_dir()
            .context("cannot locate the accounts directory (HOME is unset)")?;
        let root = std::path::absolute(root).context("cannot resolve the accounts directory")?;
        Ok(Self::open(root))
    }

    /// Opens the host account store in production, or the task-local `TEST_ACCOUNTS_DIR` in unit
    /// tests; refuses to touch the host store when `TEST_ACCOUNTS_DIR` is unset under `cfg!(test)`.
    pub fn open_for_runtime() -> anyhow::Result<Self> {
        #[cfg(test)]
        {
            if let Ok(Some(dir)) = TEST_ACCOUNTS_DIR.try_with(Clone::clone) {
                let root = std::path::absolute(dir)
                    .context("cannot resolve the test accounts directory")?;
                return Ok(Self::open(root));
            }
            bail!("host account store is disabled in unit tests");
        }
        #[cfg(not(test))]
        {
            Self::open_default()
        }
    }

    pub fn open(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Home directory of an account (`<root>/<name>`).
    pub fn home(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    pub fn list(&self) -> anyhow::Result<Vec<Account>> {
        Ok(self.registry()?.accounts)
    }

    pub fn get(&self, name: &str) -> anyhow::Result<Option<Account>> {
        Ok(self.list()?.into_iter().find(|a| a.name == name))
    }

    /// Registers a new, disabled account and creates its private home directory.
    pub fn add(
        &self,
        name: &str,
        backend: AccountBackend,
        tags: BTreeSet<String>,
    ) -> anyhow::Result<Account> {
        validate_name(name)?;
        validate_tags(&tags)?;
        let _guard = self.lock()?;
        let mut registry = self.registry()?;
        if registry.accounts.iter().any(|a| a.name == name) {
            bail!("account `{name}` already exists");
        }
        let home = self.home(name);
        if fs::symlink_metadata(&home).is_ok() {
            bail!("`{}` already exists", home.display());
        }
        create_private_dir(&home)
            .with_context(|| format!("failed to create `{}`", home.display()))?;
        let codex_home = (backend == AccountBackend::Chatgpt).then(|| home.join("codex"));
        if let Some(ref codex_home) = codex_home
            && let Err(err) = create_private_dir(codex_home)
                .with_context(|| format!("failed to create `{}`", codex_home.display()))
        {
            let _ = fs::remove_dir(&home);
            return Err(err);
        }
        let account = Account {
            name: name.to_string(),
            backend,
            tags,
            enabled: false,
            created_at: now_secs(),
            priority: DEFAULT_PRIORITY,
        };
        registry.accounts.push(account.clone());
        if let Err(err) = self.save(REGISTRY_FILE, &registry) {
            if let Some(ref codex_home) = codex_home {
                let _ = fs::remove_dir(codex_home);
            }
            let _ = fs::remove_dir(&home);
            return Err(err);
        }
        Ok(account)
    }

    pub fn set_enabled(&self, name: &str, on: bool) -> anyhow::Result<()> {
        let _guard = self.lock()?;
        let mut registry = self.registry()?;
        let account = registry
            .accounts
            .iter_mut()
            .find(|a| a.name == name)
            .with_context(|| format!("unknown account `{name}`"))?;
        account.enabled = on;
        self.save(REGISTRY_FILE, &registry)
    }

    pub fn set_tags(&self, name: &str, tags: BTreeSet<String>) -> anyhow::Result<()> {
        validate_tags(&tags)?;
        let _guard = self.lock()?;
        let mut registry = self.registry()?;
        let account = registry
            .accounts
            .iter_mut()
            .find(|a| a.name == name)
            .with_context(|| format!("unknown account `{name}`"))?;
        account.tags = tags;
        self.save(REGISTRY_FILE, &registry)
    }

    /// Sets the selection priority of an account (lower is preferred).
    pub fn set_priority(&self, name: &str, priority: i32) -> anyhow::Result<()> {
        validate_priority(priority)?;
        let _guard = self.lock()?;
        let mut registry = self.registry()?;
        let account = registry
            .accounts
            .iter_mut()
            .find(|a| a.name == name)
            .with_context(|| format!("unknown account `{name}`"))?;
        account.priority = priority;
        self.save(REGISTRY_FILE, &registry)
    }

    /// Unregisters an account and deletes its home. Session bindings are kept so that resuming
    /// a removed account's session fails instead of silently using another account.
    pub fn remove(&self, name: &str) -> anyhow::Result<()> {
        validate_name(name)?;
        let _guard = self.lock()?;
        let mut registry = self.registry()?;
        let before = registry.accounts.len();
        registry.accounts.retain(|a| a.name != name);
        if registry.accounts.len() == before {
            bail!("unknown account `{name}`");
        }
        self.save(REGISTRY_FILE, &registry)?;
        remove_home(&self.home(name))?;
        let mut state: State = self.load(STATE_FILE)?;
        state.cooldowns.remove(name);
        let group_prefix = format!("{name}:");
        state
            .model_cooldowns
            .retain(|k, _| !k.starts_with(&group_prefix));
        state.affinity.retain(|_, entry| entry.account != name);
        self.save(STATE_FILE, &state)?;
        usage::forget_usage(self, name)
    }

    /// Accounts with their cooldown, if one is still active.
    pub fn summaries(&self) -> anyhow::Result<Vec<AccountSummary>> {
        let now = now_secs();
        let state: State = self.load(STATE_FILE)?;
        Ok(self
            .list()?
            .into_iter()
            .map(|account| {
                let cooldown_until = state.effective_summary_cooldown(&account.name, now);
                AccountSummary {
                    name: account.name,
                    backend: account.backend,
                    tags: account.tags,
                    enabled: account.enabled,
                    cooldown_until,
                    priority: account.priority,
                }
            })
            .collect())
    }

    /// Takes the exclusive store lock. Never call while already holding a guard.
    pub(super) fn lock(&self) -> anyhow::Result<LockGuard> {
        self.ensure_root()?;
        acquire_lock(&self.root.join(LOCK_FILE))
    }

    fn ensure_root(&self) -> anyhow::Result<()> {
        match fs::symlink_metadata(&self.root) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                create_private_dir(&self.root)
                    .with_context(|| format!("failed to create `{}`", self.root.display()))?;
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("cannot inspect `{}`", self.root.display()));
            }
        }
        check_private_dir(&self.root)
    }

    /// Whether the root exists; when it does it must pass the privacy check.
    fn root_exists(&self) -> anyhow::Result<bool> {
        match fs::symlink_metadata(&self.root) {
            Ok(_) => {
                check_private_dir(&self.root)?;
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => {
                Err(err).with_context(|| format!("cannot inspect `{}`", self.root.display()))
            }
        }
    }

    /// Reads a runtime file; a missing root or file yields the default value.
    fn load<T: DeserializeOwned + Default>(&self, file: &str) -> anyhow::Result<T> {
        if !self.root_exists()? {
            return Ok(T::default());
        }
        read_json(&self.root.join(file))
    }

    /// Atomically replaces a runtime file. Callers must hold the lock.
    fn save<T: Serialize>(&self, file: &str, value: &T) -> anyhow::Result<()> {
        write_json(&self.root.join(file), value)
    }

    fn registry(&self) -> anyhow::Result<Registry> {
        let registry: Registry = self.load(REGISTRY_FILE)?;
        if registry.version != REGISTRY_VERSION {
            bail!("unsupported account registry version {}", registry.version);
        }
        let mut seen = BTreeSet::new();
        for account in &registry.accounts {
            validate_name(&account.name)?;
            validate_tags(&account.tags)?;
            validate_priority(account.priority)?;
            if !seen.insert(account.name.as_str()) {
                bail!("account registry lists `{}` twice", account.name);
            }
        }
        Ok(registry)
    }
}

/// Checks an account name: 1 to 32 of `[a-z0-9_-]`, starting with a letter or digit.
pub fn validate_name(name: &str) -> anyhow::Result<()> {
    if RESERVED_NAMES.contains(&name) {
        bail!("account name `{name}` is reserved");
    }
    if !is_valid_token(name) {
        bail!("invalid account name `{name}`: use 1-32 of [a-z0-9_-], starting with [a-z0-9]");
    }
    Ok(())
}

fn validate_tag(tag: &str) -> anyhow::Result<()> {
    if !is_valid_token(tag) {
        bail!("invalid tag `{tag}`: use 1-32 of [a-z0-9_-], starting with [a-z0-9]");
    }
    Ok(())
}

fn validate_tags(tags: &BTreeSet<String>) -> anyhow::Result<()> {
    if tags.len() > MAX_TAGS {
        bail!("an account can have at most {MAX_TAGS} tags");
    }
    tags.iter().try_for_each(|tag| validate_tag(tag))
}

fn is_valid_token(text: &str) -> bool {
    let starts_ok = text
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    starts_ok
        && text.len() <= MAX_NAME_LEN
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Seconds since the unix epoch.
pub(super) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Fails unless `path` is a real directory accessible only by its owner.
fn check_private_dir(path: &Path) -> anyhow::Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("cannot inspect `{}`", path.display()))?;
    if !meta.file_type().is_dir() {
        bail!("`{}` must be a directory and not a symlink", path.display());
    }
    check_mode(path, &meta)
}

#[cfg(unix)]
fn check_mode(path: &Path, meta: &fs::Metadata) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        bail!(
            "`{}` is accessible to other users (mode {mode:o}); restrict it to the owner",
            path.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_mode(_: &Path, _: &fs::Metadata) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) -> io::Result<()> {
    Ok(())
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)?;
    set_mode(path, 0o700)
}

fn remove_home(home: &Path) -> anyhow::Result<()> {
    let meta = match fs::symlink_metadata(home) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("cannot inspect `{}`", home.display()));
        }
    };
    let removed = if meta.file_type().is_symlink() {
        fs::remove_file(home)
    } else {
        fs::remove_dir_all(home)
    };
    removed.with_context(|| format!("failed to remove `{}`", home.display()))
}

fn read_json<T: DeserializeOwned + Default>(path: &Path) -> anyhow::Result<T> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
        Err(err) => {
            return Err(err).with_context(|| format!("cannot inspect `{}`", path.display()));
        }
    };
    if !meta.file_type().is_file() {
        bail!("`{}` must be a regular file", path.display());
    }
    check_mode(path, &meta)?;
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read `{}`", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("`{}` is corrupt", path.display()))
}

fn write_new(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Writes JSON through a unique temporary file and renames it into place.
fn write_json<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("{}.{unique}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(value)?;
    let result =
        write_new(&tmp, &bytes).and_then(|()| fs::rename(&tmp, path).map_err(anyhow::Error::from));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("failed to write `{}`", path.display()))
}

/// Exclusive hold on an account store; released when dropped.
#[cfg(unix)]
pub(super) struct LockGuard {
    _file: File,
}

#[cfg(not(unix))]
pub(super) struct LockGuard {
    path: PathBuf,
}

#[cfg(not(unix))]
impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
fn acquire_lock(path: &Path) -> anyhow::Result<LockGuard> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("failed to open `{}`", path.display()))?;
    // SAFETY: the descriptor stays valid for as long as `file` is alive.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error()).context("failed to lock the account store");
    }
    Ok(LockGuard { _file: file })
}

#[cfg(not(unix))]
fn acquire_lock(path: &Path) -> anyhow::Result<LockGuard> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(_) => {
                return Ok(LockGuard {
                    path: path.to_path_buf(),
                });
            }
            Err(err)
                if err.kind() == io::ErrorKind::AlreadyExists
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(err) => return Err(err).context("failed to lock the account store"),
        }
    }
}
