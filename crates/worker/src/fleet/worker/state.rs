use super::*;

pub const WORKER_LOG_MAX_LINES: usize = 1000;
pub const WORKER_LOG_MAX_BYTES: usize = 256 * 1024;
pub(super) const PROCESS_SUMMARY_MAX_CHARS: usize = 200;

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(super) fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub(super) fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    s[..idx].to_string()
}

pub(super) fn log_line_bytes(line: &LogLine) -> usize {
    line.level.len() + line.msg.len()
}

pub(super) struct WorkerLogInner {
    lines: VecDeque<LogLine>,
    total_bytes: usize,
}

/// Bounded in-memory ring buffer of worker daemon log lines (1000 lines / 256 KiB).
#[derive(Clone)]
pub struct WorkerLog {
    inner: Arc<std::sync::Mutex<WorkerLogInner>>,
    max_lines: usize,
    max_bytes: usize,
}

impl WorkerLog {
    pub fn new() -> Self {
        Self::with_limits(WORKER_LOG_MAX_LINES, WORKER_LOG_MAX_BYTES)
    }

    pub fn with_limits(max_lines: usize, max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(std::sync::Mutex::new(WorkerLogInner {
                lines: VecDeque::new(),
                total_bytes: 0,
            })),
            max_lines,
            max_bytes,
        }
    }

    pub fn push(&self, level: &str, msg: impl Into<String>) {
        self.push_at(now_ms(), level, msg);
    }

    pub(super) fn push_at(&self, ts_ms: u64, level: &str, msg: impl Into<String>) {
        if self.max_lines == 0 || self.max_bytes == 0 {
            return;
        }
        let max_msg_bytes = self.max_bytes.saturating_sub(level.len());
        let msg = truncate_utf8_bytes(&msg.into(), max_msg_bytes);
        let line = LogLine {
            ts_ms,
            level: level.to_string(),
            msg,
        };
        let entry_bytes = log_line_bytes(&line);
        if entry_bytes > self.max_bytes {
            return;
        }
        let mut guard = harness_core::sync::lock_or_recover(&self.inner, "worker log");
        while !guard.lines.is_empty()
            && (guard.lines.len() >= self.max_lines
                || guard.total_bytes.saturating_add(entry_bytes) > self.max_bytes)
        {
            if let Some(old) = guard.lines.pop_front() {
                guard.total_bytes = guard.total_bytes.saturating_sub(log_line_bytes(&old));
            }
        }
        guard.total_bytes = guard.total_bytes.saturating_add(entry_bytes);
        guard.lines.push_back(line);
    }

    pub fn query(&self, since_ts_ms: Option<u64>, limit: Option<usize>) -> Vec<LogLine> {
        let limit = limit
            .unwrap_or(WORKER_LOG_MAX_LINES)
            .min(WORKER_LOG_MAX_LINES);
        if limit == 0 {
            return Vec::new();
        }
        let guard = harness_core::sync::lock_or_recover(&self.inner, "worker log");
        let mut matched: Vec<LogLine> = guard
            .lines
            .iter()
            .filter(|l| since_ts_ms.is_none_or(|since| l.ts_ms > since))
            .cloned()
            .collect();
        if matched.len() > limit {
            matched.drain(..matched.len() - limit);
        }
        matched
    }
}

impl Default for WorkerLog {
    fn default() -> Self {
        Self::new()
    }
}

/// Filename of the F24 running-task journal.
pub const RUNNING_TASKS_FILE: &str = "running_tasks.json";

/// One active task persisted to disk so a crash/restart can report it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunningTaskRecord {
    pub id: String,
    /// Prompt text (truncated) or exec command summary.
    pub cmd: String,
    #[serde(default)]
    pub pid: Option<u32>,
    /// Unix seconds when the task started.
    pub started_at: u64,
    /// Last output tail (best effort; empty until flushed).
    #[serde(default)]
    pub tail: String,
}

/// Small JSON-backed journal of running tasks. A disabled store keeps entries in memory only.
#[derive(Clone)]
pub struct RunningTaskStore {
    path: Option<Arc<PathBuf>>,
    entries: Arc<std::sync::Mutex<Vec<RunningTaskRecord>>>,
}

impl RunningTaskStore {
    /// Opens (and loads) the journal at path.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let store = Self::disabled();
        let store = Self {
            path: Some(Arc::new(path.into())),
            ..store
        };
        store.reload();
        store
    }

    /// In-memory store used by tests and worker-lite code paths that must not touch disk.
    pub fn disabled() -> Self {
        Self {
            path: None,
            entries: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref().map(PathBuf::as_path)
    }

    pub(super) fn reload(&self) {
        let Some(path) = self.path() else { return };
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(err) => {
                eprintln!(
                    "[worker] failed to read running tasks {}: {err}",
                    path.display()
                );
                return;
            }
        };
        let parsed: Vec<RunningTaskRecord> = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(err) => match serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .and_then(|v| v.get("tasks").cloned())
                .and_then(|v| serde_json::from_value(v).ok())
            {
                Some(v) => v,
                None => {
                    eprintln!(
                        "[worker] failed to parse running tasks {}: {err}",
                        path.display()
                    );
                    return;
                }
            },
        };
        *harness_core::sync::lock_or_recover(&self.entries, "running tasks") = parsed;
    }

    /// Snapshot of current entries.
    pub fn load(&self) -> Vec<RunningTaskRecord> {
        self.entries.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Inserts or replaces one entry and persists the journal (0600, atomic rename).
    pub fn add(&self, record: RunningTaskRecord) -> anyhow::Result<()> {
        let snapshot = {
            let mut guard = harness_core::sync::lock_or_recover(&self.entries, "running tasks");
            guard.retain(|r| r.id != record.id);
            guard.push(record);
            guard.clone()
        };
        self.persist(&snapshot)
    }

    /// Removes an entry after normal completion.
    pub fn remove(&self, id: &str) -> anyhow::Result<()> {
        let snapshot = {
            let mut guard = harness_core::sync::lock_or_recover(&self.entries, "running tasks");
            guard.retain(|r| r.id != id);
            guard.clone()
        };
        self.persist(&snapshot)
    }

    /// Clears the journal after the server accepted the interrupted-task report.
    pub fn clear(&self) -> anyhow::Result<()> {
        harness_core::sync::lock_or_recover(&self.entries, "running tasks").clear();
        self.persist(&[])
    }

    pub(super) fn persist(&self, entries: &[RunningTaskRecord]) -> anyhow::Result<()> {
        let Some(path) = self.path() else {
            return Ok(());
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let json = serde_json::to_vec_pretty(entries)?;
        let tmp = path.with_file_name(format!(
            ".{}.tmp-{}",
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("running_tasks"),
            std::process::id()
        ));
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).truncate(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts
                .open(&tmp)
                .with_context(|| format!("failed to write {}", tmp.display()))?;
            file.write_all(&json)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp, path)
            .with_context(|| format!("failed to replace {}", path.display()))?;
        Ok(())
    }
}

/// Worker state directory: next to the identity file, else <cwd>/.mini_harness.
pub fn worker_state_dir(cfg: &WorkerConfig) -> PathBuf {
    cfg.identity_file
        .as_ref()
        .and_then(|p| p.parent())
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cfg.cwd.join(".mini_harness"))
}

/// Default path of running_tasks.json.
pub fn default_running_tasks_path(cfg: &WorkerConfig) -> PathBuf {
    cfg.running_tasks_file
        .clone()
        .unwrap_or_else(|| worker_state_dir(cfg).join(RUNNING_TASKS_FILE))
}

/// Default path of update_pending.json.
pub fn default_update_pending_path(cfg: &WorkerConfig) -> PathBuf {
    worker_state_dir(cfg).join(crate::update::PENDING_UPDATE_FILE)
}

/// Rust target triple used to select a manifest artifact.
pub fn default_update_target() -> String {
    let arch = std::env::consts::ARCH;
    let os = std::env::consts::OS;
    match (os, arch) {
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu".to_string(),
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu".to_string(),
        ("macos", "x86_64") => "x86_64-apple-darwin".to_string(),
        ("macos", "aarch64") => "aarch64-apple-darwin".to_string(),
        ("windows", "x86_64") => "x86_64-pc-windows-msvc".to_string(),
        ("windows", "aarch64") => "aarch64-pc-windows-msvc".to_string(),
        (os, arch) => format!("{arch}-{os}"),
    }
}
