//! Forward-only versioned SQLite schema migrations with pre-upgrade `0600` backups.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::fs::{DirBuilder, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail};
use rusqlite::{Connection, TransactionBehavior, params};

use super::{
    i64_to_u64, refuse_symlink, refuse_symlink_parent, set_file_mode_0600, sync_parent_dir,
    u64_to_i64,
};
use crate::fleet::store_util::now_unix;

pub const LATEST_VERSION: u32 = 4;

static BAK_SEQ: AtomicU64 = AtomicU64::new(1);

const V1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    subdir TEXT NOT NULL,
    status TEXT NOT NULL,
    manager_session_id TEXT,
    workflow_default TEXT,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    manager_json TEXT NOT NULL,
    permission_json TEXT NOT NULL,
    escape_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS chat_targets (
    target_key TEXT PRIMARY KEY,
    chat_id INTEGER NOT NULL,
    thread_id INTEGER,
    kind TEXT NOT NULL,
    project_id TEXT,
    set_by INTEGER NOT NULL,
    set_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS telegram_acl_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    version INTEGER NOT NULL,
    chats_json TEXT NOT NULL,
    users_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS schedules (
    id TEXT PRIMARY KEY,
    label TEXT NOT NULL,
    prompt TEXT NOT NULL,
    next_fire_unix INTEGER NOT NULL,
    interval_secs INTEGER,
    reply_chat_id INTEGER,
    created_by TEXT NOT NULL,
    level TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS handoffs (
    id TEXT PRIMARY KEY,
    workflow TEXT NOT NULL,
    project_id TEXT,
    title TEXT NOT NULL,
    panel TEXT,
    state TEXT NOT NULL,
    workflow_state_json TEXT NOT NULL,
    outcome_json TEXT,
    asks_json TEXT NOT NULL,
    outstanding_json TEXT NOT NULL,
    origin_json TEXT NOT NULL,
    reply_chat_id INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tokens (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    role TEXT NOT NULL,
    status TEXT NOT NULL,
    secret_hash TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER,
    last_used_peer TEXT,
    expires_at INTEGER,
    scope_json TEXT,
    admin_level TEXT,
    enroll INTEGER NOT NULL,
    bound_worker TEXT,
    max_uses INTEGER,
    uses_count INTEGER NOT NULL,
    debug_unlimited INTEGER NOT NULL,
    activation INTEGER NOT NULL,
    allowed_tags_json TEXT NOT NULL,
    reactivate_worker_id TEXT,
    require_approval INTEGER
);

CREATE TABLE IF NOT EXISTS audit_index (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    seq INTEGER NOT NULL,
    ts_ms INTEGER NOT NULL,
    action TEXT NOT NULL,
    outcome TEXT NOT NULL,
    actor_token_id TEXT,
    actor_token_name TEXT,
    actor_role TEXT,
    actor_peer TEXT,
    actor_admin_level TEXT,
    target TEXT,
    detail_json TEXT NOT NULL,
    error TEXT,
    UNIQUE(seq, ts_ms, action)
);

CREATE TABLE IF NOT EXISTS import_markers (
    domain TEXT PRIMARY KEY,
    source_path TEXT NOT NULL,
    imported_count INTEGER NOT NULL,
    imported_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS accounts_mirror (
    name TEXT PRIMARY KEY,
    backend TEXT NOT NULL,
    tags_json TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    priority INTEGER NOT NULL,
    synced_at INTEGER NOT NULL
);
"#;

const V2_SQL: &str = r#"
CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit_index(ts_ms DESC, seq DESC);
CREATE INDEX IF NOT EXISTS idx_audit_action ON audit_index(action, outcome);
CREATE INDEX IF NOT EXISTS idx_handoffs_state ON handoffs(state, updated_at);
CREATE INDEX IF NOT EXISTS idx_schedules_next_run ON schedules(next_fire_unix);

CREATE TABLE IF NOT EXISTS schema_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

INSERT INTO schema_meta (key, value) VALUES ('schema_version', '2')
    ON CONFLICT(key) DO UPDATE SET value = excluded.value;
"#;

const V3_SQL: &str = r#"
ALTER TABLE handoffs ADD COLUMN timeout_secs INTEGER;
INSERT INTO schema_meta (key, value) VALUES ('schema_version', '3')
    ON CONFLICT(key) DO UPDATE SET value = excluded.value;
"#;

const V4_SQL: &str = r#"
ALTER TABLE projects ADD COLUMN confined INTEGER NOT NULL DEFAULT 0;
INSERT INTO schema_meta (key, value) VALUES ('schema_version', '4')
    ON CONFLICT(key) DO UPDATE SET value = excluded.value;
"#;

struct Migration {
    version: u32,
    name: &'static str,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "initial_core_tables",
        sql: V1_SQL,
    },
    Migration {
        version: 2,
        name: "secondary_indexes_and_meta",
        sql: V2_SQL,
    },
    Migration {
        version: 3,
        name: "handoff_timeout_secs",
        sql: V3_SQL,
    },
    Migration {
        version: 4,
        name: "project_confined",
        sql: V4_SQL,
    },
];

pub fn backup_path(db_path: &Path, version: u32) -> PathBuf {
    let mut s = db_path.as_os_str().to_owned();
    s.push(format!(".v{version}.bak"));
    PathBuf::from(s)
}

pub fn migrate(conn: &mut Connection, db_path: Option<&Path>) -> anyhow::Result<()> {
    migrate_to(conn, db_path, LATEST_VERSION)
}

pub(crate) fn migrate_to(
    conn: &mut Connection,
    db_path: Option<&Path>,
    target_version: u32,
) -> anyhow::Result<()> {
    if target_version == 0 || target_version > LATEST_VERSION {
        bail!("invalid target schema version {target_version} (supported 1..={LATEST_VERSION})");
    }

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at INTEGER NOT NULL
        );",
    )
    .context("failed to ensure schema_migrations table")?;

    let current = current_version(conn)?;
    if current > target_version {
        bail!(
            "database schema version {current} is newer than supported version {target_version} (downgrade refused)"
        );
    }
    if current == target_version {
        return Ok(());
    }

    if current > 0
        && current < target_version
        && let Some(path) = db_path
    {
        create_backup(conn, path, current)?;
    }

    for migration in MIGRATIONS
        .iter()
        .filter(|m| m.version > current && m.version <= target_version)
    {
        let now = u64_to_i64(now_unix())?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .with_context(|| format!("failed to start migration v{} tx", migration.version))?;
        tx.execute_batch(migration.sql).with_context(|| {
            format!(
                "failed to apply migration v{} ({})",
                migration.version, migration.name
            )
        })?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
            params![i64::from(migration.version), migration.name, now],
        )
        .with_context(|| format!("failed to record migration v{}", migration.version))?;
        tx.commit()
            .with_context(|| format!("failed to commit migration v{}", migration.version))?;
    }

    Ok(())
}

pub fn current_version(conn: &Connection) -> anyhow::Result<u32> {
    let raw: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            params![],
            |row| row.get(0),
        )
        .context("failed to read schema_migrations version")?;
    u32::try_from(raw).with_context(|| format!("invalid schema version {raw}"))
}

pub fn list_applied_migrations(conn: &Connection) -> anyhow::Result<Vec<(u32, String, u64)>> {
    let mut stmt = conn
        .prepare("SELECT version, name, applied_at FROM schema_migrations ORDER BY version ASC")
        .context("failed to query schema_migrations")?;
    let rows = stmt.query_map(params![], |row| {
        let ver_raw: i64 = row.get(0)?;
        let ver = u32::try_from(ver_raw).map_err(|_| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Integer,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid schema version {ver_raw}"),
                )),
            )
        })?;
        let name: String = row.get(1)?;
        let applied_at = i64_to_u64(row.get(2)?)?;
        Ok((ver, name, applied_at))
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .context("failed to collect schema_migrations rows")
}

/// Creates a consistent, atomic `0600` SQLite backup at `<db_path>.v<current_version>.bak`.
pub fn create_backup(
    conn: &mut Connection,
    db_path: &Path,
    current_version: u32,
) -> anyhow::Result<PathBuf> {
    refuse_symlink_parent(db_path)?;
    refuse_symlink(db_path)?;
    let bak = backup_path(db_path, current_version);
    refuse_symlink(&bak)?;
    if let Ok(meta) = std::fs::symlink_metadata(&bak)
        && !meta.file_type().is_file()
    {
        bail!("backup path {} is not a regular file", bak.display());
    }

    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .context("failed to checkpoint WAL before schema backup")?;

    let parent = match db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(p) => p,
        None => Path::new("."),
    };
    let seq = BAK_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_dir = parent.join(format!(".db_bak_tmp_{}_{seq}", std::process::id()));
    refuse_symlink(&staging_dir)?;

    let mut dir_builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        dir_builder.mode(0o700);
    }
    dir_builder.create(&staging_dir).with_context(|| {
        format!(
            "failed to create backup staging dir {}",
            staging_dir.display()
        )
    })?;

    let result = (|| -> anyhow::Result<PathBuf> {
        let snap_path = staging_dir.join("snapshot.db");
        let snap_str = snap_path
            .to_str()
            .context("backup snapshot path is not valid UTF-8")?;
        conn.execute("VACUUM INTO ?1", params![snap_str])
            .with_context(|| format!("failed to VACUUM INTO {}", snap_path.display()))?;
        set_file_mode_0600(&snap_path)?;
        File::open(&snap_path)
            .with_context(|| format!("failed to open backup snapshot {}", snap_path.display()))?
            .sync_all()
            .with_context(|| format!("failed to fsync backup snapshot {}", snap_path.display()))?;
        std::fs::rename(&snap_path, &bak).with_context(|| {
            format!(
                "failed to install backup {} -> {}",
                snap_path.display(),
                bak.display()
            )
        })?;
        set_file_mode_0600(&bak)?;
        sync_parent_dir(&bak);
        Ok(bak.clone())
    })();

    let _ = std::fs::remove_dir_all(&staging_dir);
    result
}
