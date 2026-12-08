//! Process-wide diagnostics handle shared by the CLI entry points and the REPL.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use harness_diag::{CAPTURE_ENV, DEFAULT_CAPTURE, DiagConfig, LogLevel, LogRecord, LogStore};

pub use harness_diag::Diag;

/// Set to `"1"` to disable persisting `WARN`/`ERROR` records to `bridge-diag.jsonl`.
pub const NO_DIAG_FILE_ENV: &str = "MINI_HARNESS_NO_DIAG_FILE";

const DIAG_LOG_FILE: &str = "bridge-diag.jsonl";
const DIAG_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

static DIAG: OnceLock<Option<Diag>> = OnceLock::new();

/// Installs diagnostics once. Stays `None` if another global subscriber already exists.
pub fn init_global() -> Option<Diag> {
    DIAG.get_or_init(|| {
        let diag = harness_diag::init(DiagConfig::from_env_or_default()).ok()?;
        if let Ok(spec) = std::env::var(CAPTURE_ENV)
            && let Err(err) = DiagConfig::check_capture(&spec)
        {
            eprintln!("warning: ignoring {CAPTURE_ENV}, using `{DEFAULT_CAPTURE}`: {err:#}");
        }
        if std::env::var_os(NO_DIAG_FILE_ENV).as_deref() != Some(OsStr::new("1"))
            && let Some(path) = default_diag_log_path()
        {
            spawn_file_sink(&diag.store, path);
        }
        Some(diag)
    })
    .clone()
}

/// The handle installed by [`init_global`], if any.
pub fn global_diag() -> Option<Diag> {
    DIAG.get().cloned().flatten()
}

/// Default JSONL path (`$XDG_STATE_HOME/mini_harness/bridge-diag.jsonl` or `~/.mini_harness/logs/bridge-diag.jsonl`).
pub fn default_diag_log_path() -> Option<PathBuf> {
    diag_log_path_from(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn diag_log_path_from(xdg_state_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = xdg_state_home.map(PathBuf::from)
        && dir.is_absolute()
    {
        return Some(dir.join("mini_harness").join(DIAG_LOG_FILE));
    }
    if let Some(home) = home.filter(|h| !h.is_empty()).map(PathBuf::from)
        && home.is_absolute()
    {
        return Some(home.join(".mini_harness").join("logs").join(DIAG_LOG_FILE));
    }
    None
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".1");
    PathBuf::from(os)
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if !meta.is_dir() {
            return Err(io::Error::other("diag log dir is not a directory"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
        }
        return Ok(());
    }
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        if parent.file_name().is_some_and(|n| n == ".mini_harness") {
            ensure_private_dir(parent)?;
        } else {
            fs::create_dir_all(parent)?;
        }
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::other("diag log dir is not a directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// Appends one redacted `LogRecord` as a compact JSONL line, rotating at `max_bytes`.
pub(crate) fn append_jsonl_record_with_cap(
    path: &Path,
    record: &LogRecord,
    max_bytes: u64,
) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_dir(parent)?;
    }
    let mut line =
        serde_json::to_vec(record).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push(b'\n');

    if let Ok(meta) = fs::symlink_metadata(path) {
        // Never follow a planted symlink or block on a FIFO.
        if !meta.file_type().is_file() {
            return Err(io::Error::other("refusing non-regular diag log file"));
        }
        if meta.len().saturating_add(line.len() as u64) > max_bytes {
            fs::rename(path, rotated_path(path))?;
        }
    }

    let mut opts = fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(&line)?;
    Ok(())
}

fn spawn_file_sink(store: &LogStore, path: PathBuf) {
    spawn_file_sink_with_cap(store, path, DIAG_LOG_MAX_BYTES);
}

fn spawn_file_sink_with_cap(store: &LogStore, path: PathBuf, max_bytes: u64) {
    let mut rx = store.subscribe();
    let _ = std::thread::Builder::new()
        .name("mh-diag-file-sink".into())
        .spawn(move || {
            loop {
                match rx.blocking_recv() {
                    Ok(record) => {
                        if matches!(record.level, LogLevel::Warn | LogLevel::Error) {
                            let _ = append_jsonl_record_with_cap(&path, &record, max_bytes);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};
    use tracing_subscriber::layer::SubscriberExt;

    fn sample_record(seq: u64, level: LogLevel, message: &str) -> LogRecord {
        let mut fields = BTreeMap::new();
        fields.insert("tab".into(), "1".into());
        LogRecord {
            seq,
            ts_ms: 1_700_000_000_000 + seq,
            level,
            target: "client::test".into(),
            file_line: Some("diag.rs:1".into()),
            message: message.into(),
            fields,
            scope: Some("session".into()),
        }
    }

    #[test]
    fn diag_log_path_respects_xdg_and_home_fallback() {
        assert_eq!(
            diag_log_path_from(Some(OsStr::new("/tmp/state")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/tmp/state/mini_harness/bridge-diag.jsonl"))
        );
        assert_eq!(
            diag_log_path_from(Some(OsStr::new("relative")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from(
                "/home/u/.mini_harness/logs/bridge-diag.jsonl"
            ))
        );
        assert_eq!(
            diag_log_path_from(None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from(
                "/home/u/.mini_harness/logs/bridge-diag.jsonl"
            ))
        );
        assert_eq!(diag_log_path_from(None, None), None);
    }

    #[test]
    fn jsonl_write_permissions_and_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("mini_harness");
        let path = log_dir.join(DIAG_LOG_FILE);

        let r1 = sample_record(1, LogLevel::Warn, "first warning");
        let r2 = sample_record(2, LogLevel::Error, "second error");
        let r1_len = serde_json::to_vec(&r1).unwrap().len() as u64 + 1;

        // Allow two records before rotating on the third.
        let cap = r1_len * 2 + 20;
        append_jsonl_record_with_cap(&path, &r1, cap).unwrap();
        append_jsonl_record_with_cap(&path, &r2, cap).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::symlink_metadata(&log_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        let content = fs::read_to_string(&path).unwrap();
        let parsed: Vec<LogRecord> = content
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(parsed, vec![r1.clone(), r2.clone()]);

        let r3 = sample_record(3, LogLevel::Error, "after rotation");
        append_jsonl_record_with_cap(&path, &r3, cap).unwrap();

        let rotated = rotated_path(&path);
        assert!(rotated.exists(), "expected rotated .1 file");
        let rotated_records: Vec<LogRecord> = fs::read_to_string(&rotated)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rotated_records, vec![r1, r2]);

        let active_records: Vec<LogRecord> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(active_records, vec![r3]);
    }

    #[cfg(unix)]
    #[test]
    fn jsonl_writer_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        fs::write(&target, "keep").unwrap();
        let link = dir.path().join(DIAG_LOG_FILE);
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let rec = sample_record(1, LogLevel::Error, "should not overwrite target");
        assert!(append_jsonl_record_with_cap(&link, &rec, DIAG_LOG_MAX_BYTES).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    }

    #[test]
    fn background_sink_persists_only_warn_and_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mini_harness").join(DIAG_LOG_FILE);
        let (layer, diag) = harness_diag::build_layer(DiagConfig::default()).unwrap();
        spawn_file_sink_with_cap(&diag.store, path.clone(), DIAG_LOG_MAX_BYTES);

        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("ignored info");
            tracing::warn!("persisted warn");
            tracing::error!("persisted error");
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        let lines = loop {
            if let Ok(text) = fs::read_to_string(&path) {
                let collected: Vec<String> = text.lines().map(str::to_string).collect();
                if collected.len() >= 2 {
                    break collected;
                }
            }
            assert!(Instant::now() < deadline, "timed out waiting for diag sink");
            std::thread::sleep(Duration::from_millis(10));
        };

        let records: Vec<LogRecord> = lines
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].level, LogLevel::Warn);
        assert_eq!(records[0].message, "persisted warn");
        assert_eq!(records[1].level, LogLevel::Error);
        assert_eq!(records[1].message, "persisted error");
    }
}
