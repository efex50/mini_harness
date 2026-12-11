#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Pure retention planner (`plan_gc`) and fail-closed filesystem garbage collector (`execute_gc`,
//! `safe_trash`, `scan_legacy_account_brain`) for managed `agy` account session directories.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use super::{
    LedgerEntry, RetentionConfig, SessionClass, check_private_dir, create_private_dir,
    is_personal_gemini_path, is_ui_purpose, looks_like_personal_gemini, now_secs,
    valid_agy_session_id,
};

const STALE_LOCK_SECS: u64 = 3600;
const TRASH_DIR_NAME: &str = ".mh-trash";

static TRASH_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Why a session was selected for garbage collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GcReason {
    TtlExpired,
    MaxCountExceeded,
    DiskQuotaExceeded,
}

/// One planned garbage-collection action produced by [`plan_gc`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcAction {
    pub session_id: String,
    pub account: String,
    pub purpose: String,
    pub class: SessionClass,
    pub reason: GcReason,
    pub estimated_bytes: u64,
}

/// Summary returned by [`execute_gc`]. Never panics; per-action errors are collected in `errors`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub planned: usize,
    pub removed: usize,
    pub bytes_freed: u64,
    pub errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_ids: Vec<String>,
}

/// Untracked (pre-ledger) `agy` brain directory discovered by [`scan_legacy_account_brain`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyEntry {
    pub session_id: String,
    pub account: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub modified_at: u64,
}

/// Pure, I/O-free retention planner.
///
/// Protection invariants:
/// - Entries with `pinned == true` are never scheduled.
/// - Entries present in `live_ids` are never scheduled.
/// - Entries younger than `cfg.grace_secs` (using `max(created_at, last_used_at)`) are never
///   scheduled.
///
/// Eviction order:
/// 1. TTL expiry (`Ephemeral` 24h or 7d when failed, `Oneshot` 7d, `Ui` 30d; `Main`/`Manager`
///    have no TTL).
/// 2. `ephemeral_max_count` (oldest remaining eligible ephemeral sessions first).
/// 3. `disk_quota_bytes` (ephemeral -> oneshot -> ui -> main/manager, oldest first within each
///    tier, skipping zero-byte entries).
pub fn plan_gc(
    entries: &[LedgerEntry],
    now: u64,
    cfg: &RetentionConfig,
    live_ids: &HashSet<String>,
    sizes: &HashMap<String, u64>,
) -> Vec<GcAction> {
    let mut actions = Vec::new();
    let mut planned: HashSet<&str> = HashSet::new();

    // Phase 1: TTL expiry.
    for entry in entries {
        if is_protected(entry, now, cfg, live_ids) || planned.contains(entry.session_id.as_str()) {
            continue;
        }
        let Some(ttl) = ttl_for(entry, cfg) else {
            continue;
        };
        let age = now.saturating_sub(effective_ts(entry));
        if age >= ttl {
            let estimated_bytes = sizes.get(&entry.session_id).copied().unwrap_or(0);
            planned.insert(entry.session_id.as_str());
            actions.push(make_action(entry, GcReason::TtlExpired, estimated_bytes));
        }
    }

    // Phase 2: Ephemeral max count (oldest first).
    let remaining_ephemeral = entries
        .iter()
        .filter(|e| e.class == SessionClass::Ephemeral && !planned.contains(e.session_id.as_str()))
        .count();
    if remaining_ephemeral > cfg.ephemeral_max_count {
        let excess = remaining_ephemeral - cfg.ephemeral_max_count;
        let mut candidates: Vec<&LedgerEntry> = entries
            .iter()
            .filter(|e| {
                e.class == SessionClass::Ephemeral
                    && !planned.contains(e.session_id.as_str())
                    && !is_protected(e, now, cfg, live_ids)
            })
            .collect();
        candidates.sort_by(|a, b| {
            (effective_ts(a), a.created_at, a.session_id.as_str()).cmp(&(
                effective_ts(b),
                b.created_at,
                b.session_id.as_str(),
            ))
        });
        for entry in candidates.into_iter().take(excess) {
            let estimated_bytes = sizes.get(&entry.session_id).copied().unwrap_or(0);
            planned.insert(entry.session_id.as_str());
            actions.push(make_action(
                entry,
                GcReason::MaxCountExceeded,
                estimated_bytes,
            ));
        }
    }

    // Phase 3: Disk quota enforcement (ephemeral -> oneshot -> ui -> main/manager).
    let mut total_bytes: u64 = entries
        .iter()
        .filter(|e| !planned.contains(e.session_id.as_str()))
        .map(|e| sizes.get(&e.session_id).copied().unwrap_or(0))
        .fold(0u64, u64::saturating_add);

    if total_bytes > cfg.disk_quota_bytes {
        let mut candidates: Vec<(&LedgerEntry, u64)> = entries
            .iter()
            .filter(|e| {
                !planned.contains(e.session_id.as_str()) && !is_protected(e, now, cfg, live_ids)
            })
            .filter_map(|e| {
                let sz = sizes.get(&e.session_id).copied().unwrap_or(0);
                (sz > 0).then_some((e, sz))
            })
            .collect();
        candidates.sort_by(|(a, _), (b, _)| {
            (
                quota_tier(a),
                effective_ts(a),
                a.created_at,
                a.session_id.as_str(),
            )
                .cmp(&(
                    quota_tier(b),
                    effective_ts(b),
                    b.created_at,
                    b.session_id.as_str(),
                ))
        });

        for (entry, sz) in candidates {
            if total_bytes <= cfg.disk_quota_bytes {
                break;
            }
            planned.insert(entry.session_id.as_str());
            actions.push(make_action(entry, GcReason::DiskQuotaExceeded, sz));
            total_bytes = total_bytes.saturating_sub(sz);
        }
    }

    actions
}

fn effective_ts(entry: &LedgerEntry) -> u64 {
    entry.last_used_at.max(entry.created_at)
}

fn is_protected(
    entry: &LedgerEntry,
    now: u64,
    cfg: &RetentionConfig,
    live_ids: &HashSet<String>,
) -> bool {
    entry.pinned
        || live_ids.contains(&entry.session_id)
        || now.saturating_sub(effective_ts(entry)) < cfg.grace_secs
}

fn ttl_for(entry: &LedgerEntry, cfg: &RetentionConfig) -> Option<u64> {
    match entry.class {
        SessionClass::Ephemeral => Some(if entry.failed {
            cfg.ephemeral_failed_ttl_secs
        } else {
            cfg.ephemeral_ttl_secs
        }),
        SessionClass::Oneshot => Some(cfg.oneshot_ttl_secs),
        SessionClass::Persistent => {
            if is_ui_purpose(&entry.purpose) {
                Some(cfg.ui_ttl_secs)
            } else {
                None
            }
        }
    }
}

fn quota_tier(entry: &LedgerEntry) -> u8 {
    match entry.class {
        SessionClass::Ephemeral => 0,
        SessionClass::Oneshot => 1,
        SessionClass::Persistent if is_ui_purpose(&entry.purpose) => 2,
        SessionClass::Persistent => 3,
    }
}

fn make_action(entry: &LedgerEntry, reason: GcReason, estimated_bytes: u64) -> GcAction {
    GcAction {
        session_id: entry.session_id.clone(),
        account: entry.account.clone(),
        purpose: entry.purpose.clone(),
        class: entry.class,
        reason,
        estimated_bytes,
    }
}

/// Executes planned GC actions inside `accounts_root`.
///
/// - Hard-refuses any path outside `accounts_root` or inside personal `~/.gemini`.
/// - When `dry_run` is `true`, validates every action without creating locks or touching disk.
/// - When `dry_run` is `false`, acquires an exclusive `O_EXCL` `gc.lock` (auto-clearing locks
///   older than 1 hour), atomically moves each valid session dir into `.mh-trash/<id>.<ts>`,
///   and sweeps `.mh-trash` entries via `remove_dir_all`.
/// - Never panics or aborts on a single action error.
pub fn execute_gc(actions: &[GcAction], accounts_root: &Path, dry_run: bool) -> GcReport {
    let mut report = GcReport {
        planned: actions.len(),
        ..Default::default()
    };

    if let Err(err) = validate_accounts_root(accounts_root) {
        report.errors.push(format!("{err:#}"));
        return report;
    }

    if dry_run {
        for action in actions {
            if let Err(err) = safe_trash(accounts_root, &action.account, &action.session_id, true) {
                report
                    .errors
                    .push(format!("{}/{}: {err:#}", action.account, action.session_id));
            }
        }
        return report;
    }

    let _lock = match GcLockGuard::acquire(accounts_root) {
        Ok(guard) => guard,
        Err(err) => {
            report.errors.push(format!("{err:#}"));
            return report;
        }
    };

    let mut touched_accounts: BTreeSet<String> = BTreeSet::new();
    for action in actions {
        match safe_trash(accounts_root, &action.account, &action.session_id, false) {
            Ok(bytes) => {
                report.removed += 1;
                report.bytes_freed = report.bytes_freed.saturating_add(bytes);
                report.removed_ids.push(action.session_id.clone());
                touched_accounts.insert(action.account.clone());
            }
            Err(err) => {
                report
                    .errors
                    .push(format!("{}/{}: {err:#}", action.account, action.session_id));
            }
        }
    }

    for account in &touched_accounts {
        match sweep_trash(accounts_root, account) {
            Ok(errs) => report.errors.extend(errs),
            Err(err) => report
                .errors
                .push(format!("{account}/{TRASH_DIR_NAME}: {err:#}")),
        }
    }

    report
}

/// Validates and atomically renames `<accounts_root>/<account>/antigravity-cli/brain/<session_id>`
/// into `<accounts_root>/<account>/antigravity-cli/.mh-trash/<session_id>.<ts>`.
///
/// Returns the measured directory size in bytes. When `dry_run` is `true`, performs all checks
/// and size measurement without touching disk.
pub fn safe_trash(
    accounts_root: &Path,
    account: &str,
    session_id: &str,
    dry_run: bool,
) -> anyhow::Result<u64> {
    crate::accounts::validate_name(account)?;
    if !valid_agy_session_id(session_id) {
        bail!("invalid agy session id `{session_id}`");
    }
    let target = accounts_root
        .join(account)
        .join("antigravity-cli")
        .join("brain")
        .join(session_id);
    safe_trash_path(accounts_root, &target, session_id, dry_run)
}

/// Validates an explicit `target` brain directory path against `accounts_root` and atomically
/// moves it into `.mh-trash/<session_id>.<ts>` unless `dry_run` is `true`.
///
/// Hard-refuses invalid session IDs, symlinks on any path component, paths outside
/// `accounts_root`, non-`brain` parents, and personal `~/.gemini/antigravity-cli`.
pub fn safe_trash_path(
    accounts_root: &Path,
    target: &Path,
    session_id: &str,
    dry_run: bool,
) -> anyhow::Result<u64> {
    if !valid_agy_session_id(session_id) {
        bail!("invalid agy session id `{session_id}`");
    }
    if target.file_name() != Some(OsStr::new(session_id)) {
        bail!(
            "target `{}` basename does not match session id `{session_id}`",
            target.display()
        );
    }

    let canon_root = validate_accounts_root(accounts_root)?;
    if is_personal_gemini_path(target) || looks_like_personal_gemini(target) {
        bail!(
            "refusing to touch personal .gemini path `{}`",
            target.display()
        );
    }

    let meta = fs::symlink_metadata(target)
        .with_context(|| format!("cannot inspect `{}`", target.display()))?;
    if meta.file_type().is_symlink() {
        bail!("refusing to trash symlink `{}`", target.display());
    }
    if !meta.file_type().is_dir() {
        bail!("target `{}` is not a directory", target.display());
    }

    // Verify parent chain (brain -> antigravity-cli -> <account>) has no symlinks.
    let brain_dir = target
        .parent()
        .with_context(|| format!("target `{}` has no parent directory", target.display()))?;
    ensure_real_dir(brain_dir)?;
    if brain_dir.file_name() != Some(OsStr::new("brain")) {
        bail!(
            "target parent `{}` is not a `brain` directory",
            brain_dir.display()
        );
    }
    let agy_dir = brain_dir.parent().with_context(|| {
        format!(
            "brain directory `{}` has no parent directory",
            brain_dir.display()
        )
    })?;
    ensure_real_dir(agy_dir)?;
    if agy_dir.file_name() != Some(OsStr::new("antigravity-cli")) {
        bail!(
            "parent `{}` is not an `antigravity-cli` directory",
            agy_dir.display()
        );
    }
    let acct_dir = agy_dir.parent().with_context(|| {
        format!(
            "antigravity-cli directory `{}` has no parent directory",
            agy_dir.display()
        )
    })?;
    ensure_real_dir(acct_dir)?;

    let canon_target = fs::canonicalize(target)
        .with_context(|| format!("cannot canonicalize `{}`", target.display()))?;
    let canon_brain = fs::canonicalize(brain_dir)
        .with_context(|| format!("cannot canonicalize `{}`", brain_dir.display()))?;

    if !canon_target.starts_with(&canon_root) || canon_target == canon_root {
        bail!(
            "refusing to trash path `{}` outside accounts_root `{}`",
            canon_target.display(),
            canon_root.display()
        );
    }
    if is_personal_gemini_path(&canon_target) || looks_like_personal_gemini(&canon_target) {
        bail!(
            "refusing to touch personal .gemini path `{}`",
            canon_target.display()
        );
    }
    if !canon_brain.starts_with(&canon_root) || canon_brain.file_name() != Some(OsStr::new("brain"))
    {
        bail!(
            "canonical parent `{}` is not a valid `brain` directory inside accounts_root",
            canon_brain.display()
        );
    }
    let canon_agy = canon_brain
        .parent()
        .filter(|p| p.file_name() == Some(OsStr::new("antigravity-cli")))
        .with_context(|| {
            format!(
                "canonical parent of `{}` is not `antigravity-cli`",
                canon_brain.display()
            )
        })?;
    let canon_acct = canon_agy
        .parent()
        .filter(|p| p.parent() == Some(canon_root.as_path()))
        .with_context(|| {
            format!(
                "canonical account directory for `{}` is not a direct child of accounts_root",
                canon_target.display()
            )
        })?;
    let acct_name = canon_acct
        .file_name()
        .and_then(OsStr::to_str)
        .context("account directory name is not valid UTF-8")?;
    crate::accounts::validate_name(acct_name)?;

    let bytes = dir_size_no_follow(&canon_target);
    if dry_run {
        return Ok(bytes);
    }

    let trash_dir = canon_agy.join(TRASH_DIR_NAME);
    match fs::symlink_metadata(&trash_dir) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.file_type().is_dir() {
                bail!(
                    "trash path `{}` is not a real directory",
                    trash_dir.display()
                );
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            create_private_dir(&trash_dir)
                .with_context(|| format!("failed to create `{}`", trash_dir.display()))?;
        }
        Err(err) => {
            return Err(err).with_context(|| format!("cannot inspect `{}`", trash_dir.display()));
        }
    }

    let canon_trash = fs::canonicalize(&trash_dir)
        .with_context(|| format!("cannot canonicalize `{}`", trash_dir.display()))?;
    if !canon_trash.starts_with(&canon_root) || canon_trash != canon_agy.join(TRASH_DIR_NAME) {
        bail!(
            "trash directory `{}` escapes expected location",
            canon_trash.display()
        );
    }

    let ts = now_secs();
    let mut dest = canon_trash.join(format!("{session_id}.{ts}"));
    if fs::symlink_metadata(&dest).is_ok() {
        let seq = TRASH_COUNTER.fetch_add(1, Ordering::Relaxed);
        dest = canon_trash.join(format!("{session_id}.{ts}.{seq}"));
    }

    fs::rename(&canon_target, &dest).with_context(|| {
        format!(
            "failed to rename `{}` to `{}`",
            canon_target.display(),
            dest.display()
        )
    })?;
    Ok(bytes)
}

/// Removes all entries inside `<accounts_root>/<account>/antigravity-cli/.mh-trash` via
/// `remove_dir_all` (or `remove_file` for files/symlinks), returning any non-fatal per-entry
/// errors without aborting the sweep.
pub fn sweep_trash(accounts_root: &Path, account: &str) -> anyhow::Result<Vec<String>> {
    crate::accounts::validate_name(account)?;
    let canon_root = validate_accounts_root(accounts_root)?;

    let acct_dir = accounts_root.join(account);
    let agy_dir = acct_dir.join("antigravity-cli");
    let trash_dir = agy_dir.join(TRASH_DIR_NAME);

    match fs::symlink_metadata(&trash_dir) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.file_type().is_dir() {
                bail!(
                    "trash path `{}` is not a real directory",
                    trash_dir.display()
                );
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("cannot inspect `{}`", trash_dir.display()));
        }
    }

    ensure_real_dir(&acct_dir)?;
    ensure_real_dir(&agy_dir)?;

    let canon_trash = fs::canonicalize(&trash_dir)
        .with_context(|| format!("cannot canonicalize `{}`", trash_dir.display()))?;
    let expected = canon_root
        .join(account)
        .join("antigravity-cli")
        .join(TRASH_DIR_NAME);
    if canon_trash != expected || !canon_trash.starts_with(&canon_root) {
        bail!(
            "trash directory `{}` escapes expected account path",
            canon_trash.display()
        );
    }

    let mut errors = Vec::new();
    let entries = fs::read_dir(&canon_trash)
        .with_context(|| format!("failed to read `{}`", canon_trash.display()))?;
    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                errors.push(format!("read_dir entry error in .mh-trash: {err}"));
                continue;
            }
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                errors.push(format!("cannot inspect `{}`: {err}", path.display()));
                continue;
            }
        };
        let remove_res = if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            fs::remove_file(&path)
        } else {
            fs::remove_dir_all(&path)
        };
        if let Err(err) = remove_res {
            errors.push(format!("failed to sweep `{}`: {err}", path.display()));
        }
    }
    Ok(errors)
}

/// Scans `<accounts_root>/<account>/antigravity-cli/brain` for valid `agy` session directories
/// that are not present in `known_ids` (pre-ledger clutter), sorted oldest first.
pub fn scan_legacy_account_brain(
    accounts_root: &Path,
    account: &str,
    known_ids: &HashSet<String>,
) -> Vec<LegacyEntry> {
    if crate::accounts::validate_name(account).is_err() {
        return Vec::new();
    }
    let Ok(canon_root) = validate_accounts_root(accounts_root) else {
        return Vec::new();
    };

    let acct_dir = accounts_root.join(account);
    let agy_dir = acct_dir.join("antigravity-cli");
    let brain_dir = agy_dir.join("brain");
    if ensure_real_dir(&acct_dir).is_err()
        || ensure_real_dir(&agy_dir).is_err()
        || ensure_real_dir(&brain_dir).is_err()
    {
        return Vec::new();
    }

    let Ok(canon_brain) = fs::canonicalize(&brain_dir) else {
        return Vec::new();
    };
    let expected = canon_root
        .join(account)
        .join("antigravity-cli")
        .join("brain");
    if canon_brain != expected
        || !canon_brain.starts_with(&canon_root)
        || is_personal_gemini_path(&canon_brain)
        || looks_like_personal_gemini(&canon_brain)
    {
        return Vec::new();
    }

    let Ok(read_dir) = fs::read_dir(&canon_brain) else {
        return Vec::new();
    };

    let mut found = Vec::new();
    for entry_res in read_dir {
        let Ok(entry) = entry_res else {
            continue;
        };
        let fname = entry.file_name();
        let Some(id) = fname.to_str() else {
            continue;
        };
        if !valid_agy_session_id(id) || known_ids.contains(id) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            continue;
        }
        let bytes = dir_size_no_follow(&path);
        let modified_at = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        found.push(LegacyEntry {
            session_id: id.to_string(),
            account: account.to_string(),
            path,
            bytes,
            modified_at,
        });
    }

    found.sort_by(|a, b| (a.modified_at, &a.session_id).cmp(&(b.modified_at, &b.session_id)));
    found
}

/// Measures on-disk sizes (without following symlinks) for all ledger entries present under
/// `accounts_root`.
pub fn measure_session_sizes(
    accounts_root: &Path,
    entries: &[LedgerEntry],
) -> HashMap<String, u64> {
    let mut out = HashMap::new();
    let Ok(canon_root) = validate_accounts_root(accounts_root) else {
        return out;
    };
    for entry in entries {
        if crate::accounts::validate_name(&entry.account).is_err()
            || !valid_agy_session_id(&entry.session_id)
        {
            continue;
        }
        let path = accounts_root
            .join(&entry.account)
            .join("antigravity-cli")
            .join("brain")
            .join(&entry.session_id);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            continue;
        }
        let Ok(canon_path) = fs::canonicalize(&path) else {
            continue;
        };
        if !canon_path.starts_with(&canon_root) {
            continue;
        }
        out.insert(entry.session_id.clone(), dir_size_no_follow(&canon_path));
    }
    out
}

fn validate_accounts_root(accounts_root: &Path) -> anyhow::Result<PathBuf> {
    if is_personal_gemini_path(accounts_root) || looks_like_personal_gemini(accounts_root) {
        bail!(
            "refusing to run GC on personal .gemini directory `{}`",
            accounts_root.display()
        );
    }
    let canon = fs::canonicalize(accounts_root).with_context(|| {
        format!(
            "cannot canonicalize accounts_root `{}`",
            accounts_root.display()
        )
    })?;
    if !canon.is_dir() {
        bail!("accounts_root `{}` is not a directory", canon.display());
    }
    if is_personal_gemini_path(&canon) || looks_like_personal_gemini(&canon) {
        bail!(
            "refusing to run GC on personal .gemini directory `{}`",
            canon.display()
        );
    }
    Ok(canon)
}

fn ensure_real_dir(path: &Path) -> anyhow::Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("cannot inspect `{}`", path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        bail!(
            "`{}` must be a real directory and not a symlink",
            path.display()
        );
    }
    Ok(())
}

/// Computes total regular-file bytes under `root` iteratively without following symlinks.
fn dir_size_no_follow(root: &Path) -> u64 {
    let mut total: u64 = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry_res in entries {
            let Ok(entry) = entry_res else {
                continue;
            };
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if meta.file_type().is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

struct GcLockGuard {
    path: PathBuf,
}

impl Drop for GcLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl GcLockGuard {
    fn acquire(accounts_root: &Path) -> anyhow::Result<Self> {
        let parent = accounts_root.parent().with_context(|| {
            format!(
                "accounts_root `{}` has no parent directory for gc.lock",
                accounts_root.display()
            )
        })?;
        let sessions_dir = parent.join("agy_sessions");
        match fs::symlink_metadata(&sessions_dir) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                create_private_dir(&sessions_dir)
                    .with_context(|| format!("failed to create `{}`", sessions_dir.display()))?;
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("cannot inspect `{}`", sessions_dir.display()));
            }
        }
        check_private_dir(&sessions_dir)?;

        let lock_path = sessions_dir.join("gc.lock");
        match try_create_lock_excl(&lock_path) {
            Ok(()) => return Ok(Self { path: lock_path }),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to acquire `{}`", lock_path.display()));
            }
        }

        // Lock already exists: auto-clear only if it is a regular file older than 1 hour.
        let meta = fs::symlink_metadata(&lock_path)
            .with_context(|| format!("cannot inspect existing `{}`", lock_path.display()))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            bail!(
                "refusing to clear non-regular gc.lock `{}`",
                lock_path.display()
            );
        }
        let is_stale = meta
            .modified()
            .ok()
            .and_then(|m| SystemTime::now().duration_since(m).ok())
            .is_some_and(|age| age > Duration::from_secs(STALE_LOCK_SECS));
        if !is_stale {
            bail!(
                "gc.lock `{}` is held by another process",
                lock_path.display()
            );
        }

        tracing::warn!(
            target: "mh::agy_store",
            path = %lock_path.display(),
            "removing stale gc.lock older than 1 hour"
        );
        fs::remove_file(&lock_path)
            .with_context(|| format!("failed to remove stale `{}`", lock_path.display()))?;
        try_create_lock_excl(&lock_path).with_context(|| {
            format!(
                "failed to acquire `{}` after stale cleanup",
                lock_path.display()
            )
        })?;
        Ok(Self { path: lock_path })
    }
}

fn try_create_lock_excl(path: &Path) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(path)?;
    writeln!(file, "{}\n{}", std::process::id(), now_secs())?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agy_store::SessionPurpose;

    fn mk_entry(
        id: &str,
        account: &str,
        purpose: &SessionPurpose,
        created_at: u64,
        last_used_at: u64,
    ) -> LedgerEntry {
        LedgerEntry {
            session_id: id.to_string(),
            account: account.to_string(),
            purpose: purpose.label(),
            class: purpose.class(),
            created_at,
            last_used_at,
            failed: false,
            pinned: false,
        }
    }

    fn mk_brain_dir(accounts_root: &Path, account: &str, sid: &str, payload: &[u8]) -> PathBuf {
        let dir = accounts_root
            .join(account)
            .join("antigravity-cli")
            .join("brain")
            .join(sid);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("data.bin"), payload).unwrap();
        dir
    }

    #[test]
    fn plan_gc_ttl_expiry_and_failed_ephemeral_7d_retention() {
        let cfg = RetentionConfig::default();
        let now: u64 = 1_700_000_000;
        let day = 24 * 3600;

        // Ephemeral older than 24h -> evicted.
        let eph_old = mk_entry(
            "aaaa-0001",
            "alice",
            &SessionPurpose::Advise,
            now - day - 1,
            now - day - 1,
        );
        // Ephemeral younger than 24h -> kept.
        let eph_fresh = mk_entry(
            "aaaa-0002",
            "alice",
            &SessionPurpose::Subagent,
            now - day + 60,
            now - day + 60,
        );
        // Failed ephemeral at 3d -> kept (7d post-mortem window).
        let mut eph_failed_3d = mk_entry(
            "aaaa-0003",
            "alice",
            &SessionPurpose::Media,
            now - 3 * day,
            now - 3 * day,
        );
        eph_failed_3d.failed = true;
        // Failed ephemeral at 8d -> evicted.
        let mut eph_failed_8d = mk_entry(
            "aaaa-0004",
            "alice",
            &SessionPurpose::Compact,
            now - 8 * day,
            now - 8 * day,
        );
        eph_failed_8d.failed = true;
        // Oneshot at 6d -> kept; at 8d -> evicted.
        let one_6d = mk_entry(
            "bbbb-0001",
            "alice",
            &SessionPurpose::Oneshot,
            now - 6 * day,
            now - 6 * day,
        );
        let one_8d = mk_entry(
            "bbbb-0002",
            "alice",
            &SessionPurpose::Oneshot,
            now - 8 * day,
            now - 8 * day,
        );
        // Ui at 29d -> kept; at 31d -> evicted.
        let ui_29d = mk_entry(
            "cccc-0001",
            "alice",
            &SessionPurpose::Ui("cwd1".into()),
            now - 29 * day,
            now - 29 * day,
        );
        let ui_31d = mk_entry(
            "cccc-0002",
            "alice",
            &SessionPurpose::Ui("cwd2".into()),
            now - 31 * day,
            now - 31 * day,
        );
        // Main & Manager at 365d -> kept (no TTL).
        let main_old = mk_entry(
            "dddd-0001",
            "alice",
            &SessionPurpose::Main,
            now - 365 * day,
            now - 365 * day,
        );
        let mgr_old = mk_entry(
            "dddd-0002",
            "alice",
            &SessionPurpose::Manager("p1".into()),
            now - 365 * day,
            now - 365 * day,
        );

        let entries = vec![
            eph_old,
            eph_fresh,
            eph_failed_3d,
            eph_failed_8d,
            one_6d,
            one_8d,
            ui_29d,
            ui_31d,
            main_old,
            mgr_old,
        ];
        let actions = plan_gc(&entries, now, &cfg, &HashSet::new(), &HashMap::new());
        let ids: Vec<&str> = actions.iter().map(|a| a.session_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["aaaa-0001", "aaaa-0004", "bbbb-0002", "cccc-0002"]
        );
        assert!(actions.iter().all(|a| a.reason == GcReason::TtlExpired));
    }

    #[test]
    fn plan_gc_ephemeral_max_count_evicts_oldest_first() {
        let cfg = RetentionConfig {
            ephemeral_max_count: 2,
            ..Default::default()
        };
        let now: u64 = 100_000;
        let entries = vec![
            mk_entry(
                "eeee-0003",
                "alice",
                &SessionPurpose::Advise,
                now - 3000,
                now - 3000,
            ),
            mk_entry(
                "eeee-0001",
                "alice",
                &SessionPurpose::Advise,
                now - 5000,
                now - 5000,
            ),
            mk_entry(
                "eeee-0004",
                "alice",
                &SessionPurpose::Advise,
                now - 2000,
                now - 2000,
            ),
            mk_entry(
                "eeee-0002",
                "alice",
                &SessionPurpose::Advise,
                now - 4000,
                now - 4000,
            ),
        ];

        let actions = plan_gc(&entries, now, &cfg, &HashSet::new(), &HashMap::new());
        let ids: Vec<&str> = actions.iter().map(|a| a.session_id.as_str()).collect();
        assert_eq!(ids, vec!["eeee-0001", "eeee-0002"]);
        assert!(
            actions
                .iter()
                .all(|a| a.reason == GcReason::MaxCountExceeded)
        );
    }

    #[test]
    fn plan_gc_disk_quota_evicts_ephemeral_and_oneshot_before_main() {
        let cfg = RetentionConfig {
            disk_quota_bytes: 1000,
            ..Default::default()
        };
        let now: u64 = 100_000;
        // Main is oldest, but ephemeral + oneshot must be evicted before touching Main.
        let entries = vec![
            mk_entry(
                "0000-main",
                "alice",
                &SessionPurpose::Main,
                now - 50_000,
                now - 50_000,
            ),
            mk_entry(
                "0000-one1",
                "alice",
                &SessionPurpose::Oneshot,
                now - 4_000,
                now - 4_000,
            ),
            mk_entry(
                "0000-eph1",
                "alice",
                &SessionPurpose::Advise,
                now - 2_000,
                now - 2_000,
            ),
        ];
        let sizes: HashMap<String, u64> = [
            ("0000-main".to_string(), 700),
            ("0000-one1".to_string(), 300),
            ("0000-eph1".to_string(), 400),
        ]
        .into_iter()
        .collect();

        // Total 1400 > 1000: evicting eph1 (400) brings total to 1000 <= 1000 -> stops!
        let actions = plan_gc(&entries, now, &cfg, &HashSet::new(), &sizes);
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].session_id, "0000-eph1");
        assert_eq!(actions[0].reason, GcReason::DiskQuotaExceeded);

        // Tighter quota (700): evicts eph1 (400) then one1 (300) -> 700 <= 700, Main kept!
        let cfg_tight = RetentionConfig {
            disk_quota_bytes: 700,
            ..Default::default()
        };
        let actions2 = plan_gc(&entries, now, &cfg_tight, &HashSet::new(), &sizes);
        let ids2: Vec<&str> = actions2.iter().map(|a| a.session_id.as_str()).collect();
        assert_eq!(ids2, vec!["0000-eph1", "0000-one1"]);
    }

    #[test]
    fn plan_gc_protects_pinned_live_and_grace_entries() {
        let cfg = RetentionConfig {
            ephemeral_ttl_secs: 600,
            ephemeral_max_count: 0,
            disk_quota_bytes: 1,
            grace_secs: 600,
            ..Default::default()
        };
        let now: u64 = 100_000;

        let mut pinned = mk_entry("1111-0001", "alice", &SessionPurpose::Advise, 100, 100);
        pinned.pinned = true;

        let live = mk_entry("1111-0002", "alice", &SessionPurpose::Advise, 100, 100);
        // Within 10-minute grace window (599s < 600s).
        let grace = mk_entry(
            "1111-0003",
            "alice",
            &SessionPurpose::Advise,
            now - 599,
            now - 599,
        );
        // Past grace window and TTL -> evictable.
        let evictable = mk_entry(
            "1111-0004",
            "alice",
            &SessionPurpose::Advise,
            now - 1000,
            now - 1000,
        );

        let entries = vec![pinned, live, grace, evictable];
        let live_ids: HashSet<String> = ["1111-0002".to_string()].into_iter().collect();
        let sizes: HashMap<String, u64> = [
            ("1111-0001".to_string(), 9999),
            ("1111-0002".to_string(), 9999),
            ("1111-0003".to_string(), 9999),
            ("1111-0004".to_string(), 9999),
        ]
        .into_iter()
        .collect();

        let actions = plan_gc(&entries, now, &cfg, &live_ids, &sizes);
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].session_id, "1111-0004");
    }

    #[test]
    fn safe_trash_and_execute_gc_reject_unsafe_ids_symlinks_and_personal_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts_root = tmp.path().join("accounts");
        fs::create_dir_all(&accounts_root).unwrap();

        // Reject ../evil, uppercase non-hex, and empty id.
        assert!(safe_trash(&accounts_root, "alice", "../evil", false).is_err());
        assert!(safe_trash(&accounts_root, "alice", "UPPERCASE-ID", false).is_err());
        assert!(safe_trash(&accounts_root, "alice", "", false).is_err());

        // Reject path outside accounts_root (simulating personal ~/.gemini/antigravity-cli).
        let simulated_personal = tmp
            .path()
            .join("home")
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join("deadbeef-0001");
        fs::create_dir_all(&simulated_personal).unwrap();
        fs::write(simulated_personal.join("keep.txt"), b"precious").unwrap();

        assert!(
            safe_trash_path(&accounts_root, &simulated_personal, "deadbeef-0001", false).is_err()
        );
        // Even passing simulated personal .gemini as accounts_root is hard-refused.
        let fake_personal_root = tmp.path().join("home/.gemini");
        let report_personal = execute_gc(&[], &fake_personal_root, false);
        assert!(!report_personal.errors.is_empty());
        assert!(simulated_personal.join("keep.txt").exists());

        // Reject symlink target pointing outside accounts_root.
        #[cfg(unix)]
        {
            let brain_dir = accounts_root.join("alice/antigravity-cli/brain");
            fs::create_dir_all(&brain_dir).unwrap();
            let link_sid = "deadbeef-0002";
            std::os::unix::fs::symlink(&simulated_personal, brain_dir.join(link_sid)).unwrap();
            assert!(safe_trash(&accounts_root, "alice", link_sid, false).is_err());
            assert!(simulated_personal.join("keep.txt").exists());
        }
    }

    #[test]
    fn safe_trash_moves_valid_dir_and_execute_gc_sweeps_trash() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts_root = tmp.path().join("accounts");
        fs::create_dir_all(&accounts_root).unwrap();

        // 1. Direct safe_trash moves brain/<sid> into .mh-trash/<sid>.<ts>.
        let sid1 = "aaaa-1111-bbbb-2222";
        let dir1 = mk_brain_dir(&accounts_root, "alice", sid1, b"hello world");
        let moved_bytes = safe_trash(&accounts_root, "alice", sid1, false).unwrap();
        assert_eq!(moved_bytes, 11);
        assert!(!dir1.exists());
        let trash_dir = accounts_root.join("alice/antigravity-cli/.mh-trash");
        let trashed_entries: Vec<_> = fs::read_dir(&trash_dir)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(trashed_entries.len(), 1);
        assert!(
            trashed_entries[0]
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("{sid1}."))
        );

        // 2. execute_gc moves sid2, sweeps both sid1 (previous trash) and sid2, and continues
        //    past an invalid action without panicking.
        let sid2 = "cccc-3333-dddd-4444";
        let dir2 = mk_brain_dir(&accounts_root, "alice", sid2, b"1234567890");
        let actions = vec![
            GcAction {
                session_id: "../evil".to_string(),
                account: "alice".to_string(),
                purpose: "advise".to_string(),
                class: SessionClass::Ephemeral,
                reason: GcReason::TtlExpired,
                estimated_bytes: 0,
            },
            GcAction {
                session_id: sid2.to_string(),
                account: "alice".to_string(),
                purpose: "advise".to_string(),
                class: SessionClass::Ephemeral,
                reason: GcReason::TtlExpired,
                estimated_bytes: 10,
            },
        ];

        let report = execute_gc(&actions, &accounts_root, false);
        assert_eq!(report.planned, 2);
        assert_eq!(report.removed, 1);
        assert_eq!(report.bytes_freed, 10);
        assert_eq!(report.removed_ids, vec![sid2.to_string()]);
        assert_eq!(report.errors.len(), 1);
        assert!(!dir2.exists());
        // Trash directory is swept clean.
        assert_eq!(fs::read_dir(&trash_dir).unwrap().count(), 0);
        // gc.lock is released on return.
        assert!(!tmp.path().join("agy_sessions/gc.lock").exists());
    }

    #[test]
    fn execute_gc_dry_run_touches_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts_root = tmp.path().join("accounts");
        let sid = "feed-face-0001";
        let dir = mk_brain_dir(&accounts_root, "alice", sid, b"payload");

        let actions = vec![GcAction {
            session_id: sid.to_string(),
            account: "alice".to_string(),
            purpose: "advise".to_string(),
            class: SessionClass::Ephemeral,
            reason: GcReason::TtlExpired,
            estimated_bytes: 7,
        }];

        let report = execute_gc(&actions, &accounts_root, true);
        assert_eq!(report.planned, 1);
        assert_eq!(report.removed, 0);
        assert_eq!(report.bytes_freed, 0);
        assert!(report.errors.is_empty());
        assert!(dir.join("data.bin").exists());
        assert!(
            !accounts_root
                .join("alice/antigravity-cli/.mh-trash")
                .exists()
        );
        assert!(!tmp.path().join("agy_sessions").exists());
    }

    #[test]
    fn gc_lock_blocks_fresh_lock_and_auto_clears_stale_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts_root = tmp.path().join("accounts");
        let sid = "cafe-babe-0001";
        let dir = mk_brain_dir(&accounts_root, "alice", sid, b"abc");

        let sessions_dir = tmp.path().join("agy_sessions");
        create_private_dir(&sessions_dir).unwrap();
        let lock_path = sessions_dir.join("gc.lock");
        fs::write(&lock_path, b"99999\n1\n").unwrap();

        let actions = vec![GcAction {
            session_id: sid.to_string(),
            account: "alice".to_string(),
            purpose: "advise".to_string(),
            class: SessionClass::Ephemeral,
            reason: GcReason::TtlExpired,
            estimated_bytes: 3,
        }];

        // Fresh lock blocks GC and leaves brain dir untouched.
        let blocked = execute_gc(&actions, &accounts_root, false);
        assert_eq!(blocked.removed, 0);
        assert!(!blocked.errors.is_empty());
        assert!(dir.exists());

        // Backdate lock > 1 hour -> auto-cleared and GC succeeds.
        let stale_time = SystemTime::now() - Duration::from_secs(STALE_LOCK_SECS + 120);
        let lock_file = OpenOptions::new().write(true).open(&lock_path).unwrap();
        lock_file.set_modified(stale_time).unwrap();
        drop(lock_file);

        let cleared = execute_gc(&actions, &accounts_root, false);
        assert_eq!(cleared.removed, 1);
        assert!(cleared.errors.is_empty());
        assert!(!dir.exists());
        assert!(!lock_path.exists());
    }

    #[test]
    fn scan_legacy_account_brain_filters_known_invalid_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts_root = tmp.path().join("accounts");
        mk_brain_dir(&accounts_root, "alice", "aaaa-0001", b"one");
        mk_brain_dir(&accounts_root, "alice", "aaaa-0002", b"two!!");
        mk_brain_dir(&accounts_root, "alice", "aaaa-0003", b"known");
        // Invalid directory name should be ignored.
        let bad = accounts_root.join("alice/antigravity-cli/brain/NOT_VALID");
        fs::create_dir_all(&bad).unwrap();

        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside");
            fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(
                &outside,
                accounts_root.join("alice/antigravity-cli/brain/bbbb-0001"),
            )
            .unwrap();
        }

        let known: HashSet<String> = ["aaaa-0003".to_string()].into_iter().collect();
        let legacy = scan_legacy_account_brain(&accounts_root, "alice", &known);
        let mut ids: Vec<&str> = legacy.iter().map(|e| e.session_id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec!["aaaa-0001", "aaaa-0002"]);
        let bytes_total: u64 = legacy.iter().map(|e| e.bytes).sum();
        assert_eq!(bytes_total, 8);
    }
}
