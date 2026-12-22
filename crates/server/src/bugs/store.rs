//! SQLite persistence layer for `<data>/bugs.db` (`0600`, WAL, `foreign_keys = ON`,
//! `PRAGMA user_version` migrations) and secret-redacting, deduplicating bug ingestion.
//!
//! Security contract (`AGENTS.md` §3):
//! - Every bug report passes through `redact_secrets` -> control-char strip -> UTF-8 byte cap
//!   BEFORE touching SQLite.
//! - File-backed databases refuse symlinks on the parent directory, DB file, `-wal`, and `-shm`,
//!   pre-create with `0600` + `O_NOFOLLOW`, and re-tighten permissions after mutations.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use harness_core::fleet::proto::random_hex;
use harness_core::fleet::redact::redact_secrets;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};

use super::judge::Verdict;
use super::{
    Bug, BugEvent, BugKind, BugOrigin, BugReportInput, BugStatus, GhSync, Severity, Triage,
};
use crate::db::{
    ensure_private_dir, i64_to_u64, refuse_symlink, refuse_symlink_parent, sqlite_sidecar_path,
    tighten_sqlite_files, u64_to_i64, verify_and_tighten_regular_0600,
};

/// Default database filename under the server data directory (`<data>/bugs.db`).
pub const BUGS_DB_FILE_NAME: &str = "bugs.db";

/// Current `PRAGMA user_version` schema version.
pub const SCHEMA_VERSION: u32 = 2;

/// Maximum UTF-8 byte length of a stored bug title.
pub const MAX_TITLE_BYTES: usize = 200;
/// Maximum UTF-8 byte length of a stored bug component.
pub const MAX_COMPONENT_BYTES: usize = 128;
/// Maximum UTF-8 byte length of stored reproduction steps (4 KiB).
pub const MAX_REPRO_BYTES: usize = 4 * 1024;
/// Maximum UTF-8 byte length of a stored error excerpt (8 KiB).
pub const MAX_EXCERPT_BYTES: usize = 8 * 1024;
/// Maximum UTF-8 byte length of a stored reporter identifier.
pub const MAX_REPORTER_BYTES: usize = 128;
/// Maximum UTF-8 byte length of an event detail / closed reason.
const MAX_DETAIL_BYTES: usize = 1024;
/// Default list query row cap.
const DEFAULT_LIST_LIMIT: usize = 50;
/// Classification attempts before a report is left as `failed`.
pub const MAX_TRIAGE_ATTEMPTS: u32 = 3;
/// Maximum list query row cap.
const MAX_LIST_LIMIT: usize = 500;

const V1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS bugs (
    id TEXT PRIMARY KEY,
    fingerprint TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    severity TEXT NOT NULL,
    status TEXT NOT NULL,
    title TEXT NOT NULL,
    component TEXT NOT NULL,
    repro TEXT NOT NULL,
    error_excerpt TEXT NOT NULL,
    reporter TEXT NOT NULL,
    occurrences INTEGER NOT NULL DEFAULT 1,
    attempts INTEGER NOT NULL DEFAULT 0,
    last_attempt_at INTEGER,
    last_seen_at INTEGER NOT NULL,
    gh_sync TEXT NOT NULL DEFAULT 'pending',
    gh_issue_number INTEGER,
    gh_issue_url TEXT,
    fix_handoff_id TEXT,
    closed_reason TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_bugs_status ON bugs(status);
CREATE INDEX IF NOT EXISTS idx_bugs_gh_sync ON bugs(gh_sync);

CREATE TABLE IF NOT EXISTS bug_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    bug_id TEXT NOT NULL REFERENCES bugs(id) ON DELETE CASCADE,
    event_type TEXT NOT NULL,
    actor TEXT NOT NULL,
    detail TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_bug_events_bug_id ON bug_events(bug_id, id);
"#;

const V2_SQL: &str = r#"
ALTER TABLE bugs ADD COLUMN raw_title TEXT NOT NULL DEFAULT '';
ALTER TABLE bugs ADD COLUMN raw_detail TEXT NOT NULL DEFAULT '';
ALTER TABLE bugs ADD COLUMN origin TEXT NOT NULL DEFAULT 'main';
ALTER TABLE bugs ADD COLUMN triage TEXT NOT NULL DEFAULT 'skipped';
ALTER TABLE bugs ADD COLUMN triage_attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE bugs ADD COLUMN triage_next_at INTEGER NOT NULL DEFAULT 0;
ALTER TABLE bugs ADD COLUMN duplicate_of TEXT;
UPDATE bugs SET raw_title = title, raw_detail = repro;
CREATE INDEX IF NOT EXISTS idx_bugs_triage ON bugs(triage, triage_next_at);
"#;

const SELECT_BUG_COLS: &str = "id, fingerprint, kind, severity, status, title, component, repro, \
    error_excerpt, reporter, occurrences, attempts, last_attempt_at, last_seen_at, gh_sync, \
    gh_issue_number, gh_issue_url, fix_handoff_id, closed_reason, created_at, updated_at, \
    origin, triage, triage_attempts, duplicate_of, raw_title, raw_detail";

/// Filter arguments for [`BugStore::list`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BugListFilter {
    pub status: Option<BugStatus>,
    pub kind: Option<BugKind>,
    pub component: Option<String>,
    pub limit: Option<usize>,
}

/// Outcome returned by [`BugStore::report`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportResult {
    pub bug: Bug,
    /// `true` when this report inserted a new fingerprint; `false` when deduplicated.
    pub is_new: bool,
    /// `true` when an existing `fixed` bug was reopened as a regression.
    pub reopened: bool,
}

struct BugStoreInner {
    conn: Mutex<Connection>,
    path: Option<PathBuf>,
    default_gh_sync: GhSync,
}

/// Thread-safe SQLite store for bug reports and append-only bug events.
#[derive(Clone)]
pub struct BugStore {
    inner: Arc<BugStoreInner>,
}

impl std::fmt::Debug for BugStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BugStore")
            .field("path", &self.inner.path)
            .field("default_gh_sync", &self.inner.default_gh_sync)
            .finish()
    }
}

impl BugStore {
    /// Opens (or creates) a `0600` WAL-mode SQLite database at `path` and migrates it.
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        Self::open_with_gh_sync(path, GhSync::Pending)
    }

    /// Opens (or creates) `<data>/bugs.db` with an explicit initial `gh_sync` state for new rows.
    pub fn open_with_gh_sync(
        path: impl AsRef<Path>,
        default_gh_sync: GhSync,
    ) -> anyhow::Result<Self> {
        let path = path.as_ref().to_path_buf();
        refuse_symlink_parent(&path)?;
        refuse_symlink(&path)?;
        refuse_symlink(&sqlite_sidecar_path(&path, "-wal"))?;
        refuse_symlink(&sqlite_sidecar_path(&path, "-shm"))?;

        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure_private_dir(parent)?;
        }
        precreate_private_file(&path)?;
        verify_and_tighten_regular_0600(&path, false)?;

        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conn = Connection::open_with_flags(&path, flags)
            .with_context(|| format!("failed to open bug database {}", path.display()))?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )
        .with_context(|| format!("failed to configure pragmas for {}", path.display()))?;

        tighten_sqlite_files(&path)?;
        migrate(&mut conn)?;
        tighten_sqlite_files(&path)?;

        Ok(Self {
            inner: Arc::new(BugStoreInner {
                conn: Mutex::new(conn),
                path: Some(path),
                default_gh_sync,
            }),
        })
    }

    /// Opens an in-memory SQLite database migrated to the latest schema (for unit tests).
    pub fn open_in_memory() -> anyhow::Result<Self> {
        let mut conn =
            Connection::open_in_memory().context("failed to open in-memory bug database")?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )
        .context("failed to configure in-memory bug database pragmas")?;
        migrate(&mut conn)?;
        Ok(Self {
            inner: Arc::new(BugStoreInner {
                conn: Mutex::new(conn),
                path: None,
                default_gh_sync: GhSync::Pending,
            }),
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.inner.path.as_deref()
    }

    fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let conn = self
            .inner
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("bug store lock poisoned"))?;
        f(&conn)
    }

    fn with_conn_mut<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut conn = self
            .inner
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("bug store lock poisoned"))?;
        let out = f(&mut conn)?;
        if let Some(ref path) = self.inner.path {
            tighten_sqlite_files(path)?;
        }
        Ok(out)
    }

    /// Sanitizes and records a fully classified Main Agent report, deduplicating by fingerprint.
    ///
    /// Pipeline: `redact_secrets` -> control-char strip -> UTF-8 byte cap -> `ON CONFLICT(fingerprint)`
    /// upsert incrementing `occurrences` and reopening `fixed` bugs as regressions while preserving
    /// `attempts`.
    pub fn report(
        &self,
        input: BugReportInput,
        reporter: &str,
        now: u64,
    ) -> anyhow::Result<ReportResult> {
        self.upsert(input, reporter, now, BugOrigin::Main, Triage::Skipped, None)
    }

    /// Like [`Self::report`], but queues a new record for classification.
    pub fn report_for_triage(
        &self,
        input: BugReportInput,
        reporter: &str,
        now: u64,
    ) -> anyhow::Result<ReportResult> {
        self.upsert(input, reporter, now, BugOrigin::Main, Triage::Pending, None)
    }

    /// Records a raw worker-agent report with placeholder classification, queued for triage.
    pub fn report_agent(
        &self,
        title: &str,
        detail: &str,
        reporter: &str,
        now: u64,
    ) -> anyhow::Result<ReportResult> {
        let input = BugReportInput {
            kind: BugKind::Bug,
            severity: Severity::Medium,
            title: title.to_string(),
            component: String::new(),
            repro: String::new(),
            error_excerpt: String::new(),
        };
        self.upsert(
            input,
            reporter,
            now,
            BugOrigin::Agent,
            Triage::Pending,
            Some(detail),
        )
    }

    fn upsert(
        &self,
        input: BugReportInput,
        reporter: &str,
        now: u64,
        origin: BugOrigin,
        triage: Triage,
        detail: Option<&str>,
    ) -> anyhow::Result<ReportResult> {
        let title = sanitize_single_line(&input.title, MAX_TITLE_BYTES);
        if title.is_empty() {
            bail!("bug report title must not be empty");
        }
        let component_raw = sanitize_single_line(&input.component, MAX_COMPONENT_BYTES);
        let component = if component_raw.is_empty() && origin == BugOrigin::Main {
            "unknown".to_string()
        } else {
            component_raw
        };
        let repro = sanitize_multiline(&input.repro, MAX_REPRO_BYTES);
        let error_excerpt = sanitize_multiline(&input.error_excerpt, MAX_EXCERPT_BYTES);
        let reporter_raw = sanitize_single_line(reporter, MAX_REPORTER_BYTES);
        let reporter = if reporter_raw.is_empty() {
            "unknown".to_string()
        } else {
            reporter_raw
        };

        let raw_detail = sanitize_multiline(detail.unwrap_or(&input.repro), MAX_EXCERPT_BYTES);
        let fingerprint_component = if component.is_empty() {
            "unknown"
        } else {
            &component
        };
        let fingerprint = compute_fingerprint(fingerprint_component, input.kind, &title);
        let new_id = format!("bug_{}", random_hex(6));
        let now_i64 = u64_to_i64(now)?;
        let gh_sync = match origin {
            BugOrigin::Main => self.inner.default_gh_sync,
            BugOrigin::Agent => GhSync::Disabled,
        };

        self.with_conn_mut(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .context("failed to start bug report transaction")?;

            let existing: Option<(String, String)> = tx
                .query_row(
                    "SELECT id, status FROM bugs WHERE fingerprint = ?1",
                    params![&fingerprint],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .context("failed to check existing bug fingerprint")?;

            let is_new = existing.is_none();
            let reopened = existing
                .as_ref()
                .is_some_and(|(_, st)| st == BugStatus::Fixed.as_str());

            tx.execute(
                "INSERT INTO bugs (
                    id, fingerprint, kind, severity, status, title, component, repro,
                    error_excerpt, reporter, occurrences, attempts, last_attempt_at,
                    last_seen_at, gh_sync, gh_issue_number, gh_issue_url, fix_handoff_id,
                    closed_reason, created_at, updated_at, origin, triage, raw_title, raw_detail
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                    ?9, ?10, 1, 0, NULL,
                    ?11, ?12, NULL, NULL, NULL,
                    NULL, ?11, ?11, ?13, ?14, ?6, ?15
                 )
                 ON CONFLICT(fingerprint) DO UPDATE SET
                    occurrences = bugs.occurrences + 1,
                    last_seen_at = excluded.last_seen_at,
                    updated_at = excluded.updated_at,
                    status = CASE
                        WHEN bugs.status = 'fixed' THEN 'open'
                        ELSE bugs.status
                    END,
                    closed_reason = CASE
                        WHEN bugs.status = 'fixed' THEN NULL
                        ELSE bugs.closed_reason
                    END",
                params![
                    &new_id,
                    &fingerprint,
                    input.kind.as_str(),
                    input.severity.as_str(),
                    BugStatus::Open.as_str(),
                    &title,
                    &component,
                    &repro,
                    &error_excerpt,
                    &reporter,
                    now_i64,
                    gh_sync.as_str(),
                    origin.as_str(),
                    triage.as_str(),
                    &raw_detail,
                ],
            )
            .context("failed to upsert bug report")?;

            let bug_id = existing.map(|(id, _)| id).unwrap_or(new_id);
            // A repeat of a known duplicate also counts for the bug it duplicates.
            if !is_new {
                tx.execute(
                    "UPDATE bugs SET occurrences = occurrences + 1, last_seen_at = ?1
                     WHERE id = (SELECT duplicate_of FROM bugs WHERE id = ?2)",
                    params![now_i64, &bug_id],
                )
                .context("failed to count duplicate occurrence")?;
            }
            let (event_type, detail) = if is_new {
                (
                    "reported",
                    format!("kind={} severity={}", input.kind, input.severity),
                )
            } else if reopened {
                (
                    "reopened_regression",
                    "regression observed on previously fixed bug; attempts preserved".to_string(),
                )
            } else {
                ("occurrence", "duplicate report merged".to_string())
            };

            insert_event_tx(&tx, &bug_id, event_type, &reporter, &detail, now_i64)?;
            let bug = query_bug_by_id(&tx, &bug_id)?
                .ok_or_else(|| anyhow::anyhow!("bug `{bug_id}` disappeared after upsert"))?;
            tx.commit().context("failed to commit bug report")?;

            Ok(ReportResult {
                bug,
                is_new,
                reopened,
            })
        })
    }

    /// Oldest report that is due for classification.
    pub fn next_triage(&self, now: u64) -> anyhow::Result<Option<Bug>> {
        let now_i64 = u64_to_i64(now)?;
        let sql = format!(
            "SELECT {SELECT_BUG_COLS} FROM bugs \
             WHERE triage = 'pending' AND triage_next_at <= ?1 \
             ORDER BY created_at ASC, id ASC LIMIT 1"
        );
        self.with_conn(|conn| {
            conn.query_row(&sql, params![now_i64], row_to_bug)
                .optional()
                .context("failed to query pending triage")
        })
    }

    /// `(id, title, component)` of unresolved bugs a new report may duplicate.
    pub fn duplicate_candidates(
        &self,
        exclude_id: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<(String, String, String)>> {
        let limit_i64 = u64_to_i64(limit.clamp(1, MAX_LIST_LIMIT) as u64)?;
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, title, component FROM bugs
                     WHERE status IN ('open', 'fixing', 'needs_human')
                       AND duplicate_of IS NULL AND id != ?1
                     ORDER BY updated_at DESC, id ASC LIMIT ?2",
                )
                .context("failed to prepare duplicate candidates")?;
            let rows = stmt
                .query_map(params![exclude_id, limit_i64], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .context("failed to query duplicate candidates")?;
            rows.collect::<Result<Vec<_>, _>>()
                .context("failed to decode duplicate candidates")
        })
    }

    /// Stores the judge's classification of a pending report. A duplicate of an existing bug
    /// closes this (still open) report and counts its occurrences on the target; no other bug is
    /// touched. Returns `None` when the report is no longer pending.
    pub fn apply_triage(
        &self,
        id: &str,
        verdict: &Verdict,
        now: u64,
    ) -> anyhow::Result<Option<Bug>> {
        let title = sanitize_single_line(&verdict.title, MAX_TITLE_BYTES);
        let component = sanitize_single_line(&verdict.component, MAX_COMPONENT_BYTES);
        let summary = sanitize_multiline(&verdict.summary, MAX_REPRO_BYTES);
        let now_i64 = u64_to_i64(now)?;

        self.with_conn_mut(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .context("failed to start apply_triage tx")?;
            let changed = tx
                .execute(
                    "UPDATE bugs SET kind = ?1, severity = ?2, component = ?3, title = ?4,
                         repro = ?5, triage = 'done', updated_at = ?6
                     WHERE id = ?7 AND triage = 'pending'",
                    params![
                        verdict.kind.as_str(),
                        verdict.severity.as_str(),
                        &component,
                        &title,
                        &summary,
                        now_i64,
                        id,
                    ],
                )
                .context("failed to store triage")?;
            if changed == 0 {
                return Ok(None);
            }
            insert_event_tx(
                &tx,
                id,
                "triaged",
                "judge",
                &format!("kind={} severity={}", verdict.kind, verdict.severity),
                now_i64,
            )?;
            if let Some(target) = verdict.duplicate_of.as_deref()
                && target != id
                && query_bug_by_id(&tx, target)?.is_some_and(|t| t.duplicate_of.is_none())
            {
                let reason = format!("duplicate of {target}");
                let closed = tx
                    .execute(
                        "UPDATE bugs SET status = 'wontfix', duplicate_of = ?1, closed_reason = ?2
                         WHERE id = ?3 AND status = 'open'",
                        params![target, &reason, id],
                    )
                    .context("failed to close duplicate")?;
                if closed > 0 {
                    tx.execute(
                        "UPDATE bugs SET
                             occurrences = occurrences
                                 + (SELECT occurrences FROM bugs WHERE id = ?1),
                             last_seen_at = ?2
                         WHERE id = ?3",
                        params![id, now_i64, target],
                    )
                    .context("failed to count duplicate occurrences")?;
                    insert_event_tx(&tx, id, "status_changed", "judge", &reason, now_i64)?;
                }
            }
            let bug = query_bug_by_id(&tx, id)?;
            tx.commit().context("failed to commit apply_triage")?;
            Ok(bug)
        })
    }

    /// Records a failed classification attempt, delaying the next one. Returns the bug once it
    /// is given up on (`permanent`, or [`MAX_TRIAGE_ATTEMPTS`] reached).
    pub fn fail_triage(&self, id: &str, permanent: bool, now: u64) -> anyhow::Result<Option<Bug>> {
        let now_i64 = u64_to_i64(now)?;
        self.with_conn_mut(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .context("failed to start fail_triage tx")?;
            let Some(bug) = query_bug_by_id(&tx, id)?.filter(|b| b.triage == Triage::Pending)
            else {
                return Ok(None);
            };
            let attempts = bug.triage_attempts.saturating_add(1);
            let give_up = permanent || attempts >= MAX_TRIAGE_ATTEMPTS;
            let state = if give_up {
                Triage::Failed
            } else {
                Triage::Pending
            };
            // 1 min, then 30 min: a used-up quota needs time.
            let delay = if attempts <= 1 { 60 } else { 1800 };
            tx.execute(
                "UPDATE bugs SET triage = ?1, triage_attempts = ?2, triage_next_at = ?3,
                     updated_at = ?4 WHERE id = ?5",
                params![
                    state.as_str(),
                    i64::from(attempts),
                    now_i64.saturating_add(delay),
                    now_i64,
                    id
                ],
            )
            .context("failed to record triage failure")?;
            insert_event_tx(
                &tx,
                id,
                "triage_failed",
                "judge",
                &format!("attempt={attempts} state={}", state.as_str()),
                now_i64,
            )?;
            let bug = query_bug_by_id(&tx, id)?;
            tx.commit().context("failed to commit fail_triage")?;
            Ok(bug.filter(|_| give_up))
        })
    }

    /// Lists bugs matching `filter`, newest updated first.
    pub fn list(&self, filter: BugListFilter) -> anyhow::Result<Vec<Bug>> {
        let status_str = filter.status.map(BugStatus::as_str);
        let kind_str = filter.kind.map(BugKind::as_str);
        let limit = filter
            .limit
            .unwrap_or(DEFAULT_LIST_LIMIT)
            .clamp(1, MAX_LIST_LIMIT);
        let limit_i64 = u64_to_i64(limit as u64)?;
        let sql = format!(
            "SELECT {SELECT_BUG_COLS} FROM bugs \
             WHERE (?1 IS NULL OR status = ?1) \
               AND (?2 IS NULL OR kind = ?2) \
               AND (?3 IS NULL OR component = ?3) \
             ORDER BY updated_at DESC, created_at DESC, id ASC \
             LIMIT ?4"
        );

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql).context("failed to prepare bug list")?;
            let rows = stmt
                .query_map(
                    params![status_str, kind_str, filter.component.as_deref(), limit_i64],
                    row_to_bug,
                )
                .context("failed to query bugs")?;
            rows.collect::<Result<Vec<_>, _>>()
                .context("failed to decode bug rows")
        })
    }

    /// Looks up a single bug by `id`.
    pub fn get(&self, id: &str) -> anyhow::Result<Option<Bug>> {
        self.with_conn(|conn| query_bug_by_id(conn, id))
    }

    /// Looks up a single bug by `fingerprint`.
    pub fn get_by_fingerprint(&self, fingerprint: &str) -> anyhow::Result<Option<Bug>> {
        let sql = format!("SELECT {SELECT_BUG_COLS} FROM bugs WHERE fingerprint = ?1");
        self.with_conn(|conn| {
            conn.query_row(&sql, params![fingerprint], row_to_bug)
                .optional()
                .context("failed to query bug by fingerprint")
        })
    }

    /// Updates a bug's lifecycle `status` (and optional `closed_reason`) and appends an audit event.
    pub fn set_status(
        &self,
        id: &str,
        status: BugStatus,
        actor: &str,
        reason: Option<&str>,
        now: u64,
    ) -> anyhow::Result<Option<Bug>> {
        let actor = sanitize_actor(actor);
        let clean_reason = reason
            .map(|r| sanitize_single_line(r, MAX_DETAIL_BYTES))
            .filter(|r| !r.is_empty());
        let now_i64 = u64_to_i64(now)?;

        self.with_conn_mut(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .context("failed to start set_status tx")?;
            let changed = tx
                .execute(
                    "UPDATE bugs SET status = ?1, closed_reason = ?2, updated_at = ?3 WHERE id = ?4",
                    params![status.as_str(), clean_reason.as_deref(), now_i64, id],
                )
                .context("failed to update bug status")?;
            if changed == 0 {
                return Ok(None);
            }
            let detail = match clean_reason.as_deref() {
                Some(r) => format!("status={} reason={r}", status.as_str()),
                None => format!("status={}", status.as_str()),
            };
            insert_event_tx(&tx, id, "status_changed", &actor, &detail, now_i64)?;
            let bug = query_bug_by_id(&tx, id)?;
            tx.commit().context("failed to commit set_status")?;
            Ok(bug)
        })
    }

    /// Records an auto-fix attempt: increments `attempts`, sets `status = 'fixing'`,
    /// `last_attempt_at = now`, `fix_handoff_id`, and appends a `"fix_attempt"` event.
    pub fn record_attempt(
        &self,
        id: &str,
        handoff_id: Option<&str>,
        actor: &str,
        now: u64,
    ) -> anyhow::Result<Option<Bug>> {
        let actor = sanitize_actor(actor);
        let clean_handoff = handoff_id
            .map(|h| sanitize_single_line(h, MAX_COMPONENT_BYTES))
            .filter(|h| !h.is_empty());
        let now_i64 = u64_to_i64(now)?;

        self.with_conn_mut(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .context("failed to start record_attempt tx")?;
            let changed = tx
                .execute(
                    "UPDATE bugs
                     SET status = ?1,
                         attempts = attempts + 1,
                         last_attempt_at = ?2,
                         fix_handoff_id = ?3,
                         updated_at = ?2
                     WHERE id = ?4",
                    params![
                        BugStatus::Fixing.as_str(),
                        now_i64,
                        clean_handoff.as_deref(),
                        id,
                    ],
                )
                .context("failed to record bug fix attempt")?;
            if changed == 0 {
                return Ok(None);
            }
            let detail = match clean_handoff.as_deref() {
                Some(h) => format!("handoff_id={h}"),
                None => "fix attempt started".to_string(),
            };
            insert_event_tx(&tx, id, "fix_attempt", &actor, &detail, now_i64)?;
            let bug = query_bug_by_id(&tx, id)?;
            tx.commit().context("failed to commit record_attempt")?;
            Ok(bug)
        })
    }

    /// Persists the Middle Manager `handoff_id` associated with an in-progress fix attempt
    /// and appends a `"fix_handoff_linked"` audit event.
    pub fn set_fix_handoff_id(
        &self,
        id: &str,
        handoff_id: &str,
        now: u64,
    ) -> anyhow::Result<Option<Bug>> {
        let clean_handoff = sanitize_single_line(handoff_id, MAX_COMPONENT_BYTES);
        if clean_handoff.is_empty() {
            bail!("fix handoff id must not be empty");
        }
        let now_i64 = u64_to_i64(now)?;
        self.with_conn_mut(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .context("failed to start set_fix_handoff_id tx")?;
            let changed = tx
                .execute(
                    "UPDATE bugs
                     SET fix_handoff_id = ?1,
                         updated_at = ?2
                     WHERE id = ?3",
                    params![&clean_handoff, now_i64, id],
                )
                .context("failed to set fix_handoff_id")?;
            if changed == 0 {
                return Ok(None);
            }
            insert_event_tx(
                &tx,
                id,
                "fix_handoff_linked",
                "system",
                &format!("handoff_id={clean_handoff}"),
                now_i64,
            )?;
            let bug = query_bug_by_id(&tx, id)?;
            tx.commit().context("failed to commit set_fix_handoff_id")?;
            Ok(bug)
        })
    }

    /// Attaches a created GitHub issue number & URL and marks `gh_sync = 'done'`.
    pub fn set_gh_issue(
        &self,
        id: &str,
        issue_number: u64,
        issue_url: &str,
        now: u64,
    ) -> anyhow::Result<Option<Bug>> {
        let url = sanitize_single_line(issue_url, MAX_DETAIL_BYTES);
        if url.is_empty() {
            bail!("GitHub issue URL must not be empty");
        }
        let issue_i64 = u64_to_i64(issue_number)?;
        let now_i64 = u64_to_i64(now)?;

        self.with_conn_mut(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .context("failed to start set_gh_issue tx")?;
            let changed = tx
                .execute(
                    "UPDATE bugs
                     SET gh_sync = ?1,
                         gh_issue_number = ?2,
                         gh_issue_url = ?3,
                         updated_at = ?4
                     WHERE id = ?5",
                    params![GhSync::Done.as_str(), issue_i64, &url, now_i64, id],
                )
                .context("failed to store GitHub issue link")?;
            if changed == 0 {
                return Ok(None);
            }
            insert_event_tx(
                &tx,
                id,
                "gh_issue_created",
                "system",
                &format!("#{issue_number} {url}"),
                now_i64,
            )?;
            let bug = query_bug_by_id(&tx, id)?;
            tx.commit().context("failed to commit set_gh_issue")?;
            Ok(bug)
        })
    }

    /// Returns bugs awaiting GitHub issue creation (`gh_sync = 'pending'`), oldest first.
    pub fn pending_gh_sync(&self, limit: usize) -> anyhow::Result<Vec<Bug>> {
        let limit_i64 = u64_to_i64(limit.clamp(1, MAX_LIST_LIMIT) as u64)?;
        let sql = format!(
            "SELECT {SELECT_BUG_COLS} FROM bugs \
             WHERE gh_sync = ?1 AND origin = 'main' \
             ORDER BY created_at ASC, id ASC \
             LIMIT ?2"
        );
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(&sql)
                .context("failed to prepare pending_gh_sync query")?;
            let rows = stmt
                .query_map(params![GhSync::Pending.as_str(), limit_i64], row_to_bug)
                .context("failed to query pending_gh_sync bugs")?;
            rows.collect::<Result<Vec<_>, _>>()
                .context("failed to decode pending_gh_sync rows")
        })
    }

    /// Updates `gh_sync` status for `id` and records an audit event.
    pub fn mark_gh_sync(
        &self,
        id: &str,
        sync: GhSync,
        detail: Option<&str>,
        now: u64,
    ) -> anyhow::Result<Option<Bug>> {
        let clean_detail = detail
            .map(|d| sanitize_single_line(d, MAX_DETAIL_BYTES))
            .filter(|d| !d.is_empty());
        let now_i64 = u64_to_i64(now)?;

        self.with_conn_mut(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .context("failed to start mark_gh_sync tx")?;
            let changed = tx
                .execute(
                    "UPDATE bugs SET gh_sync = ?1, updated_at = ?2 WHERE id = ?3",
                    params![sync.as_str(), now_i64, id],
                )
                .context("failed to update gh_sync")?;
            if changed == 0 {
                return Ok(None);
            }
            let ev_detail = match clean_detail.as_deref() {
                Some(d) => format!("gh_sync={} ({d})", sync.as_str()),
                None => format!("gh_sync={}", sync.as_str()),
            };
            insert_event_tx(&tx, id, "gh_sync", "system", &ev_detail, now_i64)?;
            let bug = query_bug_by_id(&tx, id)?;
            tx.commit().context("failed to commit mark_gh_sync")?;
            Ok(bug)
        })
    }

    /// Appends a redacted event record for `bug_id`.
    pub fn append_event(
        &self,
        bug_id: &str,
        event_type: &str,
        actor: &str,
        detail: &str,
        now: u64,
    ) -> anyhow::Result<BugEvent> {
        let clean_type = sanitize_single_line(event_type, 64);
        if clean_type.is_empty() {
            bail!("bug event_type must not be empty");
        }
        let clean_actor = sanitize_actor(actor);
        let clean_detail = sanitize_single_line(detail, MAX_DETAIL_BYTES);
        let now_i64 = u64_to_i64(now)?;

        self.with_conn_mut(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .context("failed to start append_event tx")?;
            let ev_id = insert_event_tx(
                &tx,
                bug_id,
                &clean_type,
                &clean_actor,
                &clean_detail,
                now_i64,
            )?;
            tx.commit().context("failed to commit append_event")?;
            Ok(BugEvent {
                id: ev_id,
                bug_id: bug_id.to_string(),
                event_type: clean_type,
                actor: clean_actor,
                detail: clean_detail,
                created_at: now,
            })
        })
    }

    /// Returns all append-only events recorded for `bug_id`, oldest first.
    pub fn events_for(&self, bug_id: &str) -> anyhow::Result<Vec<BugEvent>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, bug_id, event_type, actor, detail, created_at
                     FROM bug_events
                     WHERE bug_id = ?1
                     ORDER BY id ASC",
                )
                .context("failed to prepare bug_events query")?;
            let rows = stmt
                .query_map(params![bug_id], |row| {
                    Ok(BugEvent {
                        id: row.get(0)?,
                        bug_id: row.get(1)?,
                        event_type: row.get(2)?,
                        actor: row.get(3)?,
                        detail: row.get(4)?,
                        created_at: i64_to_u64(row.get(5)?)?,
                    })
                })
                .context("failed to query bug_events")?;
            rows.collect::<Result<Vec<_>, _>>()
                .context("failed to decode bug_events rows")
        })
    }
}

/// Computes a stable SHA-256 deduplication fingerprint over normalized `(component, kind, title)`.
///
/// Normalization lowercases text, collapses whitespace, and replaces filesystem paths, UUIDs,
/// hex literals/identifiers, and decimal digit sequences with `#`.
pub fn compute_fingerprint(component: &str, kind: BugKind, title: &str) -> String {
    let norm_component = normalize_for_fingerprint(component);
    let norm_title = normalize_for_fingerprint(title);
    let payload = format!("{norm_component}\n{}\n{norm_title}", kind.as_str());
    let digest = ring::digest::digest(&ring::digest::SHA256, payload.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

fn normalize_for_fingerprint(text: &str) -> String {
    let lower = text.to_lowercase();
    let bytes = lower.as_bytes();
    let len = bytes.len();
    let mut raw = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        // 1. Absolute or dot/home-relative filesystem paths: /foo/bar, ~/foo, ./foo, ../foo
        if is_path_start(&lower, i) {
            let mut end = i;
            while end < len && !is_path_delimiter(bytes[end]) {
                end += 1;
            }
            raw.push('#');
            i = end;
            continue;
        }

        // 2. UUID: 8-4-4-4-12 hex digits
        if is_uuid_at(bytes, i) {
            raw.push('#');
            i += 36;
            continue;
        }

        // 3. 0x... hex literals
        if i + 2 < len
            && bytes[i] == b'0'
            && bytes[i + 1] == b'x'
            && bytes[i + 2].is_ascii_hexdigit()
            && is_token_boundary_before(bytes, i)
        {
            let mut end = i + 2;
            while end < len && bytes[end].is_ascii_hexdigit() {
                end += 1;
            }
            raw.push('#');
            i = end;
            continue;
        }

        // 4. Standalone hex hashes/IDs (>=6 hex chars with a digit, or >=8 pure hex chars)
        if bytes[i].is_ascii_hexdigit() && is_token_boundary_before(bytes, i) {
            let mut end = i;
            let mut has_digit = false;
            while end < len && bytes[end].is_ascii_hexdigit() {
                if bytes[end].is_ascii_digit() {
                    has_digit = true;
                }
                end += 1;
            }
            let hex_len = end - i;
            let boundary_after = end == len || !bytes[end].is_ascii_alphanumeric();
            if boundary_after && ((hex_len >= 6 && has_digit) || hex_len >= 8) {
                raw.push('#');
                i = end;
                continue;
            }
        }

        // 5. Decimal digit runs
        if bytes[i].is_ascii_digit() {
            let mut end = i;
            while end < len && bytes[end].is_ascii_digit() {
                end += 1;
            }
            raw.push('#');
            i = end;
            continue;
        }

        if let Some(ch) = lower[i..].chars().next() {
            raw.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    // Collapse whitespace runs to a single ASCII space and trim.
    let mut out = String::with_capacity(raw.len());
    let mut in_ws = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() && !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            in_ws = false;
            out.push(ch);
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn is_token_boundary_before(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric()
}

fn is_path_delimiter(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b')' | b']' | b'}' | b'"' | b'\'' | b',' | b';' | b'`' | b'<' | b'>'
        )
}

fn is_path_start(s: &str, idx: usize) -> bool {
    let bytes = s.as_bytes();
    let prev_ok = idx == 0
        || bytes[idx - 1].is_ascii_whitespace()
        || matches!(
            bytes[idx - 1],
            b'(' | b'[' | b'{' | b'"' | b'\'' | b'=' | b':' | b',' | b'`'
        );
    if !prev_ok {
        return false;
    }
    let rest = &s[idx..];
    if rest.starts_with("~/") || rest.starts_with("./") || rest.starts_with("../") {
        return true;
    }
    bytes[idx] == b'/'
        && idx + 1 < bytes.len()
        && !is_path_delimiter(bytes[idx + 1])
        && bytes[idx + 1] != b'/'
}

fn is_uuid_at(bytes: &[u8], idx: usize) -> bool {
    if idx + 36 > bytes.len() || !is_token_boundary_before(bytes, idx) {
        return false;
    }
    let after = idx + 36;
    if after < bytes.len() && bytes[after].is_ascii_alphanumeric() {
        return false;
    }
    let slice = &bytes[idx..after];
    for (pos, &b) in slice.iter().enumerate() {
        if matches!(pos, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn sanitize_single_line(raw: &str, max_bytes: usize) -> String {
    let redacted = redact_secrets(raw);
    let mut cleaned = String::with_capacity(redacted.len().min(max_bytes));
    let mut prev_space = false;
    for ch in redacted.chars() {
        let mapped = match ch {
            '\r' | '\n' | '\t' => ' ',
            c if c.is_control() => continue,
            c => c,
        };
        if mapped == ' ' {
            if !cleaned.is_empty() && !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            prev_space = false;
            cleaned.push(mapped);
        }
    }
    let trimmed = cleaned.trim();
    truncate_utf8_bytes(trimmed, max_bytes).trim().to_string()
}

fn sanitize_multiline(raw: &str, max_bytes: usize) -> String {
    let redacted = redact_secrets(raw);
    let mut cleaned = String::with_capacity(redacted.len().min(max_bytes));
    let mut chars = redacted.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                cleaned.push('\n');
            }
            '\n' | '\t' => cleaned.push(ch),
            c if c.is_control() => {}
            c => cleaned.push(c),
        }
    }
    truncate_utf8_bytes(cleaned.trim(), max_bytes).to_string()
}

fn sanitize_actor(actor: &str) -> String {
    let s = sanitize_single_line(actor, MAX_REPORTER_BYTES);
    if s.is_empty() {
        "system".to_string()
    } else {
        s
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn precreate_private_file(path: &Path) -> anyhow::Result<()> {
    refuse_symlink(path)?;
    match std::fs::symlink_metadata(path) {
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("failed to stat {}", path.display())),
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    match opts.open(path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            refuse_symlink(path)?;
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("failed to create bug db {}", path.display())),
    }
}

fn migrate(conn: &mut Connection) -> anyhow::Result<()> {
    let raw_ver: i64 = conn
        .query_row("PRAGMA user_version", params![], |row| row.get(0))
        .context("failed to read bugs.db user_version")?;
    let current = u32::try_from(raw_ver)
        .with_context(|| format!("invalid bugs.db user_version {raw_ver}"))?;
    if current > SCHEMA_VERSION {
        bail!(
            "bugs.db schema version {current} is newer than supported version {SCHEMA_VERSION} (downgrade refused)"
        );
    }
    if current == SCHEMA_VERSION {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("failed to start bugs.db migration transaction")?;
    // Re-read under the write lock: the column additions must not run twice.
    let current: i64 = tx
        .query_row("PRAGMA user_version", params![], |row| row.get(0))
        .context("failed to re-read bugs.db user_version")?;
    if current < 1 {
        tx.execute_batch(V1_SQL)
            .context("failed to apply bugs.db v1 schema")?;
    }
    if current < 2 {
        tx.execute_batch(V2_SQL)
            .context("failed to apply bugs.db v2 schema")?;
    }
    tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))
        .context("failed to update bugs.db user_version")?;
    tx.commit().context("failed to commit bugs.db migration")?;
    Ok(())
}

fn insert_event_tx(
    conn: &Connection,
    bug_id: &str,
    event_type: &str,
    actor: &str,
    detail: &str,
    now_i64: i64,
) -> anyhow::Result<i64> {
    conn.execute(
        "INSERT INTO bug_events (bug_id, event_type, actor, detail, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![bug_id, event_type, actor, detail, now_i64],
    )
    .context("failed to insert bug_events row")?;
    Ok(conn.last_insert_rowid())
}

fn query_bug_by_id(conn: &Connection, id: &str) -> anyhow::Result<Option<Bug>> {
    let sql = format!("SELECT {SELECT_BUG_COLS} FROM bugs WHERE id = ?1");
    conn.query_row(&sql, params![id], row_to_bug)
        .optional()
        .context("failed to query bug by id")
}

fn invalid_col(col: usize, msg: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        col,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(ErrorKind::InvalidData, msg)),
    )
}

fn row_to_bug(row: &Row<'_>) -> rusqlite::Result<Bug> {
    let kind_raw: String = row.get(2)?;
    let kind = BugKind::from_str(&kind_raw).map_err(|e| invalid_col(2, e.to_string()))?;

    let sev_raw: String = row.get(3)?;
    let severity = Severity::from_str(&sev_raw).map_err(|e| invalid_col(3, e.to_string()))?;

    let status_raw: String = row.get(4)?;
    let status = BugStatus::from_str(&status_raw).map_err(|e| invalid_col(4, e.to_string()))?;

    let occurrences = i64_to_u64(row.get(10)?)?;
    let attempts_u64 = i64_to_u64(row.get(11)?)?;
    let attempts = u32::try_from(attempts_u64)
        .map_err(|_| invalid_col(11, format!("attempts out of range: {attempts_u64}")))?;

    let last_attempt_at = row.get::<_, Option<i64>>(12)?.map(i64_to_u64).transpose()?;
    let last_seen_at = i64_to_u64(row.get(13)?)?;

    let gh_sync_raw: String = row.get(14)?;
    let gh_sync = GhSync::from_str(&gh_sync_raw).map_err(|e| invalid_col(14, e.to_string()))?;

    let gh_issue_number = row.get::<_, Option<i64>>(15)?.map(i64_to_u64).transpose()?;

    let created_at = i64_to_u64(row.get(19)?)?;
    let updated_at = i64_to_u64(row.get(20)?)?;

    let origin_raw: String = row.get(21)?;
    let origin = BugOrigin::from_str(&origin_raw).map_err(|e| invalid_col(21, e.to_string()))?;
    let triage_raw: String = row.get(22)?;
    let triage = Triage::from_str(&triage_raw).map_err(|e| invalid_col(22, e.to_string()))?;
    let triage_attempts = u32::try_from(i64_to_u64(row.get(23)?)?)
        .map_err(|_| invalid_col(23, "triage_attempts out of range".to_string()))?;

    Ok(Bug {
        id: row.get(0)?,
        fingerprint: row.get(1)?,
        kind,
        severity,
        status,
        title: row.get(5)?,
        component: row.get(6)?,
        repro: row.get(7)?,
        error_excerpt: row.get(8)?,
        reporter: row.get(9)?,
        occurrences,
        attempts,
        last_attempt_at,
        last_seen_at,
        gh_sync,
        gh_issue_number,
        gh_issue_url: row.get(16)?,
        fix_handoff_id: row.get(17)?,
        closed_reason: row.get(18)?,
        created_at,
        updated_at,
        origin,
        triage,
        triage_attempts,
        duplicate_of: row.get(24)?,
        raw_title: row.get(25)?,
        raw_detail: row.get(26)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input(title: &str) -> BugReportInput {
        BugReportInput {
            kind: BugKind::Bug,
            severity: Severity::High,
            title: title.to_string(),
            component: "telegram/render".to_string(),
            repro: "Send a long message with emoji".to_string(),
            error_excerpt: "panicked at line 42".to_string(),
        }
    }

    #[test]
    fn fingerprint_stability_across_noise() {
        let a = compute_fingerprint(
            "Telegram/Render",
            BugKind::Bug,
            "Crash at /home/alice/proj/foo.rs:42 for uuid 550e8400-e29b-41d4-a716-446655440000 hex 0xdeadbeef (code 503)",
        );
        let b = compute_fingerprint(
            "  telegram/render  ",
            BugKind::Bug,
            "crash   at /var/tmp/other/bar.rs:999 for uuid 11111111-2222-3333-4444-555555555555 hex 0x0123abcd (code 404)",
        );
        assert_eq!(a.len(), 64);
        assert_eq!(a, b);

        // Distinct kind or title produces a different fingerprint.
        let diff_kind = compute_fingerprint(
            "telegram/render",
            BugKind::Limitation,
            "Crash at /home/alice/proj/foo.rs:42 for uuid 550e8400-e29b-41d4-a716-446655440000 hex 0xdeadbeef (code 503)",
        );
        assert_ne!(a, diff_kind);

        let diff_title = compute_fingerprint(
            "telegram/render",
            BugKind::Bug,
            "WebSocket keepalive timeout on idle link",
        );
        assert_ne!(a, diff_title);
    }

    #[test]
    fn dedup_and_occurrence_increment() {
        let store = BugStore::open_in_memory().unwrap();
        let r1 = store
            .report(
                sample_input("Timeout after 30s on /tmp/run1/sock"),
                "main-agent",
                1000,
            )
            .unwrap();
        assert!(r1.is_new);
        assert!(!r1.reopened);
        assert_eq!(r1.bug.occurrences, 1);
        assert_eq!(r1.bug.status, BugStatus::Open);

        let r2 = store
            .report(
                sample_input("Timeout after 90s on /tmp/run2/sock"),
                "project-mm",
                1200,
            )
            .unwrap();
        assert!(!r2.is_new);
        assert!(!r2.reopened);
        assert_eq!(r2.bug.id, r1.bug.id);
        assert_eq!(r2.bug.occurrences, 2);
        assert_eq!(r2.bug.last_seen_at, 1200);

        let events = store.events_for(&r1.bug.id).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type, "reported");
        assert_eq!(events[1].event_type, "occurrence");
    }

    #[test]
    fn secret_redaction_control_chars_and_size_caps() {
        let store = BugStore::open_in_memory().unwrap();
        let input = BugReportInput {
            kind: BugKind::Bug,
            severity: Severity::Critical,
            title: format!(
                "Auth fail\x00\x1b[31m token=mht_supersecret1234567890 {}",
                "x".repeat(300)
            ),
            component: "server\x07/api".to_string(),
            repro: format!(
                "Authorization: Bearer topsecretvalue\r\n{}",
                "a".repeat(MAX_REPRO_BYTES + 500)
            ),
            error_excerpt: format!(
                "ghp_secretgithubtoken1234567890\x00\n{}",
                "e".repeat(MAX_EXCERPT_BYTES + 500)
            ),
        };

        let res = store.report(input, "agent\x001", 2000).unwrap();
        let b = &res.bug;
        assert!(!b.title.contains("mht_supersecret"));
        assert!(!b.title.contains('\x00'));
        assert!(!b.title.contains('\x1b'));
        assert!(b.title.len() <= MAX_TITLE_BYTES);

        assert!(!b.repro.contains("topsecretvalue"));
        assert!(!b.repro.contains('\r'));
        assert!(b.repro.len() <= MAX_REPRO_BYTES);

        assert!(!b.error_excerpt.contains("ghp_secretgithubtoken"));
        assert!(!b.error_excerpt.contains('\x00'));
        assert!(b.error_excerpt.len() <= MAX_EXCERPT_BYTES);

        assert_eq!(b.component, "server/api");
        assert_eq!(b.reporter, "agent1");
    }

    #[test]
    fn regression_reopen_preserves_attempts() {
        let store = BugStore::open_in_memory().unwrap();
        let r1 = store
            .report(sample_input("Parser panics on empty header"), "mm", 100)
            .unwrap();
        let id = r1.bug.id.clone();

        let fixing = store
            .record_attempt(&id, Some("ho_123"), "autofix", 200)
            .unwrap()
            .unwrap();
        assert_eq!(fixing.status, BugStatus::Fixing);
        assert_eq!(fixing.attempts, 1);
        assert_eq!(fixing.last_attempt_at, Some(200));

        let fixed = store
            .set_status(&id, BugStatus::Fixed, "system", Some("verified"), 300)
            .unwrap()
            .unwrap();
        assert_eq!(fixed.status, BugStatus::Fixed);
        assert_eq!(fixed.closed_reason.as_deref(), Some("verified"));

        // Same bug happens again -> reopened as regression, attempts preserved!
        let r2 = store
            .report(sample_input("Parser panics on empty header"), "mm", 400)
            .unwrap();
        assert!(!r2.is_new);
        assert!(r2.reopened);
        assert_eq!(r2.bug.id, id);
        assert_eq!(r2.bug.status, BugStatus::Open);
        assert_eq!(r2.bug.attempts, 1);
        assert_eq!(r2.bug.occurrences, 2);
        assert!(r2.bug.closed_reason.is_none());

        let events = store.events_for(&id).unwrap();
        assert!(events.iter().any(|e| e.event_type == "reopened_regression"));
    }

    #[test]
    fn list_and_gh_sync_helpers() {
        let store = BugStore::open_in_memory().unwrap();
        let b1 = store
            .report(sample_input("First bug"), "r1", 100)
            .unwrap()
            .bug;
        let b2 = store
            .report(
                BugReportInput {
                    kind: BugKind::Limitation,
                    severity: Severity::Low,
                    title: "Cannot bypass bwrap".into(),
                    component: "shell".into(),
                    repro: String::new(),
                    error_excerpt: String::new(),
                },
                "r2",
                200,
            )
            .unwrap()
            .bug;

        let pending = store.pending_gh_sync(10).unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].id, b1.id);

        let linked = store
            .set_gh_issue(&b1.id, 42, "https://github.com/o/r/issues/42", 250)
            .unwrap()
            .unwrap();
        assert_eq!(linked.gh_sync, GhSync::Done);
        assert_eq!(linked.gh_issue_number, Some(42));
        assert_eq!(
            linked.gh_issue_url.as_deref(),
            Some("https://github.com/o/r/issues/42")
        );

        let marked = store
            .mark_gh_sync(&b2.id, GhSync::Failed, Some("gh missing"), 260)
            .unwrap()
            .unwrap();
        assert_eq!(marked.gh_sync, GhSync::Failed);

        assert!(store.pending_gh_sync(10).unwrap().is_empty());

        let only_bugs = store
            .list(BugListFilter {
                kind: Some(BugKind::Bug),
                ..BugListFilter::default()
            })
            .unwrap();
        assert_eq!(only_bugs.len(), 1);
        assert_eq!(only_bugs[0].id, b1.id);

        let linked_fix = store
            .set_fix_handoff_id(&b1.id, "h-fix-99", 270)
            .unwrap()
            .unwrap();
        assert_eq!(linked_fix.fix_handoff_id.as_deref(), Some("h-fix-99"));
        let evs = store.events_for(&b1.id).unwrap();
        assert!(
            evs.iter()
                .any(|e| e.event_type == "fix_handoff_linked" && e.detail.contains("h-fix-99"))
        );
    }

    #[test]
    fn migrates_v1_database_keeping_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(BUGS_DB_FILE_NAME);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(V1_SQL).unwrap();
            conn.execute_batch(
                "INSERT INTO bugs (id, fingerprint, kind, severity, status, title, component,
                     repro, error_excerpt, reporter, occurrences, attempts, last_seen_at,
                     created_at, updated_at)
                 VALUES ('bug_old', 'fp', 'bug', 'high', 'open', 'Old title', 'server', 'steps',
                     '', 'main', 3, 1, 5, 5, 5);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let store = BugStore::open(&path).unwrap();
        let bug = store.get("bug_old").unwrap().unwrap();
        assert_eq!((bug.occurrences, bug.attempts), (3, 1));
        assert_eq!(bug.origin, BugOrigin::Main);
        assert_eq!(bug.triage, Triage::Skipped);
        assert_eq!(bug.raw_title, "Old title");
        assert_eq!(bug.raw_detail, "steps");
        assert!(bug.duplicate_of.is_none());
        drop(store);
        assert!(BugStore::open(&path).is_ok());
    }

    #[test]
    fn agent_reports_are_local_only_and_not_retriaged() {
        let store = BugStore::open_in_memory().unwrap();
        let first = store
            .report_agent(
                "Tool hangs",
                "token=mht_supersecret1234567890",
                "project:a",
                10,
            )
            .unwrap()
            .bug;
        assert_eq!(first.origin, BugOrigin::Agent);
        assert_eq!(first.triage, Triage::Pending);
        assert_eq!(first.component, "");
        assert_eq!(first.gh_sync, GhSync::Disabled);
        assert!(!first.raw_detail.contains("mht_supersecret"));
        assert!(store.pending_gh_sync(10).unwrap().is_empty());

        store.fail_triage(&first.id, true, 11).unwrap().unwrap();
        let again = store
            .report_agent("Tool hangs", "other project's text", "project:b", 12)
            .unwrap()
            .bug;
        assert_eq!(again.id, first.id);
        assert_eq!(again.occurrences, 2);
        assert_eq!(again.triage, Triage::Failed);
        assert_eq!(again.raw_detail, first.raw_detail);
        assert!(store.next_triage(u64::from(u32::MAX)).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn file_permissions_are_0600() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(BUGS_DB_FILE_NAME);
        let store = BugStore::open(&db_path).unwrap();
        store
            .report(sample_input("Disk permission test"), "test", 100)
            .unwrap();

        let mode = std::fs::symlink_metadata(&db_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        for sidecar in [
            sqlite_sidecar_path(&db_path, "-wal"),
            sqlite_sidecar_path(&db_path, "-shm"),
        ] {
            if sidecar.exists() {
                let smode = std::fs::symlink_metadata(&sidecar)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(smode, 0o600);
            }
        }
    }
}
