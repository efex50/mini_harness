//! SQLite persistence engine, schema migrations, and legacy JSON importer for `crates/server`.
//!
//! Only `server` depends on `rusqlite`; `worker` and `worker-lite` stay completely SQL-free.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod audit;
pub mod import;
pub mod migrations;
pub mod stores;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use anyhow::{Context, bail};
use rusqlite::{Connection, OpenFlags};

pub use import::{
    DomainImportResult, ImportReport, LegacyJsonPaths, import_legacy_json, sync_accounts_mirror,
};

pub const DB_FILE_NAME: &str = "mini_harness.db";

static OPEN_DBS: OnceLock<Mutex<HashMap<PathBuf, Weak<ServerDbInner>>>> = OnceLock::new();

struct ServerDbInner {
    conn: Mutex<Connection>,
    path: Option<PathBuf>,
}

/// Thread-safe SQLite store shared across server subsystems.
#[derive(Clone)]
pub struct ServerDb {
    inner: Arc<ServerDbInner>,
}

impl std::fmt::Debug for ServerDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerDb")
            .field("path", &self.inner.path)
            .finish()
    }
}

impl ServerDb {
    /// Opens (or creates) a WAL-mode SQLite database at `path` and migrates it to the latest schema.
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        Self::open_at_version(path, migrations::LATEST_VERSION)
    }

    /// Opens an in-memory SQLite database migrated to the latest schema (for tests).
    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::open_in_memory_at_version(migrations::LATEST_VERSION)
    }

    pub(crate) fn open_in_memory_at_version(target_version: u32) -> anyhow::Result<Self> {
        let mut conn =
            Connection::open_in_memory().context("failed to open in-memory SQLite database")?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )
        .context("failed to configure in-memory SQLite pragmas")?;
        migrations::migrate_to(&mut conn, None, target_version)?;
        Ok(Self {
            inner: Arc::new(ServerDbInner {
                conn: Mutex::new(conn),
                path: None,
            }),
        })
    }

    /// Opens `path` and migrates up to `target_version` (used by startup and upgrade tests).
    pub(crate) fn open_at_version(
        path: impl AsRef<Path>,
        target_version: u32,
    ) -> anyhow::Result<Self> {
        let path = path.as_ref().to_path_buf();
        refuse_symlink_parent(&path)?;
        refuse_symlink(&path)?;
        refuse_symlink(&sqlite_sidecar_path(&path, "-wal"))?;
        refuse_symlink(&sqlite_sidecar_path(&path, "-shm"))?;

        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure_private_dir(parent)?;
        }
        precreate_private_db_file(&path)?;
        verify_and_tighten_regular_0600(&path, false)?;

        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conn = Connection::open_with_flags(&path, flags)
            .with_context(|| format!("failed to open SQLite database {}", path.display()))?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )
        .with_context(|| format!("failed to configure WAL/pragmas for {}", path.display()))?;

        tighten_sqlite_files(&path)?;
        migrations::migrate_to(&mut conn, Some(&path), target_version)?;
        tighten_sqlite_files(&path)?;

        let cache_key = canonical_cache_key(&path);
        let inner = Arc::new(ServerDbInner {
            conn: Mutex::new(conn),
            path: Some(path),
        });
        register_open_db(cache_key, &inner);
        Ok(Self { inner })
    }

    pub fn path(&self) -> Option<&Path> {
        self.inner.path.as_deref()
    }

    pub fn with_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let conn = self
            .inner
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("server database lock poisoned"))?;
        f(&conn)
    }

    pub fn with_conn_mut<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut conn = self
            .inner
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("server database lock poisoned"))?;
        let out = f(&mut conn)?;
        if let Some(ref path) = self.inner.path {
            tighten_sqlite_files(path)?;
        }
        Ok(out)
    }

    /// Reuses an open handle or opens `<data_dir>/mini_harness.db` if that DB already exists.
    /// Returns `Ok(None)` when the DB file does not exist yet; refuses symlinks.
    pub(crate) fn existing_for_data_dir(data_dir: &Path) -> anyhow::Result<Option<Arc<Self>>> {
        refuse_symlink(data_dir)?;
        let db_path = data_dir.join(DB_FILE_NAME);
        refuse_symlink(&db_path)?;
        match std::fs::symlink_metadata(&db_path) {
            Ok(meta) => {
                if !meta.file_type().is_file() {
                    bail!("{} is not a regular file", db_path.display());
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| format!("failed to stat {}", db_path.display()));
            }
        }

        let cache_key = canonical_cache_key(&db_path);
        if let Some(existing) = lookup_open_db(&cache_key) {
            return Ok(Some(Arc::new(Self { inner: existing })));
        }
        Ok(Some(Arc::new(Self::open(&db_path)?)))
    }

    /// Checks `store_path`'s parent and grandparent (e.g. `<data>/telegram/chat_targets.json`)
    /// for an existing `mini_harness.db`.
    pub(crate) fn existing_for_store_path(store_path: &Path) -> anyhow::Result<Option<Arc<Self>>> {
        if let Some(parent) = store_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Some(db) = Self::existing_for_data_dir(parent)? {
                return Ok(Some(db));
            }
            if let Some(grandparent) = parent.parent().filter(|p| !p.as_os_str().is_empty())
                && let Some(db) = Self::existing_for_data_dir(grandparent)?
            {
                return Ok(Some(db));
            }
        }
        Ok(None)
    }
}

fn db_registry() -> &'static Mutex<HashMap<PathBuf, Weak<ServerDbInner>>> {
    OPEN_DBS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn register_open_db(key: PathBuf, inner: &Arc<ServerDbInner>) {
    if let Ok(mut map) = db_registry().lock() {
        map.retain(|_, v| v.strong_count() > 0);
        map.insert(key, Arc::downgrade(inner));
    }
}

fn lookup_open_db(key: &Path) -> Option<Arc<ServerDbInner>> {
    let mut map = db_registry().lock().ok()?;
    map.retain(|_, v| v.strong_count() > 0);
    map.get(key).and_then(Weak::upgrade)
}

pub(crate) fn canonical_cache_key(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => {
            let canon_parent =
                std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            canon_parent.join(name)
        }
        _ => abs,
    }
}

pub(crate) fn refuse_symlink(path: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("refusing to follow symlink {}", path.display());
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("failed to stat {}", path.display())),
    }
}

pub(crate) fn refuse_symlink_parent(path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        refuse_symlink(parent)?;
    }
    Ok(())
}

pub(crate) fn ensure_private_dir(dir: &Path) -> anyhow::Result<()> {
    if dir.as_os_str().is_empty() || dir == Path::new(".") {
        return Ok(());
    }
    refuse_symlink(dir)?;
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.is_dir() {
                bail!("{} is not a directory", dir.display());
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            builder
                .create(dir)
                .with_context(|| format!("failed to create directory {}", dir.display()))?;
        }
        Err(e) => return Err(e).with_context(|| format!("failed to stat {}", dir.display())),
    }
    refuse_symlink(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let meta = std::fs::symlink_metadata(dir)
            .with_context(|| format!("failed to stat {}", dir.display()))?;
        if !meta.is_dir() {
            bail!("{} is not a directory", dir.display());
        }
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        // Tighten owner-owned non-sticky dirs (avoids touching system /tmp).
        if meta.uid() == uid && (meta.mode() & 0o1000) == 0 && (meta.mode() & 0o077) != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .with_context(|| format!("failed to chmod 0700 {}", dir.display()))?;
        }
    }
    Ok(())
}

fn precreate_private_db_file(path: &Path) -> anyhow::Result<()> {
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
        Err(e) => Err(e).with_context(|| format!("failed to create database {}", path.display())),
    }
}

pub(crate) fn verify_and_tighten_regular_0600(
    path: &Path,
    require_existing_0600: bool,
) -> anyhow::Result<()> {
    refuse_symlink(path)?;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("failed to stat {}", path.display())),
    };
    if !meta.file_type().is_file() {
        bail!("{} is not a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            bail!(
                "refusing {} owned by uid {} (expected uid {uid})",
                path.display(),
                meta.uid()
            );
        }
        let mode = meta.mode() & 0o777;
        if require_existing_0600 && (mode & 0o077) != 0 {
            bail!(
                "refusing {} with insecure permissions {:04o} (must be 0600 or stricter)",
                path.display(),
                mode
            );
        }
        if mode != 0o600 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("failed to chmod 0600 {}", path.display()))?;
        }
    }
    #[cfg(not(unix))]
    let _ = require_existing_0600;
    Ok(())
}

pub(crate) fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut s = db_path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

pub(crate) fn tighten_sqlite_files(db_path: &Path) -> anyhow::Result<()> {
    verify_and_tighten_regular_0600(db_path, false)?;
    verify_and_tighten_regular_0600(&sqlite_sidecar_path(db_path, "-wal"), false)?;
    verify_and_tighten_regular_0600(&sqlite_sidecar_path(db_path, "-shm"), false)?;
    Ok(())
}

/// Safely reads an existing regular file without following symlinks, enforcing size and
/// (optionally) strict `0600` owner-only permissions.
pub(crate) fn read_regular_file_capped(
    path: &Path,
    max_bytes: u64,
    require_0600: bool,
) -> anyhow::Result<Option<Vec<u8>>> {
    refuse_symlink_parent(path)?;
    refuse_symlink(path)?;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("failed to stat {}", path.display())),
    };
    if !meta.file_type().is_file() {
        bail!("{} is not a regular file", path.display());
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts
        .open(path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    let fmeta = file
        .metadata()
        .with_context(|| format!("failed to stat opened {}", path.display()))?;
    if !fmeta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        if fmeta.uid() != uid {
            bail!(
                "refusing {} owned by uid {} (expected uid {uid})",
                path.display(),
                fmeta.uid()
            );
        }
        if require_0600 && (fmeta.mode() & 0o077) != 0 {
            bail!(
                "refusing {} with insecure permissions {:04o} (must be 0600 or stricter)",
                path.display(),
                fmeta.mode() & 0o777
            );
        }
    }
    #[cfg(not(unix))]
    let _ = require_0600;
    if fmeta.len() > max_bytes {
        bail!(
            "{} exceeds maximum size ({} > {} bytes)",
            path.display(),
            fmeta.len(),
            max_bytes
        );
    }
    let mut out = Vec::with_capacity(fmeta.len() as usize);
    file.take(max_bytes + 1)
        .read_to_end(&mut out)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if out.len() as u64 > max_bytes {
        bail!(
            "{} exceeds maximum size ({} bytes)",
            path.display(),
            max_bytes
        );
    }
    Ok(Some(out))
}

pub(crate) fn set_file_mode_0600(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to chmod 0600 {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub(crate) fn sync_parent_dir(path: &Path) {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
}

pub(crate) fn u64_to_i64(v: u64) -> anyhow::Result<i64> {
    i64::try_from(v).map_err(|_| anyhow::anyhow!("integer {v} exceeds SQLite signed 64-bit max"))
}

pub(crate) fn i64_to_u64(v: i64) -> rusqlite::Result<u64> {
    u64::try_from(v).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Integer,
            Box::new(std::io::Error::new(
                ErrorKind::InvalidData,
                format!("negative integer {v} for unsigned column"),
            )),
        )
    })
}
