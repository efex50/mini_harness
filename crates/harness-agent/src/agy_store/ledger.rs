#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Append-only JSONL lifecycle ledger for managed `agy` sessions.
//!
//! Stores strictly non-sensitive metadata (session id, account name, purpose, class, timestamps,
//! failure/pin flags) — never prompts, transcripts, or secrets.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail};
use harness_core::fleet::redact::redact_secrets;
use serde::{Deserialize, Serialize};

use super::{
    SessionClass, SessionPurpose, check_private_dir, check_private_mode, create_private_dir,
    default_ledger_path, is_personal_gemini_path, looks_like_personal_gemini, valid_agy_session_id,
};

const MAX_EXPORT_BYTES: usize = 16 * 1024 * 1024;
const TRANSCRIPT_CANDIDATES: &[&[&str]] = &[
    &[".system_generated", "logs", "transcript.jsonl"],
    &[".system_generated", "logs", "transcript_full.jsonl"],
    &["transcript.jsonl"],
];

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// One `agy` session tracked by [`AgyLedger`]. Never stores prompts or secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub session_id: String,
    pub account: String,
    pub purpose: String,
    pub class: SessionClass,
    pub created_at: u64,
    pub last_used_at: u64,
    #[serde(default)]
    pub failed: bool,
    #[serde(default)]
    pub pinned: bool,
}

impl LedgerEntry {
    /// Builds a new unpinned, non-failed ledger entry for `purpose` at timestamp `now`.
    pub fn new(
        session_id: impl Into<String>,
        account: impl Into<String>,
        purpose: &SessionPurpose,
        now: u64,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            account: account.into(),
            purpose: purpose.label(),
            class: purpose.class(),
            created_at: now,
            last_used_at: now,
            failed: false,
            pinned: false,
        }
    }
}

/// JSONL-backed lifecycle ledger stored at `<data>/agy_sessions/ledger.jsonl`.
#[derive(Debug, Clone)]
pub struct AgyLedger {
    path: PathBuf,
}

impl AgyLedger {
    /// Opens a ledger backed by `path` (does not create files until first write).
    pub fn open(path: PathBuf) -> Self {
        Self { path }
    }

    /// Opens the default ledger at `<data>/agy_sessions/ledger.jsonl`.
    pub fn open_default() -> anyhow::Result<Self> {
        Ok(Self::open(default_ledger_path()?))
    }

    /// Path to the backing `ledger.jsonl` file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends `entry` to the ledger (`0700` dir, `0600` file, `O_NOFOLLOW`).
    pub fn record(&self, entry: &LedgerEntry) -> anyhow::Result<()> {
        if !valid_agy_session_id(&entry.session_id) {
            bail!("invalid agy session id `{}`", entry.session_id);
        }
        crate::accounts::validate_name(&entry.account)?;
        let _guard = self.lock()?;

        let mut file = open_append_private(&self.path)?;
        let meta = file
            .metadata()
            .with_context(|| format!("cannot inspect `{}`", self.path.display()))?;
        if !meta.file_type().is_file() {
            bail!("`{}` must be a regular file", self.path.display());
        }
        check_private_mode(&self.path, &meta)?;

        let line = serde_json::to_string(entry).context("failed to serialize ledger entry")?;
        file.write_all(line.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.flush())
            .with_context(|| format!("failed to append to `{}`", self.path.display()))
    }

    /// Loads all valid entries from the ledger, skipping corrupt lines with a warning.
    /// When the same `session_id` appears multiple times, the latest entry wins.
    pub fn load(&self) -> Vec<LedgerEntry> {
        self.load_internal()
    }

    /// Sets or clears the `pinned` flag for `session_id` via an atomic rewrite.
    /// Returns `Ok(true)` if the session was found and updated, `Ok(false)` if not found.
    pub fn set_pinned(&self, session_id: &str, pinned: bool) -> anyhow::Result<bool> {
        if !valid_agy_session_id(session_id) {
            bail!("invalid agy session id `{session_id}`");
        }
        let _guard = self.lock()?;
        let mut entries = self.load_internal();
        let Some(entry) = entries.iter_mut().find(|e| e.session_id == session_id) else {
            return Ok(false);
        };
        entry.pinned = pinned;
        self.atomic_rewrite(&entries)?;
        Ok(true)
    }

    /// Marks `session_id` as failed (extending ephemeral retention for post-mortem inspection).
    /// Returns `Ok(true)` if the session was found and updated, `Ok(false)` if not found.
    pub fn mark_failed(&self, session_id: &str) -> anyhow::Result<bool> {
        if !valid_agy_session_id(session_id) {
            bail!("invalid agy session id `{session_id}`");
        }
        let _guard = self.lock()?;
        let mut entries = self.load_internal();
        let Some(entry) = entries.iter_mut().find(|e| e.session_id == session_id) else {
            return Ok(false);
        };
        entry.failed = true;
        self.atomic_rewrite(&entries)?;
        Ok(true)
    }

    /// Updates `last_used_at` for `session_id` monotonically to at least `now`.
    /// Returns `Ok(true)` if the session was found and updated, `Ok(false)` if not found.
    pub fn touch(&self, session_id: &str, now: u64) -> anyhow::Result<bool> {
        if !valid_agy_session_id(session_id) {
            bail!("invalid agy session id `{session_id}`");
        }
        let _guard = self.lock()?;
        let mut entries = self.load_internal();
        let Some(entry) = entries.iter_mut().find(|e| e.session_id == session_id) else {
            return Ok(false);
        };
        if now > entry.last_used_at {
            entry.last_used_at = now;
            self.atomic_rewrite(&entries)?;
        }
        Ok(true)
    }

    /// Removes all entries whose `session_id` is in `ids` via an atomic rewrite.
    /// Returns the number of entries removed.
    pub fn remove_ids(&self, ids: &HashSet<String>) -> anyhow::Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let _guard = self.lock()?;
        let mut entries = self.load_internal();
        let before = entries.len();
        entries.retain(|e| !ids.contains(&e.session_id));
        let removed = before.saturating_sub(entries.len());
        if removed > 0 {
            self.atomic_rewrite(&entries)?;
        }
        Ok(removed)
    }

    /// Rewrites the ledger atomically with deduplicated, valid entries only.
    pub fn compact(&self) -> anyhow::Result<usize> {
        let _guard = self.lock()?;
        let entries = self.load_internal();
        self.atomic_rewrite(&entries)?;
        Ok(entries.len())
    }

    /// Reads and redacts the `agy` transcript for `session_id` inside `accounts_root`.
    ///
    /// Validates `session_id`, looks up its owning account in the ledger, refuses symlinks and
    /// any path outside `accounts_root` (or inside personal `~/.gemini`), and runs
    /// [`redact_secrets`] before returning.
    pub fn export_transcript(
        &self,
        accounts_root: &Path,
        session_id: &str,
    ) -> anyhow::Result<String> {
        if !valid_agy_session_id(session_id) {
            bail!("invalid agy session id `{session_id}`");
        }
        let entry = self
            .load_internal()
            .into_iter()
            .find(|e| e.session_id == session_id)
            .with_context(|| format!("session `{session_id}` not found in ledger"))?;
        crate::accounts::validate_name(&entry.account)?;

        let canon_root = fs::canonicalize(accounts_root).with_context(|| {
            format!(
                "cannot canonicalize accounts root `{}`",
                accounts_root.display()
            )
        })?;
        if is_personal_gemini_path(&canon_root) || looks_like_personal_gemini(&canon_root) {
            bail!(
                "refusing to export from personal .gemini directory `{}`",
                canon_root.display()
            );
        }

        let mut session_dir = accounts_root.to_path_buf();
        for component in [
            entry.account.as_str(),
            "antigravity-cli",
            "brain",
            session_id,
        ] {
            session_dir.push(component);
            let meta = fs::symlink_metadata(&session_dir).with_context(|| {
                format!("cannot inspect session path `{}`", session_dir.display())
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                bail!(
                    "`{}` must be a real directory and not a symlink",
                    session_dir.display()
                );
            }
        }

        let canon_session = fs::canonicalize(&session_dir).with_context(|| {
            format!(
                "cannot canonicalize session directory `{}`",
                session_dir.display()
            )
        })?;
        if !canon_session.starts_with(&canon_root)
            || is_personal_gemini_path(&canon_session)
            || looks_like_personal_gemini(&canon_session)
        {
            bail!(
                "session directory `{}` escapes accounts root `{}`",
                canon_session.display(),
                canon_root.display()
            );
        }

        for rel in TRANSCRIPT_CANDIDATES {
            if let Some(file) = try_open_transcript_candidate(&canon_session, &canon_root, rel)? {
                let mut buf = Vec::new();
                file.take((MAX_EXPORT_BYTES as u64).saturating_add(1))
                    .read_to_end(&mut buf)
                    .with_context(|| {
                        format!("failed to read transcript for session `{session_id}`")
                    })?;
                if buf.len() > MAX_EXPORT_BYTES {
                    bail!(
                        "transcript for session `{session_id}` exceeds maximum export size \
                         ({MAX_EXPORT_BYTES} bytes)"
                    );
                }
                let raw = String::from_utf8_lossy(&buf);
                return Ok(redact_secrets(&raw));
            }
        }

        bail!("no transcript found for session `{session_id}`")
    }

    fn parent_dir(&self) -> anyhow::Result<&Path> {
        self.path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .with_context(|| {
                format!(
                    "ledger path `{}` has no parent directory",
                    self.path.display()
                )
            })
    }

    fn ensure_parent_dir(&self) -> anyhow::Result<&Path> {
        let parent = self.parent_dir()?;
        match fs::symlink_metadata(parent) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                create_private_dir(parent)
                    .with_context(|| format!("failed to create `{}`", parent.display()))?;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("cannot inspect `{}`", parent.display()));
            }
        }
        check_private_dir(parent)?;
        Ok(parent)
    }

    fn lock(&self) -> anyhow::Result<LockGuard> {
        let parent = self.ensure_parent_dir()?;
        acquire_lock(&parent.join("ledger.lock"))
    }

    fn load_internal(&self) -> Vec<LedgerEntry> {
        let file = match open_read_nofollow(&self.path) {
            Ok(Some(file)) => file,
            Ok(None) => return Vec::new(),
            Err(err) => {
                tracing::warn!(
                    target: "mh::agy_store",
                    path = %self.path.display(),
                    "failed to open agy ledger: {err:#}"
                );
                return Vec::new();
            }
        };
        let meta = match file.metadata() {
            Ok(meta) => meta,
            Err(err) => {
                tracing::warn!(
                    target: "mh::agy_store",
                    path = %self.path.display(),
                    "failed to stat agy ledger: {err}"
                );
                return Vec::new();
            }
        };
        if !meta.file_type().is_file() {
            tracing::warn!(
                target: "mh::agy_store",
                path = %self.path.display(),
                "agy ledger is not a regular file; ignoring"
            );
            return Vec::new();
        }

        let reader = BufReader::new(file);
        let mut entries: Vec<LedgerEntry> = Vec::new();
        let mut index_by_id: HashMap<String, usize> = HashMap::new();

        for (idx, line_res) in reader.lines().enumerate() {
            let line = match line_res {
                Ok(line) => line,
                Err(err) => {
                    tracing::warn!(
                        target: "mh::agy_store",
                        path = %self.path.display(),
                        line = idx + 1,
                        "error reading agy ledger line: {err}"
                    );
                    continue;
                }
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry = match serde_json::from_str::<LedgerEntry>(trimmed) {
                Ok(entry) => entry,
                Err(err) => {
                    tracing::warn!(
                        target: "mh::agy_store",
                        path = %self.path.display(),
                        line = idx + 1,
                        "skipping corrupt agy ledger line: {err}"
                    );
                    continue;
                }
            };
            if !valid_agy_session_id(&entry.session_id) {
                tracing::warn!(
                    target: "mh::agy_store",
                    path = %self.path.display(),
                    line = idx + 1,
                    "skipping agy ledger entry with invalid session_id"
                );
                continue;
            }
            if let Some(&existing_idx) = index_by_id.get(&entry.session_id) {
                if let Some(slot) = entries.get_mut(existing_idx) {
                    *slot = entry;
                }
            } else {
                let pos = entries.len();
                index_by_id.insert(entry.session_id.clone(), pos);
                entries.push(entry);
            }
        }

        entries
    }

    fn atomic_rewrite(&self, entries: &[LedgerEntry]) -> anyhow::Result<()> {
        let parent = self.ensure_parent_dir()?;
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && (meta.file_type().is_symlink() || !meta.file_type().is_file())
        {
            bail!(
                "refusing to replace non-regular ledger path `{}`",
                self.path.display()
            );
        }

        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".ledger.{}.{seq}.tmp", std::process::id()));

        let write_result = (|| -> anyhow::Result<()> {
            let mut file = open_new_private(&tmp)?;
            for entry in entries {
                let line =
                    serde_json::to_string(entry).context("failed to serialize ledger entry")?;
                file.write_all(line.as_bytes())?;
                file.write_all(b"\n")?;
            }
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &self.path)?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_result.with_context(|| format!("failed to write ledger `{}`", self.path.display()))
    }
}

fn try_open_transcript_candidate(
    canon_session: &Path,
    canon_root: &Path,
    rel: &[&str],
) -> anyhow::Result<Option<File>> {
    let mut cur = canon_session.to_path_buf();
    let last_idx = rel.len().saturating_sub(1);
    for (i, part) in rel.iter().enumerate() {
        cur.push(part);
        let meta = match fs::symlink_metadata(&cur) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).with_context(|| format!("cannot inspect `{}`", cur.display()));
            }
        };
        if meta.file_type().is_symlink() {
            bail!("refusing to follow symlink `{}`", cur.display());
        }
        if i < last_idx {
            if !meta.file_type().is_dir() {
                return Ok(None);
            }
        } else if !meta.file_type().is_file() {
            bail!("transcript `{}` is not a regular file", cur.display());
        }
    }

    let canon_file = fs::canonicalize(&cur)
        .with_context(|| format!("cannot canonicalize `{}`", cur.display()))?;
    if !canon_file.starts_with(canon_session) || !canon_file.starts_with(canon_root) {
        bail!(
            "transcript `{}` escapes session directory `{}`",
            canon_file.display(),
            canon_session.display()
        );
    }

    let Some(file) = open_read_nofollow(&canon_file)? else {
        return Ok(None);
    };
    let meta = file
        .metadata()
        .with_context(|| format!("cannot stat `{}`", canon_file.display()))?;
    if !meta.file_type().is_file() {
        bail!(
            "transcript `{}` is not a regular file",
            canon_file.display()
        );
    }
    Ok(Some(file))
}

fn open_read_nofollow(path: &Path) -> anyhow::Result<Option<File>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW);
    match opts.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("failed to open `{}`", path.display())),
    }
}

fn open_append_private(path: &Path) -> anyhow::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
        .with_context(|| format!("failed to open `{}` for append", path.display()))
}

fn open_new_private(path: &Path) -> anyhow::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
        .with_context(|| format!("failed to create `{}`", path.display()))
}

#[cfg(unix)]
struct LockGuard {
    _file: File,
}

#[cfg(not(unix))]
struct LockGuard {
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
    // SAFETY: `file` owns the valid file descriptor for the duration of this call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error()).context("failed to lock agy ledger");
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
            Err(err) => return Err(err).context("failed to lock agy ledger"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(id: &str, account: &str, purpose: &SessionPurpose, ts: u64) -> LedgerEntry {
        LedgerEntry::new(id, account, purpose, ts)
    }

    #[test]
    fn corrupt_jsonl_lines_are_skipped_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let ledger_path = tmp.path().join("agy_sessions/ledger.jsonl");
        let ledger = AgyLedger::open(ledger_path.clone());

        let e1 = sample_entry("aaaa-1111", "alice", &SessionPurpose::Advise, 1000);
        let e2 = sample_entry("bbbb-2222", "alice", &SessionPurpose::Oneshot, 2000);
        ledger.record(&e1).unwrap();
        ledger.record(&e2).unwrap();

        // Inject corrupt JSON, blank lines, and invalid session id directly into the file.
        let mut raw = fs::OpenOptions::new()
            .append(true)
            .open(&ledger_path)
            .unwrap();
        writeln!(raw, "{{not valid json").unwrap();
        writeln!(raw, "   ").unwrap();
        writeln!(
            raw,
            r#"{{"session_id":"../evil","account":"alice","purpose":"advise","class":"ephemeral","created_at":1,"last_used_at":1}}"#
        )
        .unwrap();
        drop(raw);

        let e3 = sample_entry("cccc-3333", "bob", &SessionPurpose::Main, 3000);
        ledger.record(&e3).unwrap();

        let loaded = ledger.load();
        assert_eq!(loaded, vec![e1, e2, e3]);
    }

    #[cfg(unix)]
    #[test]
    fn ledger_enforces_0700_dir_and_0600_file_perms() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("agy_sessions");
        let ledger_path = dir.join("ledger.jsonl");
        let ledger = AgyLedger::open(ledger_path.clone());

        let entry = sample_entry(
            "dead-beef-01",
            "alice",
            &SessionPurpose::Subagent,
            1_700_000_000,
        );
        ledger.record(&entry).unwrap();

        let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(&ledger_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        // Atomic rewrite via set_pinned must preserve 0600 permissions.
        assert!(ledger.set_pinned("dead-beef-01", true).unwrap());
        let rewritten_mode = fs::metadata(&ledger_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(rewritten_mode, 0o600);
    }

    #[test]
    fn pin_unpin_mark_failed_touch_and_remove_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let ledger = AgyLedger::open(tmp.path().join("agy_sessions/ledger.jsonl"));

        let e1 = sample_entry("1111-aaaa", "alice", &SessionPurpose::Advise, 1000);
        let e2 = sample_entry("2222-bbbb", "alice", &SessionPurpose::Oneshot, 2000);
        ledger.record(&e1).unwrap();
        ledger.record(&e2).unwrap();

        assert!(ledger.set_pinned("1111-aaaa", true).unwrap());
        assert!(!ledger.set_pinned("9999-ffff", true).unwrap());
        assert!(ledger.mark_failed("1111-aaaa").unwrap());
        assert!(ledger.touch("1111-aaaa", 5000).unwrap());
        // Monotonic touch ignores older timestamp.
        assert!(ledger.touch("1111-aaaa", 1500).unwrap());

        let loaded = ledger.load();
        assert_eq!(loaded.len(), 2);
        assert!(loaded[0].pinned);
        assert!(loaded[0].failed);
        assert_eq!(loaded[0].last_used_at, 5000);

        assert!(ledger.set_pinned("1111-aaaa", false).unwrap());
        assert!(!ledger.load()[0].pinned);

        let ids: HashSet<String> = ["1111-aaaa".to_string(), "missing-id".to_string()]
            .into_iter()
            .collect();
        assert_eq!(ledger.remove_ids(&ids).unwrap(), 1);
        let remaining = ledger.load();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].session_id, "2222-bbbb");
    }

    #[test]
    fn export_transcript_redacts_secrets_and_checks_boundaries() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts_root = tmp.path().join("accounts");
        let ledger = AgyLedger::open(tmp.path().join("agy_sessions/ledger.jsonl"));

        let sid = "d463dafe-0e61-4914-8a27-a3c86a97055b";
        let logs_dir = accounts_root
            .join("alice")
            .join("antigravity-cli")
            .join("brain")
            .join(sid)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).unwrap();
        fs::write(
            logs_dir.join("transcript.jsonl"),
            "{\"role\":\"user\",\"text\":\"here is mht_topsecret9876543210abcdef token\"}\n",
        )
        .unwrap();

        ledger
            .record(&sample_entry(sid, "alice", &SessionPurpose::Oneshot, 1000))
            .unwrap();

        let exported = ledger.export_transcript(&accounts_root, sid).unwrap();
        assert!(exported.contains("[REDACTED]"));
        assert!(!exported.contains("mht_topsecret9876543210abcdef"));

        // Invalid and missing session ids fail cleanly.
        assert!(ledger.export_transcript(&accounts_root, "../evil").is_err());
        assert!(
            ledger
                .export_transcript(&accounts_root, "0000-0000")
                .is_err()
        );

        // Symlinked transcript is refused.
        #[cfg(unix)]
        {
            let sid2 = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
            let outside = tmp.path().join("outside_secret.txt");
            fs::write(&outside, "secret").unwrap();
            let brain2 = accounts_root
                .join("alice")
                .join("antigravity-cli")
                .join("brain")
                .join(sid2);
            fs::create_dir_all(&brain2).unwrap();
            std::os::unix::fs::symlink(&outside, brain2.join("transcript.jsonl")).unwrap();
            ledger
                .record(&sample_entry(sid2, "alice", &SessionPurpose::Oneshot, 1000))
                .unwrap();
            assert!(ledger.export_transcript(&accounts_root, sid2).is_err());
        }
    }
}
