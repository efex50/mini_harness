#[cfg(feature = "acp")]
use std::collections::HashSet;
use std::collections::{HashMap, VecDeque};
#[cfg(feature = "acp")]
use std::io::{BufRead, BufReader as StdBufReader};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::BufReader;
#[cfg(all(unix, feature = "shell-pty"))]
use tokio::sync::oneshot;
use tokio::sync::{Mutex, Notify, RwLock, Semaphore, mpsc, watch};

#[cfg(feature = "acp")]
use crate::acp::AcpSession;
#[cfg(feature = "acp")]
use crate::acp::callbacks::{CallbackHandler, HarnessEvent, PendingPermission, PermissionDecision};
#[cfg(feature = "acp")]
use crate::acp::types::{PermissionOption, SessionModels};
#[cfg(feature = "acp")]
use crate::config::{BackendPreset, HarnessConfig, parse_backend_name};
use crate::fleet::health::{self, WorkerHealth};
use crate::fleet::hints::with_hint;
use crate::fleet::identity::{
    WORKER_CREDENTIAL_VERSION, WorkerCredentialFile, default_worker_identity_path,
    generate_ed25519_keypair, load_credential_file, save_credential_file, sign_auth_challenge,
};
use crate::fleet::proto::PortAllowlist;
use crate::fleet::proto::{
    APPROVAL_MAX_TIMEOUT_SECS, APPROVAL_MIN_TIMEOUT_SECS, APPROVAL_SUMMARY_MAX_CHARS,
    APPROVAL_TITLE_MAX_CHARS, AuthChallenge, AuthResponse, CancelTaskParams, ControlAction,
    ControlParams, ERR_DENIED, ERR_INVALID_PARAMS, ERR_METHOD_NOT_FOUND, ERR_TARGET_EXISTS,
    ERR_WORKER_BUSY, EXEC_CHUNK_BYTES, EXEC_DEFAULT_MAX_BYTES, EXEC_HARD_MAX_BYTES,
    ExecCancelParams, ExecStreamParams, FILE_CHUNK_BYTES, FILE_DOWNLOAD_MAX_BYTES,
    FILE_LIST_MAX_ENTRIES, FILE_UPLOAD_IDLE_SECS, FILE_UPLOAD_MAX_BYTES,
    FILE_UPLOADS_MAX_CONCURRENT, FLEET_PROTO_VERSION, FileListParams, FileReadParams,
    FileStatParams, FileWriteParams, FirstLine, LogLine, PermissionRequestParams, ShellCloseParams,
    ToolCallParams, WORKER_AUTH_ACTIVATE, WORKER_AUTH_ED25519, WORKER_AUTH_ROTATE,
    WORKER_RESTART_EXIT_CODE, Welcome, WorkerCaps, WorkerConfigureParams, WorkerConfigureResult,
    WorkerHello, WorkerKillParams, WorkerLogsParams, WorkerProcess, b64_decode, b64_encode,
    backoff_delay, digest_hex, random_hex, read_line_capped, validate_upload_id,
    validate_worker_id,
};
#[cfg(feature = "acp")]
use crate::fleet::proto::{
    FleetTicket, RunTaskParams, SESSION_HISTORY_ENTRY_MAX_CHARS, SESSION_HISTORY_FILE_MAX_BYTES,
    SESSION_HISTORY_MAX_BYTES, SESSIONS_LIST_MAX, validate_session_id,
};
#[cfg(all(unix, feature = "shell-pty"))]
use crate::fleet::proto::{
    SHELL_CREDIT_WINDOW, SHELL_INPUT_MAX_BYTES, SHELL_REPLAY_MAX_BYTES, ShellAckParams,
    ShellAttachParams, ShellDetachParams, ShellInputParams, ShellOpenParams, ShellResizeParams,
};
#[cfg(all(unix, feature = "shell-pty"))]
use crate::fleet::pty::PtyProcess;
#[cfg(feature = "acp")]
use crate::fleet::redact::redact_secrets;
#[cfg(feature = "acp")]
use crate::history::{HistoryEntry, HistoryStore, cwd_matches};
use crate::permission::PermissionMode;
use crate::rpc::{IncomingNotification, IncomingRequest, RpcClient};
#[cfg(feature = "acp")]
use crate::tools::RemoteSubagentTarget;
use crate::tools::shell::{ShellArgs, ShellChunk, run_shell_streaming};
use crate::tools::{HARNESS_TOOL_NAMES, Toolset, WorkspaceGuard};

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub server: String,
    pub token: Option<String>,
    pub activation_token: Option<String>,
    /// Read once at startup and removed after the first successful activation.
    pub activation_token_file: Option<PathBuf>,
    pub identity_file: Option<PathBuf>,
    pub worker_name: Option<String>,
    pub rotate_key: bool,
    pub reactivate: bool,
    pub tls: Option<crate::tls::TlsClientOptions>,
    pub id: String,
    pub tags: Vec<String>,
    pub cwd: PathBuf,
    pub permission: PermissionMode,
    /// Accept `worker/configure` updates from the fleet server (U3).
    pub managed: bool,
    /// Local ceiling for panel-managed permission changes.
    pub max_permission: PermissionMode,
    /// Persisted managed settings JSON (0600).
    pub managed_config_file: Option<PathBuf>,
    pub allow_outside_workspace: bool,
    pub allow_tools: Option<Vec<String>>,
    pub allow_prompt: bool,
    pub max_tasks: usize,
    pub max_inflight: usize,
    pub max_task_secs: u64,
    pub approval_timeout_secs: u64,
    pub persist_history: bool,
    /// Accept `worker/control` (drain/undrain/shutdown/restart) from the fleet server.
    pub allow_remote_control: bool,
    /// Accept interactive PTY shells (`shell/open`, ...) from the fleet server.
    pub allow_remote_shell: bool,
    /// Allow the fleet admin to upload files into this worker's workspace (`files/write`).
    pub allow_remote_upload: bool,
    pub max_shells: usize,
    pub shell_idle_secs: u64,
    pub shell_max_secs: u64,
    /// Local policy (G14); when set, everything it does not allow is denied.
    pub policy_file: Option<PathBuf>,
    /// Trusted `<key_id>.pub` files for signed policy updates.
    pub policy_keys_dir: Option<PathBuf>,
    /// Hash-chained local audit log (default: next to the identity file).
    pub audit_log_file: Option<PathBuf>,
    /// Loopback ports the server may tunnel to (empty = port forwarding off).
    pub allow_port_forward: PortAllowlist,
    /// Local-only opt-in: desktop ports are reachable without asking the user.
    pub allow_unattended_desktop: bool,
    /// Consent prompt / indicator / notification hook.
    pub desktop_consent_cmd: Option<String>,
    /// KVKK disclosure and retention policy (JSON).
    pub kvkk_policy_file: Option<PathBuf>,
    /// Employee-viewable access log (default: next to the identity file).
    pub access_log_file: Option<PathBuf>,
    /// Persisted list of running tasks used to report interruptions after a crash/restart.
    pub running_tasks_file: Option<PathBuf>,
    /// Ed25519 public keys accepted for signed self-updates (empty = compiled-in keys).
    pub update_pubkeys: Vec<[u8; 32]>,
    /// Accept signed worker/self_update requests.
    pub allow_self_update: bool,
}

/// Runtime-mutable settings controlled by the admin panel for a managed worker (U3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedWorkerSettings {
    #[serde(default = "managed_settings_version")]
    pub version: u32,
    pub permission: PermissionMode,
    pub allow_remote_shell: bool,
    pub allow_remote_upload: bool,
    pub allow_remote_control: bool,
    pub max_tasks: usize,
    #[serde(default)]
    pub tags: Vec<String>,
}

fn managed_settings_version() -> u32 {
    1
}

impl ManagedWorkerSettings {
    pub fn from_config(cfg: &WorkerConfig) -> Self {
        Self {
            version: 1,
            permission: cfg.permission,
            allow_remote_shell: cfg.allow_remote_shell,
            allow_remote_upload: cfg.allow_remote_upload,
            allow_remote_control: cfg.allow_remote_control,
            max_tasks: cfg.max_tasks,
            tags: cfg.tags.clone(),
        }
    }

    pub fn apply_to(&mut self, cfg: &mut WorkerConfig) {
        self.permission = clamp_permission(self.permission, cfg.max_permission);
        cfg.permission = self.permission;
        cfg.allow_remote_shell = self.allow_remote_shell;
        cfg.allow_remote_upload = self.allow_remote_upload;
        cfg.allow_remote_control = self.allow_remote_control;
        cfg.max_tasks = self.max_tasks.clamp(1, MAX_MANAGED_TASKS);
        cfg.tags = self.tags.clone();
    }
}

const MAX_MANAGED_TASKS: usize = 64;
const MANAGED_MAX_TAGS: usize = 32;
const MANAGED_MAX_TAG_LEN: usize = 64;

fn permission_rank(mode: PermissionMode) -> u8 {
    match mode {
        PermissionMode::AutoRead => 1,
        PermissionMode::Plan => 2,
        PermissionMode::Ask => 3,
        PermissionMode::AutoAll => 4,
    }
}

fn clamp_permission(mode: PermissionMode, ceiling: PermissionMode) -> PermissionMode {
    if permission_rank(mode) > permission_rank(ceiling) {
        ceiling
    } else {
        mode
    }
}

fn validate_managed_tags(tags: &[String]) -> Result<(), String> {
    if tags.len() > MANAGED_MAX_TAGS {
        return Err(format!("at most {MANAGED_MAX_TAGS} tags are allowed"));
    }
    for tag in tags {
        let tag = tag.trim();
        if tag.is_empty()
            || tag.chars().count() > MANAGED_MAX_TAG_LEN
            || !tag
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
        {
            return Err(format!(
                "invalid tag {tag} (1-{MANAGED_MAX_TAG_LEN} chars of [A-Za-z0-9._:-])"
            ));
        }
    }
    Ok(())
}

fn set_private_mode(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to chmod 0600 {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Loads a persisted managed settings file (a missing file yields None).
pub fn load_managed_settings(path: &Path) -> anyhow::Result<Option<ManagedWorkerSettings>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    let settings: ManagedWorkerSettings = serde_json::from_str(&raw)
        .with_context(|| format!("invalid managed settings JSON in {}", path.display()))?;
    Ok(Some(settings))
}

/// Atomically writes managed settings with mode 0600 and a 0700 parent directory.
pub fn save_managed_settings(path: &Path, settings: &ManagedWorkerSettings) -> anyhow::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let json = serde_json::to_vec_pretty(settings)?;
    let tmp = path.with_file_name(format!(
        ".{}.tmp-{}-{}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("worker-managed.json"),
        std::process::id(),
        random_hex(6)
    ));
    {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        set_private_mode(&tmp)?;
        file.write_all(&json)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("failed to replace {}", path.display()))?;
    Ok(())
}

fn apply_managed_file(cfg: &mut WorkerConfig) {
    let Some(path) = cfg.managed_config_file.clone() else {
        return;
    };
    match load_managed_settings(&path) {
        Ok(Some(mut settings)) => settings.apply_to(cfg),
        Ok(None) => {}
        Err(err) => {
            eprintln!(
                "[worker] warning: ignoring managed config {}: {err:#}",
                path.display()
            );
        }
    }
}

fn remove_activation_token_file(cfg: &WorkerConfig, log: &WorkerLog) {
    let Some(path) = cfg.activation_token_file.as_deref() else {
        return;
    };
    match std::fs::remove_file(path) {
        Ok(()) => {
            let msg = "deleted activation token file after successful enrollment".to_string();
            eprintln!("[worker] {msg}");
            log.push("info", msg);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            let msg = format!(
                "failed to delete activation token file {}: {err}",
                path.display()
            );
            eprintln!("[worker] {msg}");
            log.push("warn", msg);
        }
    }
}

fn read_hostname_raw() -> String {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(raw) = std::fs::read_to_string(path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    if let Ok(raw) = std::env::var("HOSTNAME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    format!("worker-{}", std::process::id())
}

/// Returns a sanitized default fleet worker ID derived from the host's hostname.
pub fn default_worker_id() -> String {
    let raw = read_hostname_raw();
    let sanitized: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let trimmed = sanitized.trim_matches('-').to_string();
    if trimmed.is_empty() || validate_worker_id(&trimmed).is_err() {
        format!("worker-{}", std::process::id())
    } else {
        trimmed
    }
}

fn advertised_tools(cfg: &WorkerConfig) -> Vec<String> {
    let base = match cfg.allow_tools {
        Some(ref allowed) => HARNESS_TOOL_NAMES
            .iter()
            .filter(|name| allowed.iter().any(|a| a == *name))
            .map(|name| (*name).to_string())
            .collect(),
        None => Toolset::Worker.harness_tools(),
    };
    base.into_iter()
        // worker-lite has no agent tools (subagent / fleet).
        .filter(|name| cfg!(feature = "acp") || !matches!(name.as_str(), "subagent" | "fleet"))
        .collect()
}

fn effective_allowed_tools(cfg: &WorkerConfig) -> Vec<String> {
    advertised_tools(cfg)
}

pub const WORKER_LOG_MAX_LINES: usize = 1000;
pub const WORKER_LOG_MAX_BYTES: usize = 256 * 1024;
const PROCESS_SUMMARY_MAX_CHARS: usize = 200;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    s[..idx].to_string()
}

fn log_line_bytes(line: &LogLine) -> usize {
    line.level.len() + line.msg.len()
}

struct WorkerLogInner {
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

    fn push_at(&self, ts_ms: u64, level: &str, msg: impl Into<String>) {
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
        let mut guard = self.inner.lock().expect("worker log lock poisoned");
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
        let guard = self.inner.lock().expect("worker log lock poisoned");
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

    fn reload(&self) {
        let Some(path) = self.path() else { return };
        let Ok(raw) = std::fs::read_to_string(path) else {
            return;
        };
        let parsed: Vec<RunningTaskRecord> = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => match serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .and_then(|v| v.get("tasks").cloned())
                .and_then(|v| serde_json::from_value(v).ok())
            {
                Some(v) => v,
                None => return,
            },
        };
        if let Ok(mut guard) = self.entries.lock() {
            *guard = parsed;
        }
    }

    /// Snapshot of current entries.
    pub fn load(&self) -> Vec<RunningTaskRecord> {
        self.entries.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Inserts or replaces one entry and persists the journal (0600, atomic rename).
    pub fn add(&self, record: RunningTaskRecord) -> anyhow::Result<()> {
        let snapshot = {
            let mut guard = self.entries.lock().expect("running tasks lock poisoned");
            guard.retain(|r| r.id != record.id);
            guard.push(record);
            guard.clone()
        };
        self.persist(&snapshot)
    }

    /// Removes an entry after normal completion.
    pub fn remove(&self, id: &str) -> anyhow::Result<()> {
        let snapshot = {
            let mut guard = self.entries.lock().expect("running tasks lock poisoned");
            guard.retain(|r| r.id != id);
            guard.clone()
        };
        self.persist(&snapshot)
    }

    /// Clears the journal after the server accepted the interrupted-task report.
    pub fn clear(&self) -> anyhow::Result<()> {
        self.entries
            .lock()
            .expect("running tasks lock poisoned")
            .clear();
        self.persist(&[])
    }

    fn persist(&self, entries: &[RunningTaskRecord]) -> anyhow::Result<()> {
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

/// Params for worker/self_update.
#[derive(Debug, Deserialize)]
struct SelfUpdateParams {
    /// Exact signed manifest bytes, base64 encoded.
    manifest_b64: String,
    /// Ed25519 signature (base64 or 128 hex chars).
    signature: String,
    #[serde(default)]
    artifact_b64: Option<String>,
    #[serde(default)]
    artifact_path: Option<String>,
    /// Target triple override; defaults to the host target.
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    restart: bool,
}

trait WorkerLogTarget {
    fn worker_log(&self) -> &WorkerLog;
}

impl WorkerLogTarget for WorkerLog {
    fn worker_log(&self) -> &WorkerLog {
        self
    }
}

impl WorkerLogTarget for WorkerRuntime {
    fn worker_log(&self) -> &WorkerLog {
        &self.log
    }
}

macro_rules! wlog {
    ($target:expr, warn: $($arg:tt)+) => {{
        let msg = format!($($arg)+);
        eprintln!("[worker] {msg}");
        $target.worker_log().push("warn", msg);
    }};
    ($target:expr, error: $($arg:tt)+) => {{
        let msg = format!($($arg)+);
        eprintln!("[worker] {msg}");
        $target.worker_log().push("error", msg);
    }};
    ($target:expr, info: $($arg:tt)+) => {{
        let msg = format!($($arg)+);
        eprintln!("[worker] {msg}");
        $target.worker_log().push("info", msg);
    }};
    ($target:expr, $($arg:tt)+) => {{
        let msg = format!($($arg)+);
        eprintln!("[worker] {msg}");
        $target.worker_log().push("info", msg);
    }};
}

// Declared after `wlog!` so the child module can use the macro.
mod policy_gate;
use policy_gate::{LeaseState, PolicyHost};
mod tunnel;
pub use tunnel::default_access_log_path;
use tunnel::{DesktopHost, TunnelTable};

#[derive(Clone)]
struct ActiveTaskEntry {
    cancel_tx: watch::Sender<bool>,
    started_ms: u64,
    summary: String,
    backend: String,
    model: Option<String>,
    session_id: Arc<std::sync::Mutex<Option<String>>>,
}

#[derive(Clone)]
struct ActiveExecEntry {
    cancel_tx: watch::Sender<bool>,
    started_ms: u64,
    summary: String,
}

struct WorkerRuntime {
    cfg: WorkerConfig,
    guard: WorkspaceGuard,
    #[cfg(feature = "acp")]
    direct_handler: Arc<CallbackHandler>,
    /// Effective permission mode, shared with the ACP direct handler so `worker/configure`
    /// takes effect without a restart.
    permission: Arc<RwLock<PermissionMode>>,
    /// Runtime-mutable flags/tags/limits (U3).
    managed: Arc<std::sync::RwLock<ManagedWorkerSettings>>,
    rpc: RpcClient,
    log: WorkerLog,
    started_at: Instant,
    last_ping: Arc<Mutex<Instant>>,
    health_cache: Mutex<Option<(Instant, WorkerHealth)>>,
    draining: Arc<AtomicBool>,
    inflight_sem: Arc<Semaphore>,
    active_tasks: Arc<Mutex<HashMap<String, ActiveTaskEntry>>>,
    /// Running `fleet/exec_stream` commands by exec id.
    active_execs: Arc<Mutex<HashMap<String, ActiveExecEntry>>>,
    #[cfg(all(unix, feature = "shell-pty"))]
    active_shells: Arc<Mutex<HashMap<String, ShellControl>>>,
    #[cfg(all(unix, feature = "shell-pty"))]
    shells_finished: Arc<Notify>,
    tasks_finished: Arc<Notify>,
    active_uploads: Arc<Mutex<HashMap<String, UploadSlot>>>,
    /// `Some(code)` once a remote `shutdown`/`restart` asks the daemon to exit with `code`.
    exit_tx: watch::Sender<Option<i32>>,
    /// Local policy shared across reconnects (G14).
    host: Option<Arc<PolicyHost>>,
    /// In-memory task leases: dropped with this connection (G15).
    leases: std::sync::Mutex<LeaseState>,
    /// Open port-forward tunnels (R1).
    tunnels: TunnelTable,
    desktop: Arc<DesktopHost>,
    /// Persisted running-task journal for F24 interrupted-task reports.
    running_tasks: RunningTaskStore,
}

struct ActiveUpload {
    target: PathBuf,
    temp_path: PathBuf,
    file: std::fs::File,
    next_offset: u64,
    bytes: u64,
    hasher: ring::digest::Context,
    overwrite: bool,
    /// Unix permission bits to apply when finalizing the upload.
    mode: u32,
    last_activity: Instant,
}

enum UploadSlot {
    Busy,
    Ready(Box<ActiveUpload>),
}

#[cfg(all(unix, feature = "shell-pty"))]
struct CreditState {
    sent: u64,
    acked: u64,
}

#[cfg(all(unix, feature = "shell-pty"))]
struct ShellCredit {
    state: std::sync::Mutex<CreditState>,
    acked_tx: watch::Sender<u64>,
}

#[cfg(all(unix, feature = "shell-pty"))]
impl ShellCredit {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(CreditState { sent: 0, acked: 0 }),
            acked_tx: watch::channel(0).0,
        }
    }

    fn has_credit(&self) -> bool {
        let st = self.state.lock().expect("credit lock poisoned");
        st.sent.saturating_sub(st.acked) < SHELL_CREDIT_WINDOW
    }

    fn add_sent(&self, bytes: u64) {
        let mut st = self.state.lock().expect("credit lock poisoned");
        st.sent = st.sent.saturating_add(bytes);
    }

    fn add_ack(&self, bytes: u64) {
        let new_acked = {
            let mut st = self.state.lock().expect("credit lock poisoned");
            st.acked = st.acked.saturating_add(bytes).min(st.sent);
            st.acked
        };
        let _ = self.acked_tx.send(new_acked);
    }

    fn reset(&self) {
        {
            let mut st = self.state.lock().expect("credit lock poisoned");
            st.sent = 0;
            st.acked = 0;
        }
        let _ = self.acked_tx.send(0);
    }
}

#[cfg(all(unix, feature = "shell-pty"))]
enum ShellAttachCmd {
    Detach,
    Attach {
        cols: u16,
        rows: u16,
        reply: oneshot::Sender<usize>,
    },
}

#[cfg(all(unix, feature = "shell-pty"))]
#[derive(Clone)]
struct ShellControl {
    input_tx: mpsc::Sender<Vec<u8>>,
    resize_tx: watch::Sender<(u16, u16)>,
    close_tx: watch::Sender<Option<&'static str>>,
    attach_tx: mpsc::Sender<ShellAttachCmd>,
    credit: Arc<ShellCredit>,
    done_tx: watch::Sender<bool>,
    started_ms: u64,
    pid: Option<i64>,
    sandbox: String,
}

#[cfg(all(unix, feature = "shell-pty"))]
impl ShellControl {
    fn request_close(&self, reason: &'static str) {
        let _ = self.close_tx.send_if_modified(|cur| {
            if cur.is_none() {
                *cur = Some(reason);
                true
            } else {
                false
            }
        });
    }
}

impl WorkerRuntime {
    #[cfg_attr(not(test), allow(dead_code))]
    fn new(cfg: WorkerConfig, guard: WorkspaceGuard, rpc: RpcClient) -> Arc<Self> {
        let host = PolicyHost::load(&cfg).expect("test policy must load");
        let desktop = DesktopHost::load(&cfg).expect("test KVKK policy must load");
        Self::with_log(
            cfg,
            guard,
            rpc,
            WorkerLog::new(),
            host,
            desktop,
            RunningTaskStore::disabled(),
        )
    }

    fn with_log(
        cfg: WorkerConfig,
        guard: WorkspaceGuard,
        rpc: RpcClient,
        log: WorkerLog,
        host: Option<Arc<PolicyHost>>,
        desktop: Arc<DesktopHost>,
        running_tasks: RunningTaskStore,
    ) -> Arc<Self> {
        #[cfg(feature = "acp")]
        let (noop_tx, mut noop_rx) = mpsc::unbounded_channel();
        #[cfg(feature = "acp")]
        tokio::spawn(async move { while noop_rx.recv().await.is_some() {} });

        let permission = Arc::new(RwLock::new(cfg.permission));
        let managed = Arc::new(std::sync::RwLock::new(ManagedWorkerSettings::from_config(
            &cfg,
        )));

        #[cfg(feature = "acp")]
        let direct_handler = Arc::new(
            CallbackHandler::new(
                guard.clone(),
                Arc::clone(&permission),
                Arc::new(RwLock::new(SessionModels::default())),
                false,
                noop_tx,
                false,
                Arc::new(Mutex::new(String::new())),
                None,
                0,
            )
            .with_allowed_tools(Some(advertised_tools(&cfg)))
            .with_remote_target(Some(RemoteSubagentTarget {
                server_addr: cfg.server.clone(),
                token: cfg.token.clone(),
                fleet: None,
                tls: cfg.tls.clone(),
                advisor: None,
            })),
        );

        let max_inflight = cfg.max_inflight;
        let sweep = host.is_some();
        let runtime = Arc::new(Self {
            cfg,
            guard,
            #[cfg(feature = "acp")]
            direct_handler,
            permission,
            managed,
            rpc,
            log,
            started_at: Instant::now(),
            last_ping: Arc::new(Mutex::new(Instant::now())),
            health_cache: Mutex::new(None),
            draining: Arc::new(AtomicBool::new(false)),
            inflight_sem: Arc::new(Semaphore::new(max_inflight)),
            active_tasks: Arc::new(Mutex::new(HashMap::new())),
            active_execs: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(all(unix, feature = "shell-pty"))]
            active_shells: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(all(unix, feature = "shell-pty"))]
            shells_finished: Arc::new(Notify::new()),
            tasks_finished: Arc::new(Notify::new()),
            active_uploads: Arc::new(Mutex::new(HashMap::new())),
            exit_tx: watch::channel(None).0,
            host,
            leases: std::sync::Mutex::new(LeaseState::default()),
            tunnels: TunnelTable::default(),
            desktop,
            running_tasks,
        });
        if sweep {
            let weak = Arc::downgrade(&runtime);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let Some(rt) = weak.upgrade() else { break };
                    rt.sweep_leases().await;
                }
            });
        }
        runtime
    }

    fn settings_snapshot(&self) -> ManagedWorkerSettings {
        self.managed
            .read()
            .expect("managed settings lock poisoned")
            .clone()
    }

    async fn permission_mode(&self) -> PermissionMode {
        *self.permission.read().await
    }

    /// Handles worker/configure (U3): updates a managed worker at runtime and persists the result.
    async fn handle_configure(&self, req: IncomingRequest) {
        if !self.cfg.managed {
            wlog!(self, warn: "worker/configure rejected (worker is not managed)");
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "this worker is not managed; restart it with --managed to allow panel configuration",
                )
                .await;
            return;
        }
        let params: WorkerConfigureParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let mut next = self.settings_snapshot();
        if let Some(raw) = params.permission {
            let Some(permission) = PermissionMode::parse(&raw) else {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("invalid permission {raw} (use auto-read, plan, ask or auto-all)"),
                    )
                    .await;
                return;
            };
            if permission_rank(permission) > permission_rank(self.cfg.max_permission) {
                let msg = format!(
                    "permission {} exceeds this worker's --max-permission {}",
                    permission, self.cfg.max_permission
                );
                wlog!(self, warn: "{msg}");
                let _ = req.responder.err(ERR_DENIED, msg).await;
                return;
            }
            next.permission = permission;
        }
        if let Some(v) = params.allow_remote_shell {
            next.allow_remote_shell = v;
        }
        if let Some(v) = params.allow_remote_upload {
            next.allow_remote_upload = v;
        }
        if let Some(v) = params.allow_remote_control {
            next.allow_remote_control = v;
        }
        if let Some(max_tasks) = params.max_tasks {
            if !(1..=MAX_MANAGED_TASKS).contains(&max_tasks) {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("max_tasks must be 1..={MAX_MANAGED_TASKS}"),
                    )
                    .await;
                return;
            }
            next.max_tasks = max_tasks;
        }
        if let Some(tags) = params.tags {
            if let Err(msg) = validate_managed_tags(&tags) {
                let _ = req.responder.err(ERR_INVALID_PARAMS, msg).await;
                return;
            }
            next.tags = tags;
        }
        let Some(path) = self.cfg.managed_config_file.as_deref() else {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "worker has --managed but no --managed-config-file; cannot persist settings",
                )
                .await;
            return;
        };
        if let Err(err) = save_managed_settings(path, &next) {
            wlog!(self, error: "failed to persist managed settings: {err:#}");
            let _ = req
                .responder
                .err(
                    -32000,
                    format!("failed to persist managed settings: {err:#}"),
                )
                .await;
            return;
        }
        *self.permission.write().await = next.permission;
        *self
            .managed
            .write()
            .expect("managed settings lock poisoned") = next.clone();
        wlog!(
            self,
            "configure permission={} shell={} upload={} control={} max_tasks={} tags={:?}",
            next.permission,
            next.allow_remote_shell,
            next.allow_remote_upload,
            next.allow_remote_control,
            next.max_tasks,
            next.tags
        );
        let result = WorkerConfigureResult {
            permission: next.permission.to_string(),
            max_permission: self.cfg.max_permission.to_string(),
            allow_remote_shell: next.allow_remote_shell,
            allow_remote_upload: next.allow_remote_upload,
            allow_remote_control: next.allow_remote_control,
            max_tasks: next.max_tasks,
            tags: next.tags,
        };
        let _ = req
            .responder
            .ok(serde_json::to_value(result).unwrap_or(Value::Null))
            .await;
    }

    /// R7: collects the detailed inventory off the async runtime. Replies
    /// `{unchanged: true}` when the content hash equals `known_sha256`.
    async fn handle_inventory_collect(&self, req: IncomingRequest) {
        let known = req
            .params
            .get("known_sha256")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        match tokio::task::spawn_blocking(crate::inventory::collect).await {
            Ok(inv) => {
                let value = if known.as_deref() == Some(inv.sha256.as_str()) {
                    json!({
                        "unchanged": true,
                        "sha256": inv.sha256,
                        "collected_at_unix": inv.collected_at_unix,
                    })
                } else {
                    json!({ "unchanged": false, "inventory": inv })
                };
                let _ = req.responder.ok(value).await;
            }
            Err(err) => {
                let _ = req
                    .responder
                    .err(-32000, format!("inventory collection failed: {err}"))
                    .await;
            }
        }
    }

    async fn collect_health(&self) -> WorkerHealth {
        const HEALTH_CACHE_TTL: Duration = Duration::from_secs(10);
        let mut h = {
            let mut cache = self.health_cache.lock().await;
            if let Some((at, cached)) = cache.as_ref()
                && at.elapsed() < HEALTH_CACHE_TTL
            {
                cached.clone()
            } else {
                let collected = health::collect(self.guard.root());
                *cache = Some((Instant::now(), collected.clone()));
                collected
            }
        };
        h.worker_uptime_secs = Some(self.started_at.elapsed().as_secs());
        h.acp_tasks = u32::try_from(self.active_tasks.lock().await.len()).ok();
        h.execs = u32::try_from(self.active_execs.lock().await.len()).ok();
        h
    }

    async fn handle_request(self: Arc<Self>, mut req: IncomingRequest) {
        if let Err((code, msg)) = self.policy_gate(&mut req).await {
            wlog!(self, warn: "{} refused: {msg}", req.method);
            let _ = req.responder.err(code, msg).await;
            return;
        }
        match req.method.as_str() {
            "ping" => {
                *self.last_ping.lock().await = Instant::now();
                let ts = req.params.get("ts").cloned().unwrap_or(Value::Null);
                let draining = self.draining.load(Ordering::SeqCst);
                let health = self.collect_health().await;
                let _ = req
                    .responder
                    .ok(json!({ "pong": ts, "draining": draining, "health": health }))
                    .await;
            }
            "worker/control" => {
                self.handle_control(req).await;
            }
            "worker/action" => {
                self.handle_action(req).await;
            }
            "worker/policy_update" => {
                self.handle_policy_update(req).await;
            }
            "worker/lease_grant" => {
                self.handle_lease_grant(req).await;
            }
            "worker/lease_revoke" => {
                self.handle_lease_revoke(req).await;
            }
            "worker/task_ended" => {
                self.handle_task_ended(req).await;
            }
            "worker/configure" => {
                self.handle_configure(req).await;
            }
            "worker/inventory_collect" => {
                self.handle_inventory_collect(req).await;
            }
            "worker/logs" => {
                self.handle_logs(req).await;
            }
            "worker/processes" => {
                self.handle_processes(req).await;
            }
            "worker/kill" => {
                self.handle_kill(req).await;
            }
            "worker/self_update" => {
                self.handle_self_update(req).await;
            }
            "worker/os_updates" => {
                self.handle_os_updates(req).await;
            }
            #[cfg(feature = "acp")]
            "sessions/list" => {
                self.handle_sessions_list(req).await;
            }
            #[cfg(feature = "acp")]
            "sessions/history" => {
                self.handle_sessions_history(req).await;
            }
            #[cfg(not(feature = "acp"))]
            "sessions/list" | "sessions/history" | "fleet/run_task" => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, "not supported by worker-lite")
                    .await;
            }
            "files/list" => {
                self.handle_files_list(req).await;
            }
            "files/stat" => {
                self.handle_files_stat(req).await;
            }
            "files/read" => {
                self.handle_files_read(req).await;
            }
            "files/write" => {
                self.handle_files_write(req).await;
            }
            "harness/tool_call" => {
                self.handle_tool_call(req).await;
            }
            #[cfg(feature = "acp")]
            "fleet/run_task" => {
                self.handle_run_task(req).await;
            }
            "fleet/cancel" => {
                self.handle_cancel_task(req).await;
            }
            "fleet/exec_stream" => {
                self.handle_exec_stream(req).await;
            }
            "fleet/exec_cancel" => {
                self.handle_exec_cancel(req).await;
            }
            "tunnel/open" => {
                self.handle_tunnel_open(req).await;
            }
            "shell/open" => {
                self.handle_shell_open(req).await;
            }
            "shell/attach" => {
                self.handle_shell_attach(req).await;
            }
            "shell/close" => {
                self.handle_shell_close(req).await;
            }
            other => {
                let _ = req
                    .responder
                    .err(ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))
                    .await;
            }
        }
    }

    /// Remote lifecycle control (`worker/control`). Opt-in via `--allow-remote-control`.
    ///
    /// `restart` exits with [`WORKER_RESTART_EXIT_CODE`]; a supervisor (systemd
    /// `Restart=on-failure` / `Restart=always`) is expected to start the worker again.
    async fn handle_control(&self, req: IncomingRequest) {
        if !self.settings_snapshot().allow_remote_control {
            wlog!(self, warn: "control action denied (remote control disabled)");
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "remote control is disabled on this worker (start it with --allow-remote-control)",
                )
                .await;
            return;
        }
        let params: ControlParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let exit_code = match params.action {
            ControlAction::Drain => {
                self.draining.store(true, Ordering::SeqCst);
                None
            }
            ControlAction::Undrain => {
                self.draining.store(false, Ordering::SeqCst);
                None
            }
            ControlAction::Shutdown => Some(0),
            ControlAction::Restart => Some(WORKER_RESTART_EXIT_CODE),
        };
        if exit_code.is_some() {
            // Stop accepting new work immediately; the connection loop does the graceful drain.
            self.draining.store(true, Ordering::SeqCst);
        }
        wlog!(
            self,
            "control action={} draining={}",
            params.action.as_str(),
            self.draining.load(Ordering::SeqCst)
        );
        let _ = req
            .responder
            .ok(json!({
                "ok": true,
                "action": params.action.as_str(),
                "draining": self.draining.load(Ordering::SeqCst),
            }))
            .await;
        if let Some(code) = exit_code {
            let _ = self.exit_tx.send(Some(code));
        }
    }

    async fn handle_logs(&self, req: IncomingRequest) {
        let params: WorkerLogsParams = if req.params.is_null() {
            WorkerLogsParams::default()
        } else {
            match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(err) => {
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                        .await;
                    return;
                }
            }
        };
        let lines = self.log.query(params.since_ts_ms, params.limit);
        let _ = req.responder.ok(json!({ "lines": lines })).await;
    }

    async fn handle_processes(&self, req: IncomingRequest) {
        let mut processes = Vec::new();
        {
            let tasks = self.active_tasks.lock().await;
            for (id, entry) in tasks.iter() {
                processes.push(WorkerProcess {
                    kind: "prompt".to_string(),
                    id: id.clone(),
                    started_ms: entry.started_ms,
                    pid: None,
                    summary: entry.summary.clone(),
                });
            }
        }
        {
            let execs = self.active_execs.lock().await;
            for (id, entry) in execs.iter() {
                processes.push(WorkerProcess {
                    kind: "exec".to_string(),
                    id: id.clone(),
                    started_ms: entry.started_ms,
                    pid: None,
                    summary: entry.summary.clone(),
                });
            }
        }
        #[cfg(all(unix, feature = "shell-pty"))]
        {
            let shells = self.active_shells.lock().await;
            for (id, ctrl) in shells.iter() {
                processes.push(WorkerProcess {
                    kind: "shell".to_string(),
                    id: id.clone(),
                    started_ms: ctrl.started_ms,
                    pid: ctrl.pid,
                    summary: ctrl.sandbox.clone(),
                });
            }
        }
        processes.sort_by(|a, b| {
            a.started_ms
                .cmp(&b.started_ms)
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| a.id.cmp(&b.id))
        });
        let _ = req.responder.ok(json!({ "processes": processes })).await;
    }

    async fn handle_kill(&self, req: IncomingRequest) {
        let params: WorkerKillParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        if params.id.trim().is_empty() {
            let _ = req
                .responder
                .err(ERR_INVALID_PARAMS, "id must be non-empty")
                .await;
            return;
        }
        let killed = match params.kind.as_str() {
            "prompt" => {
                if let Some(entry) = self.active_tasks.lock().await.get(&params.id).cloned() {
                    let _ = entry.cancel_tx.send(true);
                    true
                } else {
                    false
                }
            }
            "exec" => {
                if let Some(entry) = self.active_execs.lock().await.get(&params.id).cloned() {
                    let _ = entry.cancel_tx.send(true);
                    true
                } else {
                    false
                }
            }
            "shell" => {
                if !self.settings_snapshot().allow_remote_shell {
                    wlog!(
                        self,
                        warn: "kill shell denied id={} (remote shell disabled)",
                        params.id
                    );
                    let _ = req
                        .responder
                        .err(
                            ERR_DENIED,
                            "remote shell is disabled on this worker (start it with --allow-remote-shell)",
                        )
                        .await;
                    return;
                }
                #[cfg(not(all(unix, feature = "shell-pty")))]
                {
                    false
                }
                #[cfg(all(unix, feature = "shell-pty"))]
                {
                    let ctrl = self.active_shells.lock().await.get(&params.id).cloned();
                    if let Some(ctrl) = ctrl {
                        let mut done_rx = ctrl.done_tx.subscribe();
                        ctrl.request_close("killed by admin");
                        let _ = tokio::time::timeout(
                            Duration::from_secs(2),
                            done_rx.wait_for(|&done| done),
                        )
                        .await;
                        true
                    } else {
                        false
                    }
                }
            }
            other => {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("invalid process kind `{other}` (expected prompt|exec|shell)"),
                    )
                    .await;
                return;
            }
        };
        if killed {
            wlog!(self, warn: "kill kind={} id={} killed=true", params.kind, params.id);
        } else {
            wlog!(
                self,
                "kill kind={} id={} killed=false",
                params.kind,
                params.id
            );
        }
        let _ = req.responder.ok(json!({ "killed": killed })).await;
    }

    async fn handle_self_update(&self, req: IncomingRequest) {
        if !self.cfg.allow_self_update {
            let _ = req
                .responder
                .err(ERR_DENIED, "self-update is disabled on this worker")
                .await;
            return;
        }
        let params: SelfUpdateParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let manifest_bytes = match b64_decode(&params.manifest_b64) {
            Some(b) => b,
            None => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, "manifest_b64 is not valid base64")
                    .await;
                return;
            }
        };
        let manifest = match crate::update::UpdateManifest::from_bytes(&manifest_bytes) {
            Ok(m) => m,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid manifest: {err:#}"))
                    .await;
                return;
            }
        };
        let keys = if self.cfg.update_pubkeys.is_empty() {
            crate::update::configured_pubkeys()
        } else {
            self.cfg.update_pubkeys.clone()
        };
        let target = params.target.unwrap_or_else(default_update_target);
        let current = env!("CARGO_PKG_VERSION");
        let artifact = match manifest.verify(
            &manifest_bytes,
            &params.signature,
            &keys,
            current,
            &target,
            now_ms() / 1000,
        ) {
            Ok(a) => a,
            Err(err) => {
                wlog!(self, warn: "self-update rejected: {err:#}");
                let _ = req
                    .responder
                    .err(ERR_DENIED, format!("update rejected: {err:#}"))
                    .await;
                return;
            }
        };
        let artifact_bytes = match crate::update::read_artifact_bytes(
            &artifact,
            params.artifact_b64.as_deref(),
            params.artifact_path.as_deref(),
        ) {
            Ok(b) => b,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("update artifact: {err:#}"))
                    .await;
                return;
            }
        };
        let target_bin = match std::env::current_exe() {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(-32000, format!("cannot resolve current executable: {err}"))
                    .await;
                return;
            }
        };
        let pending_path = default_update_pending_path(&self.cfg);
        let staged = match crate::update::stage_artifact(&artifact_bytes, &artifact, &target_bin) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(-32000, format!("failed to stage update: {err:#}"))
                    .await;
                return;
            }
        };
        let pending = match crate::update::install_staged(
            &staged,
            &target_bin,
            &pending_path,
            current,
            &manifest.version,
        ) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(-32000, format!("failed to install update: {err:#}"))
                    .await;
                return;
            }
        };
        wlog!(
            self,
            "self-update installed version={} backup={} restart={}",
            manifest.version,
            pending.backup,
            params.restart
        );
        let _ = req
            .responder
            .ok(json!({
                "ok": true,
                "from": current,
                "to": manifest.version,
                "channel": manifest.channel,
                "backup": pending.backup,
                "restart": params.restart,
            }))
            .await;
        if params.restart {
            let _ = self.exit_tx.send(Some(WORKER_RESTART_EXIT_CODE));
        }
    }

    async fn handle_os_updates(&self, req: IncomingRequest) {
        let status = crate::update::collect_os_update_status().await;
        if let Some(ref err) = status.error {
            wlog!(self, warn: "OS update check: {err}");
        }
        let _ = req.responder.ok(json!(status)).await;
    }

    #[cfg(feature = "acp")]
    async fn running_session_snapshots(&self) -> Vec<RunningSessionInfo> {
        let tasks = self.active_tasks.lock().await;
        let mut out = Vec::new();
        for (task_id, entry) in tasks.iter() {
            let sid = entry.session_id.lock().ok().and_then(|g| g.clone());
            if let Some(session_id) = sid {
                out.push(RunningSessionInfo {
                    task_id: task_id.clone(),
                    session_id,
                    started_ms: entry.started_ms,
                    summary: entry.summary.clone(),
                    backend: entry.backend.clone(),
                    model: entry.model.clone(),
                });
            }
        }
        out
    }

    #[cfg(feature = "acp")]
    async fn handle_sessions_list(&self, req: IncomingRequest) {
        let limit = if req.params.is_null() {
            SESSIONS_LIST_MAX
        } else {
            let params: SessionsListParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(err) => {
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                        .await;
                    return;
                }
            };
            params
                .limit
                .unwrap_or(SESSIONS_LIST_MAX)
                .clamp(1, SESSIONS_LIST_MAX)
        };
        let running = self.running_session_snapshots().await;
        let cwd = self.guard.root().to_path_buf();
        let res = tokio::task::spawn_blocking(move || {
            let store = HistoryStore::default_store();
            list_worker_sessions(&store, &cwd, &running, limit)
        })
        .await;
        match res {
            Ok(Ok(val)) => {
                let _ = req.responder.ok(val).await;
            }
            Ok(Err(err)) => {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("failed to list sessions: {err:#}"),
                    )
                    .await;
            }
            Err(err) => {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("sessions/list task failed: {err}"),
                    )
                    .await;
            }
        }
    }

    #[cfg(feature = "acp")]
    async fn handle_sessions_history(&self, req: IncomingRequest) {
        let params: SessionHistoryParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        if let Err(err) = validate_session_id(&params.session_id) {
            let _ = req
                .responder
                .err(ERR_INVALID_PARAMS, format!("invalid session_id: {err}"))
                .await;
            return;
        }
        let max_bytes = params
            .max_bytes
            .unwrap_or(SESSION_HISTORY_MAX_BYTES)
            .min(SESSION_HISTORY_MAX_BYTES);
        let cwd = self.guard.root().to_path_buf();
        let sid = params.session_id;
        let res = tokio::task::spawn_blocking(move || {
            let store = HistoryStore::default_store();
            get_worker_session_history(&store, &cwd, &sid, max_bytes)
        })
        .await;
        match res {
            Ok(Ok(val)) => {
                let _ = req.responder.ok(val).await;
            }
            Ok(Err((code, msg))) => {
                let _ = req.responder.err(code, msg).await;
            }
            Err(err) => {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("sessions/history task failed: {err}"),
                    )
                    .await;
            }
        }
    }

    fn check_tool_allowed(&self, tool: &str) -> Result<(), (i64, String)> {
        if !effective_allowed_tools(&self.cfg).iter().any(|a| a == tool) {
            return Err((
                ERR_DENIED,
                format!("tool '{tool}' is disabled on this worker"),
            ));
        }
        Ok(())
    }

    async fn handle_files_list(&self, req: IncomingRequest) {
        if let Err((code, msg)) = self.check_tool_allowed("ls") {
            let _ = req.responder.err(code, msg).await;
            return;
        }
        let params: FileListParams = if req.params.is_null() {
            FileListParams::default()
        } else {
            match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(err) => {
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                        .await;
                    return;
                }
            }
        };
        let guard = self.guard.clone();
        let dir = params.path.clone();
        let res =
            tokio::task::spawn_blocking(move || files_list_blocking(&guard, &params.path)).await;
        match res {
            Ok(Ok(mut val)) => {
                self.filter_listing(&dir, &mut val);
                let _ = req.responder.ok(val).await;
            }
            Ok(Err((code, msg))) => {
                let _ = req.responder.err(code, msg).await;
            }
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("files/list task failed: {err}"))
                    .await;
            }
        }
    }

    async fn handle_files_stat(&self, req: IncomingRequest) {
        if let Err((code, msg)) = self.check_tool_allowed("read") {
            let _ = req.responder.err(code, msg).await;
            return;
        }
        let params: FileStatParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let guard = self.guard.clone();
        let res =
            tokio::task::spawn_blocking(move || files_stat_blocking(&guard, &params.path)).await;
        match res {
            Ok(Ok((val, log_info))) => {
                if let Some((path, size)) = log_info {
                    wlog!(self, "file stat path={} size={}", path, size);
                }
                let _ = req.responder.ok(val).await;
            }
            Ok(Err((code, msg))) => {
                let _ = req.responder.err(code, msg).await;
            }
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("files/stat task failed: {err}"))
                    .await;
            }
        }
    }

    async fn handle_files_read(&self, req: IncomingRequest) {
        if let Err((code, msg)) = self.check_tool_allowed("read") {
            let _ = req.responder.err(code, msg).await;
            return;
        }
        let params: FileReadParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let guard = self.guard.clone();
        let res = tokio::task::spawn_blocking(move || {
            files_read_blocking(&guard, &params.path, params.offset, params.len)
        })
        .await;
        match res {
            Ok(Ok(val)) => {
                let _ = req.responder.ok(val).await;
            }
            Ok(Err((code, msg))) => {
                let _ = req.responder.err(code, msg).await;
            }
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("files/read task failed: {err}"))
                    .await;
            }
        }
    }

    async fn handle_files_write(&self, req: IncomingRequest) {
        if !self.settings_snapshot().allow_remote_upload {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "remote upload is disabled on this worker (start it with --allow-remote-upload)",
                )
                .await;
            return;
        }
        if let Err((code, msg)) = self.check_tool_allowed("edit") {
            let _ = req.responder.err(code, msg).await;
            return;
        }
        if self.permission_mode().await == PermissionMode::Plan {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "permission denied: remote upload is disabled in plan mode",
                )
                .await;
            return;
        }
        let params: FileWriteParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        if let Err(err) = validate_upload_id(&params.upload_id) {
            let _ = req
                .responder
                .err(ERR_INVALID_PARAMS, format!("invalid upload_id: {err}"))
                .await;
            return;
        }

        let upload_id = params.upload_id.clone();
        let mut stale_temps = Vec::new();
        let existing: Option<Box<ActiveUpload>> = {
            let mut uploads = self.active_uploads.lock().await;
            let stale_ids: Vec<String> = uploads
                .iter()
                .filter_map(|(id, slot)| match slot {
                    UploadSlot::Ready(u)
                        if u.last_activity.elapsed()
                            > Duration::from_secs(FILE_UPLOAD_IDLE_SECS) =>
                    {
                        Some(id.clone())
                    }
                    _ => None,
                })
                .collect();
            for id in stale_ids {
                if let Some(UploadSlot::Ready(u)) = uploads.remove(&id) {
                    drop(u.file);
                    stale_temps.push(u.temp_path);
                }
            }

            match uploads.get(&upload_id) {
                Some(UploadSlot::Busy) => {
                    drop(uploads);
                    if !stale_temps.is_empty() {
                        let _ = tokio::task::spawn_blocking(move || {
                            for p in stale_temps {
                                let _ = std::fs::remove_file(p);
                            }
                        })
                        .await;
                    }
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, "upload chunk already in progress")
                        .await;
                    return;
                }
                Some(UploadSlot::Ready(_)) => {
                    let Some(UploadSlot::Ready(u)) = uploads.remove(&upload_id) else {
                        unreachable!();
                    };
                    uploads.insert(upload_id.clone(), UploadSlot::Busy);
                    Some(u)
                }
                None => {
                    if params.offset != 0 {
                        drop(uploads);
                        if !stale_temps.is_empty() {
                            let _ = tokio::task::spawn_blocking(move || {
                                for p in stale_temps {
                                    let _ = std::fs::remove_file(p);
                                }
                            })
                            .await;
                        }
                        let _ = req
                            .responder
                            .err(ERR_INVALID_PARAMS, "unexpected offset")
                            .await;
                        return;
                    }
                    if uploads.len() >= FILE_UPLOADS_MAX_CONCURRENT {
                        drop(uploads);
                        if !stale_temps.is_empty() {
                            let _ = tokio::task::spawn_blocking(move || {
                                for p in stale_temps {
                                    let _ = std::fs::remove_file(p);
                                }
                            })
                            .await;
                        }
                        let _ = req
                            .responder
                            .err(ERR_WORKER_BUSY, "too many concurrent uploads")
                            .await;
                        return;
                    }
                    uploads.insert(upload_id.clone(), UploadSlot::Busy);
                    None
                }
            }
        };

        let guard = self.guard.clone();
        let res = tokio::task::spawn_blocking(move || {
            for p in stale_temps {
                let _ = std::fs::remove_file(p);
            }
            files_write_blocking(&guard, existing, params)
        })
        .await;

        let mut uploads = self.active_uploads.lock().await;
        uploads.remove(&upload_id);
        match res {
            Ok(Ok(WriteOutcome::Continue(u))) => {
                let next_offset = u.next_offset;
                uploads.insert(upload_id, UploadSlot::Ready(u));
                drop(uploads);
                let _ = req
                    .responder
                    .ok(json!({ "ok": true, "offset": next_offset }))
                    .await;
            }
            Ok(Ok(WriteOutcome::Finished { path, size, sha256 })) => {
                drop(uploads);
                wlog!(self, "file upload path={} size={}", path, size);
                let _ = req
                    .responder
                    .ok(json!({
                        "path": path,
                        "size": size,
                        "sha256": sha256,
                    }))
                    .await;
            }
            Ok(Err((code, msg))) => {
                drop(uploads);
                let _ = req.responder.err(code, msg).await;
            }
            Err(err) => {
                drop(uploads);
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("files/write task failed: {err}"),
                    )
                    .await;
            }
        }
    }

    async fn handle_tool_call(&self, req: IncomingRequest) {
        if self.draining.load(Ordering::SeqCst) {
            let _ = req
                .responder
                .err(ERR_WORKER_BUSY, "worker is draining")
                .await;
            return;
        }
        let Ok(_permit) = self.inflight_sem.clone().try_acquire_owned() else {
            let _ = req
                .responder
                .err(ERR_WORKER_BUSY, "worker inflight capacity reached")
                .await;
            return;
        };

        let params: ToolCallParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };

        if let Err((_, msg)) = self.check_tool_allowed(&params.name) {
            let _ = req
                .responder
                .ok(json!({
                    "output": msg,
                    "isError": true
                }))
                .await;
            return;
        }

        #[cfg(feature = "acp")]
        if params.name == "shell" && self.permission_mode().await == PermissionMode::Ask {
            let command = params
                .arguments
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("shell")
                .to_string();
            let approved = Self::request_remote_exec_approval(
                &self.rpc,
                format!("exec:tool-{}", random_hex(8)),
                format!(
                    "exec: {}",
                    truncate_chars(&command, APPROVAL_TITLE_MAX_CHARS)
                ),
                command,
                self.cfg.approval_timeout_secs,
            )
            .await;
            if !approved {
                let _ = req
                    .responder
                    .ok(json!({
                        "output": with_hint("permission denied for shell: remote approval was denied or timed out"),
                        "isError": true
                    }))
                    .await;
                return;
            }
            let res =
                harness_core::tools::execute_core_tool(&self.guard, &params.name, params.arguments)
                    .await;
            let _ = req
                .responder
                .ok(json!({ "output": res.output, "isError": res.is_error }))
                .await;
            return;
        }

        let forwarded = json!({
            "name": params.name,
            "arguments": params.arguments,
        });
        #[cfg(feature = "acp")]
        match self
            .direct_handler
            .handle_harness_tool_call(&forwarded)
            .await
        {
            Ok(val) => {
                let _ = req.responder.ok(val).await;
            }
            Err((code, msg)) => {
                let _ = req.responder.err(code, msg).await;
            }
        }
        #[cfg(not(feature = "acp"))]
        {
            let _ = forwarded;
            let res = self
                .execute_core_tool_call(&params.name, params.arguments)
                .await;
            let _ = req.responder.ok(res).await;
        }
    }

    /// worker-lite: run a core tool directly, applying the worker's `PermissionMode`.
    #[cfg(not(feature = "acp"))]
    async fn execute_core_tool_call(&self, name: &str, args: Value) -> Value {
        let denied = |msg: String| json!({ "output": msg, "isError": true });
        let permission = self.permission_mode().await;
        if permission == PermissionMode::Ask {
            if name != "shell" {
                return denied(with_hint(format!(
                    "tool '{name}' requires approval in ask mode (worker-lite only forwards exec approvals)"
                )));
            }
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("shell")
                .to_string();
            let approved = Self::request_remote_exec_approval(
                &self.rpc,
                format!("exec:tool-{}", random_hex(8)),
                format!(
                    "exec: {}",
                    truncate_chars(&command, APPROVAL_TITLE_MAX_CHARS)
                ),
                command,
                self.cfg.approval_timeout_secs,
            )
            .await;
            if !approved {
                return denied(with_hint(
                    "permission denied for shell: remote approval was denied or timed out",
                ));
            }
            let res = harness_core::tools::execute_core_tool(&self.guard, name, args).await;
            return json!({ "output": res.output, "isError": res.is_error });
        }
        let allowed = match (permission, name) {
            (_, "ls" | "read" | "search") => true,
            (PermissionMode::AutoAll, _) => true,
            (PermissionMode::AutoRead, _) => false,
            (PermissionMode::Plan, _) => false,
            (PermissionMode::Ask, _) => false,
        };
        if !allowed {
            return denied(format!(
                "tool '{name}' requires approval; denied in permission mode '{}' (worker-lite has no interactive approval)",
                permission
            ));
        }
        let res = harness_core::tools::execute_core_tool(&self.guard, name, args).await;
        json!({ "output": res.output, "isError": res.is_error })
    }

    /// Sends a fleet/permission_request and waits for the operator decision (default deny on
    /// timeout or transport failure). Task IDs for exec approvals are prefixed with exec:.
    async fn request_remote_exec_approval(
        rpc: &RpcClient,
        task_id: String,
        title: String,
        summary: String,
        timeout_secs: u64,
    ) -> bool {
        let timeout_secs = timeout_secs.clamp(APPROVAL_MIN_TIMEOUT_SECS, APPROVAL_MAX_TIMEOUT_SECS);
        let rpc_timeout = Duration::from_secs(timeout_secs.saturating_add(15));
        Self::request_remote_exec_approval_with_timeout(
            rpc,
            task_id,
            title,
            summary,
            timeout_secs,
            rpc_timeout,
        )
        .await
    }

    /// Testable form with an explicit transport timeout / approval timeout.
    async fn request_remote_exec_approval_with_timeout(
        rpc: &RpcClient,
        task_id: String,
        title: String,
        summary: String,
        approval_timeout_secs: u64,
        transport_timeout: Duration,
    ) -> bool {
        let params = PermissionRequestParams {
            task_id,
            title: truncate_chars(&title, APPROVAL_TITLE_MAX_CHARS),
            kind: Some("exec".to_string()),
            summary: truncate_chars(&summary, APPROVAL_SUMMARY_MAX_CHARS),
            timeout_secs: Some(
                approval_timeout_secs.clamp(APPROVAL_MIN_TIMEOUT_SECS, APPROVAL_MAX_TIMEOUT_SECS),
            ),
        };
        let Ok(payload) = serde_json::to_value(&params) else {
            return false;
        };
        matches!(
            tokio::time::timeout(transport_timeout, rpc.request("fleet/permission_request", payload))
                .await,
            Ok(Ok(ref value)) if value.get("decision").and_then(Value::as_str) == Some("allow")
        )
    }

    /// `fleet/exec_stream`: same gates as `harness/tool_call {name: "shell"}` (draining, inflight
    /// capacity, tool allowlist, non-interactive permission policy, workspace guard + sandbox),
    /// but output is streamed as `fleet/exec_out` notifications while the command runs.
    async fn handle_exec_stream(&self, req: IncomingRequest) {
        if self.draining.load(Ordering::SeqCst) {
            let _ = req
                .responder
                .err(ERR_WORKER_BUSY, "worker is draining")
                .await;
            return;
        }
        let Ok(_permit) = self.inflight_sem.clone().try_acquire_owned() else {
            let _ = req
                .responder
                .err(ERR_WORKER_BUSY, "worker inflight capacity reached")
                .await;
            return;
        };
        let params: ExecStreamParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        if params.exec_id.trim().is_empty() || params.exec_id.len() > 128 {
            let _ = req
                .responder
                .err(ERR_INVALID_PARAMS, "exec_id must be 1..=128 bytes")
                .await;
            return;
        }
        if let Err((code, msg)) = self.check_tool_allowed("shell") {
            let _ = req.responder.err(code, msg).await;
            return;
        }
        // auto-all runs directly; ask is routed to the F18 approval queue; everything else is
        // denied immediately.
        let permission = self.permission_mode().await;
        if permission != PermissionMode::AutoAll {
            if permission == PermissionMode::Ask {
                let approved = Self::request_remote_exec_approval(
                    &self.rpc,
                    format!("exec:{}", params.exec_id),
                    format!(
                        "exec: {}",
                        truncate_chars(&params.command, APPROVAL_TITLE_MAX_CHARS)
                    ),
                    params.command.clone(),
                    self.cfg.approval_timeout_secs,
                )
                .await;
                if !approved {
                    let _ = req
                        .responder
                        .err(
                            ERR_DENIED,
                            with_hint(
                                "permission denied for shell: remote approval was denied or timed out",
                            ),
                        )
                        .await;
                    return;
                }
                wlog!(self, "exec approved remotely id={}", params.exec_id);
            } else {
                let denial = format!(
                    "permission denied for shell in permission mode {permission} (start the worker with --permission auto-all or ask)"
                );
                let _ = req.responder.err(ERR_DENIED, with_hint(denial)).await;
                return;
            }
        }

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let exec_summary = truncate_chars(&params.command, PROCESS_SUMMARY_MAX_CHARS);
        {
            let mut execs = self.active_execs.lock().await;
            if execs.contains_key(&params.exec_id) {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("duplicate exec_id `{}`", params.exec_id),
                    )
                    .await;
                return;
            }
            execs.insert(
                params.exec_id.clone(),
                ActiveExecEntry {
                    cancel_tx,
                    started_ms: now_ms(),
                    summary: exec_summary,
                },
            );
        }
        wlog!(self, "exec start id={}", params.exec_id);

        let (chunk_tx, mut chunk_rx) = mpsc::channel::<ShellChunk>(64);
        let fwd_rpc = self.rpc.clone();
        let fwd_id = params.exec_id.clone();
        let forwarder = tokio::spawn(async move {
            let mut sent: u64 = 0;
            while let Some(chunk) = chunk_rx.recv().await {
                let payload = match chunk {
                    ShellChunk::Data(stream, data) => json!({
                        "exec_id": fwd_id,
                        "stream": stream.as_str(),
                        "b64": b64_encode(&data),
                    }),
                    ShellChunk::Gap(n) => json!({ "exec_id": fwd_id, "gap": n }),
                };
                if fwd_rpc.notify("fleet/exec_out", payload).await.is_err() {
                    break;
                }
                sent += 1;
            }
            sent
        });

        let max_bytes = params
            .max_bytes
            .unwrap_or(EXEC_DEFAULT_MAX_BYTES)
            .min(EXEC_HARD_MAX_BYTES);
        let timeout_ms = params.timeout_ms.unwrap_or(30_000);
        let res = run_shell_streaming(
            &self.guard,
            ShellArgs {
                command: params.command,
                cwd: params.cwd,
                timeout_ms: Some(timeout_ms),
                max_output: None,
                sandbox: None,
            },
            chunk_tx,
            cancel_rx,
            EXEC_CHUNK_BYTES,
            max_bytes,
        )
        .await;
        // All output notifications are written before the reply.
        // `chunks` lets the server wait until it has routed every notification (the response
        // is not ordered with the notification queue on the server). Omitted if the forwarder
        // did not finish, which makes the server fall back to its grace wait.
        let chunks = match tokio::time::timeout(Duration::from_secs(10), forwarder).await {
            Ok(Ok(n)) => Some(n),
            _ => None,
        };
        self.active_execs.lock().await.remove(&params.exec_id);

        match res {
            Ok(exit) => {
                let status = if exit.cancelled {
                    "cancelled"
                } else if exit.timed_out {
                    "timeout"
                } else if exit.exit_code == Some(0) {
                    "ok"
                } else {
                    "failed"
                };
                wlog!(
                    self,
                    "exec end id={} status={} duration_ms={}",
                    params.exec_id,
                    status,
                    exit.duration_ms
                );
                let mut reply = json!({
                    "exec_id": params.exec_id,
                    "status": status,
                    "exitCode": exit.exit_code,
                    "summary": exit.summary,
                    "duration_ms": exit.duration_ms,
                    "sandbox": exit.sandbox,
                    "total_bytes": exit.total_bytes,
                    "dropped_bytes": exit.dropped_bytes,
                });
                if let Some(n) = chunks {
                    reply["chunks"] = json!(n);
                }
                let _ = req.responder.ok(reply).await;
            }
            Err(err) => {
                wlog!(self, error: "exec error id={}: {err:#}", params.exec_id);
                let _ = req.responder.err(-32000, format!("{err:#}")).await;
            }
        }
    }

    async fn handle_exec_cancel(&self, req: IncomingRequest) {
        let params: ExecCancelParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let found = match self.active_execs.lock().await.get(&params.exec_id) {
            Some(entry) => {
                let _ = entry.cancel_tx.send(true);
                true
            }
            None => false,
        };
        wlog!(self, "exec cancel id={} found={}", params.exec_id, found);
        let _ = req.responder.ok(json!({ "cancelled": found })).await;
    }

    async fn handle_notification(&self, notif: IncomingNotification) {
        if notif.method.starts_with("tunnel/") {
            self.handle_tunnel_notification(&notif.method, notif.params);
            return;
        }
        #[cfg(all(unix, feature = "shell-pty"))]
        match notif.method.as_str() {
            "shell/input" => {
                let Ok(params) = serde_json::from_value::<ShellInputParams>(notif.params) else {
                    return;
                };
                let Some(ctrl) = self
                    .active_shells
                    .lock()
                    .await
                    .get(&params.shell_id)
                    .cloned()
                else {
                    return;
                };
                let max_b64 = SHELL_INPUT_MAX_BYTES.div_ceil(3) * 4 + 4;
                if params.b64.len() > max_b64 {
                    ctrl.request_close("input overflow");
                    return;
                }
                let Some(data) = b64_decode(&params.b64) else {
                    return;
                };
                if data.len() > SHELL_INPUT_MAX_BYTES {
                    ctrl.request_close("input overflow");
                    return;
                }
                if let Err(mpsc::error::TrySendError::Full(_)) = ctrl.input_tx.try_send(data) {
                    ctrl.request_close("input overflow");
                }
            }
            "shell/resize" => {
                let Ok(params) = serde_json::from_value::<ShellResizeParams>(notif.params) else {
                    return;
                };
                if let Some(ctrl) = self
                    .active_shells
                    .lock()
                    .await
                    .get(&params.shell_id)
                    .cloned()
                {
                    let _ = ctrl.resize_tx.send((params.cols, params.rows));
                }
            }
            "shell/ack" => {
                let Ok(params) = serde_json::from_value::<ShellAckParams>(notif.params) else {
                    return;
                };
                if let Some(ctrl) = self
                    .active_shells
                    .lock()
                    .await
                    .get(&params.shell_id)
                    .cloned()
                {
                    ctrl.credit.add_ack(params.bytes);
                }
            }
            "shell/detach" => {
                let Ok(params) = serde_json::from_value::<ShellDetachParams>(notif.params) else {
                    return;
                };
                if let Some(ctrl) = self
                    .active_shells
                    .lock()
                    .await
                    .get(&params.shell_id)
                    .cloned()
                {
                    let _ = ctrl.attach_tx.try_send(ShellAttachCmd::Detach);
                }
            }
            _ => {}
        }
        #[cfg(not(all(unix, feature = "shell-pty")))]
        let _ = notif;
    }

    async fn handle_shell_open(self: &Arc<Self>, req: IncomingRequest) {
        #[cfg(not(all(unix, feature = "shell-pty")))]
        {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "remote shell is disabled on this worker (start it with --allow-remote-shell)",
                )
                .await;
        }
        #[cfg(all(unix, feature = "shell-pty"))]
        {
            if !self.settings_snapshot().allow_remote_shell {
                let _ = req
                    .responder
                    .err(
                        ERR_DENIED,
                        "remote shell is disabled on this worker (start it with --allow-remote-shell)",
                    )
                    .await;
                return;
            }
            if self.draining.load(Ordering::SeqCst) {
                let _ = req
                    .responder
                    .err(ERR_WORKER_BUSY, "worker is draining")
                    .await;
                return;
            }
            let params: ShellOpenParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(err) => {
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                        .await;
                    return;
                }
            };
            if params.shell_id.trim().is_empty() || params.shell_id.len() > 128 {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, "shell_id must be 1..=128 bytes")
                    .await;
                return;
            }

            let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>(64);
            let (resize_tx, resize_rx) = watch::channel((params.cols, params.rows));
            let (close_tx, close_rx) = watch::channel(None);
            let (attach_tx, attach_rx) = mpsc::channel::<ShellAttachCmd>(16);
            let (done_tx, _done_rx) = watch::channel(false);
            let credit = Arc::new(ShellCredit::new());

            {
                let mut shells = self.active_shells.lock().await;
                if shells.contains_key(&params.shell_id) {
                    let _ = req
                        .responder
                        .err(
                            ERR_INVALID_PARAMS,
                            format!("duplicate shell_id `{}`", params.shell_id),
                        )
                        .await;
                    return;
                }
                if shells.len() >= self.cfg.max_shells {
                    let _ = req
                        .responder
                        .err(ERR_WORKER_BUSY, "worker max_shells capacity reached")
                        .await;
                    return;
                }
                shells.insert(
                    params.shell_id.clone(),
                    ShellControl {
                        input_tx,
                        resize_tx,
                        close_tx,
                        attach_tx,
                        credit: Arc::clone(&credit),
                        done_tx: done_tx.clone(),
                        started_ms: now_ms(),
                        pid: None,
                        sandbox: String::new(),
                    },
                );
            }

            let mut pty = match PtyProcess::spawn(&self.guard, params.cols, params.rows).await {
                Ok(p) => p,
                Err(err) => {
                    self.active_shells.lock().await.remove(&params.shell_id);
                    self.shells_finished.notify_waiters();
                    wlog!(self, error: "shell open failed id={}: {err:#}", params.shell_id);
                    let _ = req.responder.err(-32000, format!("{err:#}")).await;
                    return;
                }
            };

            if self.draining.load(Ordering::SeqCst) || close_rx.borrow().is_some() {
                self.active_shells.lock().await.remove(&params.shell_id);
                self.shells_finished.notify_waiters();
                let _ = pty.kill().await;
                let _ = req
                    .responder
                    .err(ERR_WORKER_BUSY, "worker is draining")
                    .await;
                return;
            }

            let pid = pty.pid();
            let sandbox = pty.sandbox;
            if let Some(ctrl) = self.active_shells.lock().await.get_mut(&params.shell_id) {
                ctrl.pid = Some(i64::from(pid));
                ctrl.sandbox = sandbox.to_string();
            }
            if req
                .responder
                .ok(json!({
                    "shell_id": params.shell_id,
                    "sandbox": sandbox,
                    "pid": pid,
                }))
                .await
                .is_err()
            {
                self.active_shells.lock().await.remove(&params.shell_id);
                self.shells_finished.notify_waiters();
                let _ = pty.kill().await;
                return;
            }

            wlog!(
                self,
                "shell open id={} pid={} sandbox={}",
                params.shell_id,
                pid,
                sandbox
            );
            let rt = Arc::clone(self);
            tokio::spawn(async move {
                run_pty_shell(
                    rt,
                    params.shell_id,
                    pty,
                    input_rx,
                    resize_rx,
                    close_rx,
                    attach_rx,
                    credit,
                    done_tx,
                )
                .await;
            });
        }
    }

    async fn handle_shell_attach(&self, req: IncomingRequest) {
        #[cfg(not(all(unix, feature = "shell-pty")))]
        {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "remote shell is disabled on this worker (start it with --allow-remote-shell)",
                )
                .await;
        }
        #[cfg(all(unix, feature = "shell-pty"))]
        {
            if !self.settings_snapshot().allow_remote_shell {
                let _ = req
                    .responder
                    .err(
                        ERR_DENIED,
                        "remote shell is disabled on this worker (start it with --allow-remote-shell)",
                    )
                    .await;
                return;
            }
            let params: ShellAttachParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(err) => {
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                        .await;
                    return;
                }
            };
            let ctrl = self
                .active_shells
                .lock()
                .await
                .get(&params.shell_id)
                .cloned();
            let Some(ctrl) = ctrl else {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, "unknown shell_id")
                    .await;
                return;
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            if ctrl
                .attach_tx
                .send(ShellAttachCmd::Attach {
                    cols: params.cols,
                    rows: params.rows,
                    reply: reply_tx,
                })
                .await
                .is_err()
            {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, "unknown shell_id")
                    .await;
                return;
            }
            match tokio::time::timeout(Duration::from_secs(5), reply_rx).await {
                Ok(Ok(replay_bytes)) => {
                    let _ = req
                        .responder
                        .ok(json!({ "replay_bytes": replay_bytes }))
                        .await;
                }
                Ok(Err(_)) => {
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, "unknown shell_id")
                        .await;
                }
                Err(_) => {
                    let _ = req.responder.err(-32000, "shell/attach timed out").await;
                }
            }
        }
    }

    async fn handle_shell_close(&self, req: IncomingRequest) {
        let params: ShellCloseParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        #[cfg(not(all(unix, feature = "shell-pty")))]
        {
            let _ = params;
            let _ = req.responder.ok(json!({ "closed": false })).await;
        }
        #[cfg(all(unix, feature = "shell-pty"))]
        {
            let ctrl = self
                .active_shells
                .lock()
                .await
                .get(&params.shell_id)
                .cloned();
            let Some(ctrl) = ctrl else {
                let _ = req.responder.ok(json!({ "closed": false })).await;
                return;
            };
            let mut done_rx = ctrl.done_tx.subscribe();
            ctrl.request_close("closed");
            let _ =
                tokio::time::timeout(Duration::from_secs(2), done_rx.wait_for(|&done| done)).await;
            let _ = req.responder.ok(json!({ "closed": true })).await;
        }
    }

    #[cfg(feature = "acp")]
    async fn handle_run_task(self: &Arc<Self>, req: IncomingRequest) {
        if self.draining.load(Ordering::SeqCst) || !self.cfg.allow_prompt {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "prompt execution is disabled or worker is draining",
                )
                .await;
            return;
        }

        let params: RunTaskParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        if params.task_id.trim().is_empty() || params.ticket.trim().is_empty() {
            let _ = req
                .responder
                .err(ERR_INVALID_PARAMS, "task_id and ticket must be non-empty")
                .await;
            return;
        }

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let task_summary = truncate_chars(&params.prompt, PROCESS_SUMMARY_MAX_CHARS);
        let task_backend = params
            .backend
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("agy")
            .to_string();
        let task_model = params.model.clone();
        let active_session_id = Arc::new(std::sync::Mutex::new(None));
        {
            let mut tasks = self.active_tasks.lock().await;
            if tasks.len() >= self.settings_snapshot().max_tasks {
                let _ = req
                    .responder
                    .err(ERR_WORKER_BUSY, "worker max_tasks capacity reached")
                    .await;
                return;
            }
            if tasks.contains_key(&params.task_id) {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("duplicate task_id `{}`", params.task_id),
                    )
                    .await;
                return;
            }
            tasks.insert(
                params.task_id.clone(),
                ActiveTaskEntry {
                    cancel_tx,
                    started_ms: now_ms(),
                    summary: task_summary,
                    backend: task_backend,
                    model: task_model,
                    session_id: Arc::clone(&active_session_id),
                },
            );
        }

        let started_at = now_ms() / 1000;
        if let Err(err) = self.running_tasks.add(RunningTaskRecord {
            id: params.task_id.clone(),
            cmd: truncate_chars(&params.prompt, PROCESS_SUMMARY_MAX_CHARS),
            pid: None,
            started_at,
            tail: String::new(),
        }) {
            wlog!(self, warn: "failed to persist running task {}: {err:#}", params.task_id);
        }

        if req.responder.ok(json!({ "accepted": true })).await.is_err() {
            self.active_tasks.lock().await.remove(&params.task_id);
            let _ = self.running_tasks.remove(&params.task_id);
            self.tasks_finished.notify_waiters();
            return;
        }
        wlog!(self, "task start id={}", params.task_id);

        let rt = Arc::clone(self);
        tokio::spawn(async move {
            run_fleet_task(rt, params, cancel_rx, active_session_id).await;
        });
    }

    async fn handle_cancel_task(&self, req: IncomingRequest) {
        let params: CancelTaskParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        if let Some(entry) = self.active_tasks.lock().await.get(&params.task_id).cloned() {
            let _ = entry.cancel_tx.send(true);
            wlog!(self, "task cancel id={}", params.task_id);
        }
        self.end_task_leases(&params.task_id).await;
        let _ = req.responder.ok(json!({})).await;
    }

    async fn cancel_all_and_drain(&self, grace: Duration) {
        self.draining.store(true, Ordering::SeqCst);
        self.drop_all_leases("disconnect_or_drain").await;
        self.tunnels.cancel_all("worker disconnect or drain");
        let mut senders: Vec<watch::Sender<bool>> = {
            let guard = self.active_tasks.lock().await;
            guard.values().map(|e| e.cancel_tx.clone()).collect()
        };
        senders.extend(
            self.active_execs
                .lock()
                .await
                .values()
                .map(|e| e.cancel_tx.clone()),
        );
        for tx in senders {
            let _ = tx.send(true);
        }
        #[cfg(all(unix, feature = "shell-pty"))]
        {
            let shells: Vec<ShellControl> = {
                let guard = self.active_shells.lock().await;
                guard.values().cloned().collect()
            };
            for ctrl in shells {
                ctrl.request_close("drain");
            }
        }
        {
            let mut uploads = self.active_uploads.lock().await;
            for (_, slot) in uploads.drain() {
                if let UploadSlot::Ready(u) = slot {
                    drop(u.file);
                    let _ = std::fs::remove_file(u.temp_path);
                }
            }
        }

        let deadline = tokio::time::Instant::now() + grace;
        loop {
            let tasks_empty = self.active_tasks.lock().await.is_empty();
            #[cfg(all(unix, feature = "shell-pty"))]
            let shells_empty = self.active_shells.lock().await.is_empty();
            #[cfg(not(all(unix, feature = "shell-pty")))]
            let shells_empty = true;
            if tasks_empty && shells_empty && self.tunnels.is_empty() {
                break;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            if tasks_empty && shells_empty {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
            #[cfg(all(unix, feature = "shell-pty"))]
            {
                let _ = tokio::time::timeout(deadline - now, async {
                    if !tasks_empty {
                        self.tasks_finished.notified().await;
                    } else {
                        self.shells_finished.notified().await;
                    }
                })
                .await;
            }
            #[cfg(not(all(unix, feature = "shell-pty")))]
            {
                let _ = tokio::time::timeout(deadline - now, self.tasks_finished.notified()).await;
            }
        }
    }
}

#[cfg(all(unix, feature = "shell-pty"))]
async fn wait_for_credit(credit: &ShellCredit, acked_rx: &mut watch::Receiver<u64>) {
    loop {
        let _ = acked_rx.borrow_and_update();
        if credit.has_credit() {
            return;
        }
        if acked_rx.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(all(unix, feature = "shell-pty"))]
async fn sleep_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

#[cfg(all(unix, feature = "shell-pty"))]
fn push_replay_ring(ring: &mut VecDeque<u8>, data: &[u8]) {
    if data.len() >= SHELL_REPLAY_MAX_BYTES {
        ring.clear();
        ring.extend(&data[data.len() - SHELL_REPLAY_MAX_BYTES..]);
        return;
    }
    let overflow = (ring.len() + data.len()).saturating_sub(SHELL_REPLAY_MAX_BYTES);
    if overflow > 0 {
        ring.drain(..overflow);
    }
    ring.extend(data);
}

#[cfg(all(unix, feature = "shell-pty"))]
#[allow(clippy::too_many_arguments)]
async fn run_pty_shell(
    rt: Arc<WorkerRuntime>,
    shell_id: String,
    mut pty: PtyProcess,
    mut input_rx: mpsc::Receiver<Vec<u8>>,
    mut resize_rx: watch::Receiver<(u16, u16)>,
    mut close_rx: watch::Receiver<Option<&'static str>>,
    mut attach_rx: mpsc::Receiver<ShellAttachCmd>,
    credit: Arc<ShellCredit>,
    done_tx: watch::Sender<bool>,
) {
    let started = Instant::now();
    let pid = pty.pid();
    let mut acked_rx = credit.acked_tx.subscribe();
    let mut read_buf = [0u8; EXEC_CHUNK_BYTES];
    let mut ring: VecDeque<u8> = VecDeque::new();
    let mut attached = true;
    let mut idle_deadline = (rt.cfg.shell_idle_secs > 0)
        .then(|| tokio::time::Instant::now() + Duration::from_secs(rt.cfg.shell_idle_secs));
    let max_deadline = (rt.cfg.shell_max_secs > 0)
        .then(|| tokio::time::Instant::now() + Duration::from_secs(rt.cfg.shell_max_secs));
    let _ = resize_rx.borrow_and_update();

    let (reason, natural_exit) = if let Some(reason) = *close_rx.borrow_and_update() {
        (reason.to_string(), false)
    } else {
        loop {
            tokio::select! {
                read_res = async {
                    if attached {
                        wait_for_credit(&credit, &mut acked_rx).await;
                    }
                    pty.read(&mut read_buf).await
                } => {
                    match read_res {
                        Ok(0) => break ("exited".to_string(), true),
                        Ok(n) => {
                            push_replay_ring(&mut ring, &read_buf[..n]);
                            if attached {
                                credit.add_sent(n as u64);
                                let payload = json!({
                                    "shell_id": shell_id,
                                    "b64": b64_encode(&read_buf[..n]),
                                });
                                if rt.rpc.notify("shell/output", payload).await.is_err() {
                                    break ("error: rpc closed".to_string(), false);
                                }
                            }
                        }
                        Err(err) => break (format!("error: {err}"), false),
                    }
                }
                maybe_cmd = attach_rx.recv() => {
                    match maybe_cmd {
                        Some(ShellAttachCmd::Detach) => {
                            attached = false;
                        }
                        Some(ShellAttachCmd::Attach { cols, rows, reply }) => {
                            credit.reset();
                            let _ = pty.resize(cols, rows);
                            attached = true;
                            let replay: Vec<u8> = ring.iter().copied().collect();
                            let len = replay.len();
                            let mut send_err = false;
                            for chunk in replay.chunks(EXEC_CHUNK_BYTES) {
                                credit.add_sent(chunk.len() as u64);
                                let payload = json!({
                                    "shell_id": shell_id,
                                    "b64": b64_encode(chunk),
                                });
                                if rt.rpc.notify("shell/output", payload).await.is_err() {
                                    send_err = true;
                                    break;
                                }
                            }
                            if send_err {
                                break ("error: rpc closed".to_string(), false);
                            }
                            let _ = reply.send(len);
                        }
                        None => break ("closed".to_string(), false),
                    }
                }
                maybe_input = input_rx.recv() => {
                    let Some(data) = maybe_input else {
                        break ("closed".to_string(), false);
                    };
                    if rt.cfg.shell_idle_secs > 0 {
                        idle_deadline = Some(
                            tokio::time::Instant::now()
                                + Duration::from_secs(rt.cfg.shell_idle_secs),
                        );
                    }
                    if !data.is_empty()
                        && let Err(err) = pty.write_all(&data).await
                    {
                        if err.raw_os_error() == Some(libc::EIO)
                            || err.kind() == std::io::ErrorKind::BrokenPipe
                        {
                            break ("exited".to_string(), true);
                        }
                        break (format!("error: {err}"), false);
                    }
                }
                res = resize_rx.changed() => {
                    if res.is_ok() {
                        let (cols, rows) = *resize_rx.borrow_and_update();
                        let _ = pty.resize(cols, rows);
                    }
                }
                res = close_rx.changed() => {
                    if res.is_err() {
                        break ("closed".to_string(), false);
                    }
                    if let Some(reason) = *close_rx.borrow_and_update() {
                        break (reason.to_string(), false);
                    }
                }
                _ = sleep_opt(idle_deadline) => {
                    break ("idle timeout".to_string(), false);
                }
                _ = sleep_opt(max_deadline) => {
                    break ("max duration".to_string(), false);
                }
            }
        }
    };

    let code = if natural_exit {
        pty.wait().await
    } else {
        pty.kill().await
    };
    rt.active_shells.lock().await.remove(&shell_id);
    rt.shells_finished.notify_waiters();
    wlog!(
        rt,
        "shell close id={} pid={} reason={} duration_ms={}",
        shell_id,
        pid,
        reason,
        started.elapsed().as_millis()
    );
    let _ = rt
        .rpc
        .notify(
            "shell/exit",
            json!({
                "shell_id": shell_id,
                "code": code,
                "reason": reason,
            }),
        )
        .await;
    let _ = done_tx.send(true);
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(feature = "acp")]
#[derive(Debug, Clone)]
struct RunningSessionInfo {
    task_id: String,
    session_id: String,
    started_ms: u64,
    summary: String,
    backend: String,
    model: Option<String>,
}

#[cfg(feature = "acp")]
#[derive(Debug, Clone, Default, serde::Deserialize)]
struct SessionsListParams {
    #[serde(default)]
    limit: Option<usize>,
}

#[cfg(feature = "acp")]
#[derive(Debug, Clone, serde::Deserialize)]
struct SessionHistoryParams {
    session_id: String,
    #[serde(default)]
    max_bytes: Option<usize>,
}

#[cfg(feature = "acp")]
fn sanitize_session_text(s: &str, max_chars: usize) -> String {
    truncate_chars(&redact_secrets(s), max_chars)
}

#[cfg(feature = "acp")]
fn session_in_worker_cwd(
    store: &HistoryStore,
    cwd: &Path,
    session_id: &str,
) -> anyhow::Result<bool> {
    let sessions = store.list_sessions(Some(cwd), usize::MAX)?;
    Ok(sessions.iter().any(|s| s.session_id == session_id))
}

#[cfg(feature = "acp")]
fn file_meta_matches_cwd(path: &Path, cwd: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let canonical_filter = std::fs::canonicalize(cwd).ok();
    let reader = StdBufReader::new(file.take(64 * 1024));
    for line in reader.lines().take(16) {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(HistoryEntry::Meta {
            cwd: stored_cwd, ..
        }) = serde_json::from_str::<HistoryEntry>(trimmed)
        {
            return cwd_matches(&stored_cwd, cwd, canonical_filter.as_deref());
        }
    }
    false
}

#[cfg(feature = "acp")]
fn list_worker_sessions(
    store: &HistoryStore,
    cwd: &Path,
    running: &[RunningSessionInfo],
    limit: usize,
) -> anyhow::Result<Value> {
    let limit = limit.clamp(1, SESSIONS_LIST_MAX);
    let mut active_by_sid: HashMap<&str, &RunningSessionInfo> = HashMap::new();
    for r in running {
        active_by_sid.entry(r.session_id.as_str()).or_insert(r);
    }

    let mut seen_sids: HashSet<String> = HashSet::new();
    let mut items: Vec<(u64, Value)> = Vec::new();
    for s in store.list_sessions(Some(cwd), usize::MAX)? {
        let active_task_id = active_by_sid
            .get(s.session_id.as_str())
            .map(|r| r.task_id.clone());
        let preview = sanitize_session_text(&s.preview, 200);
        let updated_at_secs = s.updated_at_secs;
        seen_sids.insert(s.session_id.clone());
        items.push((
            updated_at_secs,
            json!({
                "session_id": s.session_id,
                "backend": s.backend,
                "agent_name": s.agent_name,
                "model": s.model,
                "updated_at_secs": updated_at_secs,
                "turn_count": s.turn_count,
                "preview": preview,
                "active_task_id": active_task_id,
            }),
        ));
    }

    for r in running {
        if seen_sids.contains(&r.session_id) {
            continue;
        }
        let updated_at_secs = r.started_ms / 1000;
        let preview = sanitize_session_text(&r.summary, 200);
        items.push((
            updated_at_secs,
            json!({
                "session_id": r.session_id,
                "backend": r.backend,
                "agent_name": r.backend,
                "model": r.model,
                "updated_at_secs": updated_at_secs,
                "turn_count": 0usize,
                "preview": preview,
                "active_task_id": r.task_id,
            }),
        ));
    }

    items.sort_by(|(a_ts, a_val), (b_ts, b_val)| {
        b_ts.cmp(a_ts).then_with(|| {
            a_val["session_id"]
                .as_str()
                .cmp(&b_val["session_id"].as_str())
        })
    });
    items.truncate(limit);
    let sessions: Vec<Value> = items.into_iter().map(|(_, v)| v).collect();
    Ok(json!({ "sessions": sessions }))
}

#[cfg(feature = "acp")]
fn get_worker_session_history(
    store: &HistoryStore,
    cwd: &Path,
    session_id: &str,
    max_bytes: usize,
) -> std::result::Result<Value, (i64, String)> {
    validate_session_id(session_id)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid session_id: {e}")))?;
    let budget = max_bytes.min(SESSION_HISTORY_MAX_BYTES);

    let path = store.session_path(session_id);
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() > SESSION_HISTORY_FILE_MAX_BYTES
    {
        if file_meta_matches_cwd(&path, cwd) {
            return Err((ERR_INVALID_PARAMS, "history too large".to_string()));
        }
        return Err((
            ERR_DENIED,
            "session not in this worker's workspace".to_string(),
        ));
    }

    let in_cwd = session_in_worker_cwd(store, cwd, session_id).map_err(|e| {
        (
            ERR_INVALID_PARAMS,
            format!("failed to list sessions: {e:#}"),
        )
    })?;
    if !in_cwd {
        return Err((
            ERR_DENIED,
            "session not in this worker's workspace".to_string(),
        ));
    }

    let entries = store
        .load_entries(session_id)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to load history: {e:#}")))?;

    let sanitized: Vec<Value> = entries
        .into_iter()
        .map(|entry| match entry {
            HistoryEntry::Meta {
                backend,
                agent_name,
                model,
                created_at_secs,
                ..
            } => json!({
                "kind": "meta",
                "backend": sanitize_session_text(&backend, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "agent_name": sanitize_session_text(&agent_name, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "model": model
                    .as_deref()
                    .map(|m| sanitize_session_text(m, SESSION_HISTORY_ENTRY_MAX_CHARS)),
                "created_at_secs": created_at_secs,
            }),
            HistoryEntry::Turn {
                role,
                text,
                ts_secs,
                ..
            } => json!({
                "kind": "turn",
                "role": sanitize_session_text(&role, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "text": sanitize_session_text(&text, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "ts_secs": ts_secs,
            }),
            HistoryEntry::Tool {
                name,
                summary,
                is_error,
                ts_secs,
            } => json!({
                "kind": "tool",
                "name": sanitize_session_text(&name, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "summary": sanitize_session_text(&summary, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "is_error": is_error,
                "ts_secs": ts_secs,
            }),
            HistoryEntry::Subagent {
                session_id,
                backend,
                model,
                task_summary,
                status,
                ts_secs,
                ..
            } => json!({
                "kind": "subagent",
                "session_id": sanitize_session_text(&session_id, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "backend": sanitize_session_text(&backend, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "model": model
                    .as_deref()
                    .map(|m| sanitize_session_text(m, SESSION_HISTORY_ENTRY_MAX_CHARS)),
                "task_summary": sanitize_session_text(&task_summary, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "status": sanitize_session_text(&status, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "ts_secs": ts_secs,
            }),
        })
        .collect();

    let total_entries = sanitized.len();
    let mut kept_rev = Vec::new();
    let mut used_bytes = 2usize; // JSON array `[]`
    for item in sanitized.into_iter().rev() {
        let item_bytes = serde_json::to_vec(&item).map(|b| b.len()).unwrap_or(0);
        let sep = if kept_rev.is_empty() { 0 } else { 1 };
        if used_bytes + sep + item_bytes > budget {
            break;
        }
        used_bytes += sep + item_bytes;
        kept_rev.push(item);
    }
    kept_rev.reverse();
    let truncated = kept_rev.len() < total_entries;

    Ok(json!({
        "session_id": session_id,
        "entries": kept_rev,
        "truncated": truncated,
        "total_entries": total_entries,
    }))
}

#[cfg(feature = "acp")]
async fn run_fleet_task(
    rt: Arc<WorkerRuntime>,
    params: RunTaskParams,
    cancel_rx: watch::Receiver<bool>,
    active_session_id: Arc<std::sync::Mutex<Option<String>>>,
) {
    let started = Instant::now();
    let task_id = params.task_id.clone();
    let mut usage = None;
    let (stop_reason, error) =
        execute_fleet_task(&rt, params, cancel_rx, active_session_id, &mut usage).await;
    let duration_ms = started.elapsed().as_millis() as u64;
    if let Some(ref err) = error {
        wlog!(
            rt,
            warn: "task end id={} stop_reason={} error={} duration_ms={}",
            task_id,
            stop_reason.as_deref().unwrap_or("-"),
            err,
            duration_ms
        );
    } else {
        wlog!(
            rt,
            "task end id={} stop_reason={} duration_ms={}",
            task_id,
            stop_reason.as_deref().unwrap_or("-"),
            duration_ms
        );
    }

    let _ = rt
        .rpc
        .notify(
            "fleet/task_done",
            json!({
                "task_id": task_id,
                "stop_reason": stop_reason,
                "error": error,
                "duration_ms": duration_ms,
                "usage": usage,
            }),
        )
        .await;

    rt.active_tasks.lock().await.remove(&task_id);
    if let Err(err) = rt.running_tasks.remove(&task_id) {
        wlog!(rt, warn: "failed to clear running task {task_id}: {err:#}");
    }
    rt.end_task_leases(&task_id).await;
    rt.tasks_finished.notify_waiters();
}

#[cfg(feature = "acp")]
async fn execute_fleet_task(
    rt: &WorkerRuntime,
    params: RunTaskParams,
    mut cancel_rx: watch::Receiver<bool>,
    active_session_id: Arc<std::sync::Mutex<Option<String>>>,
    usage_out: &mut Option<Value>,
) -> (Option<String>, Option<String>) {
    if *cancel_rx.borrow() {
        return (
            Some("cancelled".to_string()),
            Some("task cancelled".to_string()),
        );
    }

    let resume_session = if let Some(ref sid) = params.resume_session {
        if let Err(err) = validate_session_id(sid) {
            return (None, Some(format!("invalid resume_session id: {err}")));
        }
        if !rt.cfg.persist_history {
            return (
                None,
                Some(
                    "session resume requires --history (persist_history) on the worker".to_string(),
                ),
            );
        }
        let cwd = rt.guard.root().to_path_buf();
        let sid_owned = sid.clone();
        let check = tokio::task::spawn_blocking(move || {
            let store = HistoryStore::default_store();
            session_in_worker_cwd(&store, &cwd, &sid_owned)
        })
        .await;
        match check {
            Ok(Ok(true)) => Some(sid.clone()),
            Ok(Ok(false)) => {
                return (
                    None,
                    Some(format!(
                        "session `{sid}` not found in this worker's workspace"
                    )),
                );
            }
            Ok(Err(err)) => {
                return (
                    None,
                    Some(format!("failed to check session history: {err:#}")),
                );
            }
            Err(err) => return (None, Some(format!("session check task failed: {err}"))),
        }
    } else {
        None
    };

    let backend = match params
        .backend
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => match parse_backend_name(name) {
            Ok(b) => b,
            Err(err) => return (None, Some(format!("{err:#}"))),
        },
        None => BackendPreset::Agy,
    };

    let permission = rt.permission_mode().await;
    let hcfg = HarnessConfig {
        backend,
        custom_cmd: None,
        cwd: rt.guard.root().to_path_buf(),
        permission,
        allow_agent_tools: false,
        allowed_tools: Some(advertised_tools(&rt.cfg)),
        allow_outside_workspace: rt.cfg.allow_outside_workspace,
        show_thoughts: params.show_thoughts,
        disable_mcp: false,
        model: params.model.clone(),
        reasoning: params.reasoning.clone(),
        resume_session,
        persist_history: rt.cfg.persist_history,
    };

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let pump_rpc = rt.rpc.clone();
    let pump_task_id = params.task_id.clone();
    let pump_log = rt.log.clone();
    let approval_timeout_secs = rt
        .cfg
        .approval_timeout_secs
        .clamp(APPROVAL_MIN_TIMEOUT_SECS, APPROVAL_MAX_TIMEOUT_SECS);
    let show_thoughts = params.show_thoughts;
    let pump_task = tokio::spawn(async move {
        let mut seq: u64 = 0;
        while let Some(ev) = ev_rx.recv().await {
            if matches!(ev, HarnessEvent::ThoughtChunk(_)) && !show_thoughts {
                continue;
            }
            match ev {
                HarnessEvent::PermissionPrompt(pending) => {
                    let rpc = pump_rpc.clone();
                    let task_id = pump_task_id.clone();
                    let log = pump_log.clone();
                    tokio::spawn(async move {
                        handle_remote_permission_prompt(
                            rpc,
                            log,
                            task_id,
                            pending,
                            approval_timeout_secs,
                        )
                        .await;
                    });
                }
                other => {
                    if let Some(ev_json) = crate::acp::callbacks::event_to_json(&other) {
                        seq += 1;
                        let _ = pump_rpc
                            .notify(
                                "fleet/event",
                                json!({
                                    "task_id": pump_task_id,
                                    "seq": seq,
                                    "event": ev_json,
                                }),
                            )
                            .await;
                    }
                }
            }
        }
    });

    let advisor = params.advisor.clone().filter(|a| a.enabled);
    let target = RemoteSubagentTarget {
        server_addr: rt.cfg.server.clone(),
        token: None,
        fleet: Some(FleetTicket {
            task_id: params.task_id.clone(),
            ticket: params.ticket.clone(),
        }),
        tls: rt.cfg.tls.clone(),
        advisor: advisor.clone(),
    };

    let interactive = permission == PermissionMode::Ask;
    let connect_fut = AcpSession::connect_remote_target(
        &target,
        Some(backend),
        &hcfg,
        rt.guard.clone(),
        ev_tx,
        interactive,
        0,
    );
    tokio::pin!(connect_fut);
    let mut session = tokio::select! {
        res = &mut connect_fut => match res {
            Ok(s) => s,
            Err(err) => {
                let _ = tokio::time::timeout(Duration::from_millis(200), pump_task).await;
                return (None, Some(format!("{err:#}")));
            }
        },
        _ = wait_cancelled(&mut cancel_rx) => {
            let _ = tokio::time::timeout(Duration::from_millis(200), pump_task).await;
            return (Some("cancelled".to_string()), Some("task cancelled".to_string()));
        }
    };
    if let Ok(mut guard) = active_session_id.lock() {
        *guard = Some(session.session_id().to_string());
    }

    let effective_prompt = if let Some(ref pol) = advisor {
        format!(
            "[Advisor enabled] You may consult a senior advisor model (up to {} calls, read-only) via `subagent(action=\"advise\", prompt=\"...\")` ONLY when genuinely stuck on a hard decision or blocker. Otherwise solve directly.\n\n{}",
            pol.effective_max_calls(),
            params.prompt
        )
    } else {
        params.prompt.clone()
    };

    let timeout_secs = params
        .timeout_secs
        .unwrap_or(rt.cfg.max_task_secs)
        .min(rt.cfg.max_task_secs);
    let timeout_dur = Duration::from_secs(timeout_secs);
    let result = {
        let prompt_fut = session.prompt(&effective_prompt);
        tokio::pin!(prompt_fut);
        let sleep_fut = tokio::time::sleep(timeout_dur);
        tokio::pin!(sleep_fut);

        tokio::select! {
            res = &mut prompt_fut => match res {
                Ok(sr) => (Some(sr), None),
                Err(err) => (None, Some(format!("{err:#}"))),
            },
            _ = &mut sleep_fut => {
                let _ = session.cancel().await;
                let _ = tokio::time::timeout(Duration::from_secs(5), &mut prompt_fut).await;
                (
                    Some("timeout".to_string()),
                    Some(format!("task timed out after {timeout_secs}s")),
                )
            }
            _ = wait_cancelled(&mut cancel_rx) => {
                let _ = session.cancel().await;
                let _ = tokio::time::timeout(Duration::from_secs(5), &mut prompt_fut).await;
                (Some("cancelled".to_string()), Some("task cancelled".to_string()))
            }
        }
    };

    tokio::time::sleep(Duration::from_millis(25)).await;
    let total = session.usage_stats().total;
    *usage_out = Some(json!({
        "input": total.input,
        "output": total.output,
        "cache_read": total.cached_read,
    }));
    session.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_millis(250), pump_task).await;
    result
}

/// Maps a server `allow`/`deny` decision to a worker-local `PermissionDecision`.
///
/// Always selects from the worker's own `options` (never trusting server-supplied option IDs)
/// and never produces `AllowAlways` for remote approvals.
#[cfg(feature = "acp")]
fn select_remote_permission_decision(
    allow: bool,
    options: &[PermissionOption],
) -> PermissionDecision {
    if !allow {
        return PermissionDecision::Reject;
    }
    if let Some(opt) = options.iter().find(|o| o.kind == "allow_once").or_else(|| {
        options
            .iter()
            .find(|o| o.kind.starts_with("allow") && o.kind != "allow_always")
    }) {
        PermissionDecision::SelectOption(opt.option_id.clone())
    } else {
        PermissionDecision::Reject
    }
}

#[cfg(feature = "acp")]
async fn handle_remote_permission_prompt(
    rpc: RpcClient,
    log: WorkerLog,
    task_id: String,
    pending: PendingPermission,
    timeout_secs: u64,
) {
    let title = truncate_chars(&pending.title, APPROVAL_TITLE_MAX_CHARS);
    let summary = truncate_chars(&pending.summary, APPROVAL_SUMMARY_MAX_CHARS);
    let req_params = PermissionRequestParams {
        task_id: task_id.clone(),
        title: title.clone(),
        kind: pending.kind.clone(),
        summary,
        timeout_secs: Some(timeout_secs),
    };
    let allow = match serde_json::to_value(&req_params) {
        Ok(payload) => {
            let rpc_timeout = Duration::from_secs(timeout_secs.saturating_add(15));
            let res = tokio::time::timeout(
                rpc_timeout,
                rpc.request("fleet/permission_request", payload),
            )
            .await;
            matches!(
                res,
                Ok(Ok(ref val)) if val.get("decision").and_then(Value::as_str) == Some("allow")
            )
        }
        Err(_) => false,
    };
    let decision = select_remote_permission_decision(allow, &pending.options);
    let decision_label = match &decision {
        PermissionDecision::SelectOption(_) => "allow",
        PermissionDecision::AllowAlways(_) | PermissionDecision::Reject => "deny",
    };
    wlog!(
        log,
        "permission_request task={} title={} decision={}",
        task_id,
        title,
        decision_label
    );
    let _ = pending.reply.send(decision);
}

fn format_guard_path(guard: &WorkspaceGuard, abs: &Path) -> String {
    match abs.strip_prefix(guard.root()) {
        Ok(rel) if rel.as_os_str().is_empty() => String::new(),
        Ok(rel) => rel
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => abs.to_string_lossy().into_owned(),
    }
}

fn mtime_secs_from_meta(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn files_list_blocking(guard: &WorkspaceGuard, raw_path: &str) -> Result<Value, (i64, String)> {
    let raw = if raw_path.trim().is_empty() {
        "."
    } else {
        raw_path
    };
    let dir_path = guard
        .resolve_existing(raw)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("{e:#}")))?;
    let dir_meta = std::fs::symlink_metadata(&dir_path)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to stat directory: {e}")))?;
    if !dir_meta.is_dir() {
        return Err((ERR_INVALID_PARAMS, format!("not a directory: {raw}")));
    }
    let rd = std::fs::read_dir(&dir_path)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to read directory: {e}")))?;

    #[derive(serde::Serialize)]
    struct Entry {
        name: String,
        kind: &'static str,
        size: u64,
        mtime_secs: u64,
    }

    let mut entries = Vec::new();
    for item in rd {
        let Ok(item) = item else {
            continue;
        };
        let name = item.file_name().to_string_lossy().into_owned();
        let Ok(meta) = std::fs::symlink_metadata(item.path()) else {
            continue;
        };
        let ft = meta.file_type();
        let kind = if ft.is_symlink() {
            "symlink"
        } else if ft.is_dir() {
            "dir"
        } else if ft.is_file() {
            "file"
        } else {
            "other"
        };
        let size = if ft.is_file() { meta.len() } else { 0 };
        entries.push(Entry {
            name,
            kind,
            size,
            mtime_secs: mtime_secs_from_meta(&meta),
        });
    }
    entries.sort_by(|a, b| {
        (a.kind != "dir")
            .cmp(&(b.kind != "dir"))
            .then_with(|| a.name.cmp(&b.name))
    });
    let truncated = entries.len() > FILE_LIST_MAX_ENTRIES;
    if truncated {
        entries.truncate(FILE_LIST_MAX_ENTRIES);
    }
    Ok(json!({
        "path": format_guard_path(guard, &dir_path),
        "entries": entries,
        "truncated": truncated,
    }))
}

#[allow(clippy::type_complexity)]
fn files_stat_blocking(
    guard: &WorkspaceGuard,
    raw_path: &str,
) -> Result<(Value, Option<(String, u64)>), (i64, String)> {
    let resolved = guard
        .resolve_existing(raw_path)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("{e:#}")))?;
    let meta = std::fs::metadata(&resolved)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to stat path: {e}")))?;
    let rel_path = format_guard_path(guard, &resolved);
    if meta.is_dir() {
        return Ok((json!({ "path": rel_path, "kind": "dir" }), None));
    }
    if !meta.is_file() {
        return Err((ERR_INVALID_PARAMS, "not a regular file".to_string()));
    }
    let size = meta.len();
    if size > FILE_DOWNLOAD_MAX_BYTES {
        return Err((ERR_INVALID_PARAMS, "file too large".to_string()));
    }
    let mtime_secs = mtime_secs_from_meta(&meta);

    let mut file = std::fs::File::open(&resolved)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to open file: {e}")))?;
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 64 * 1024];
    let mut hashed_bytes: u64 = 0;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hashed_bytes = hashed_bytes.saturating_add(n as u64);
                if hashed_bytes > FILE_DOWNLOAD_MAX_BYTES {
                    return Err((ERR_INVALID_PARAMS, "file too large".to_string()));
                }
                hasher.update(&buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err((ERR_INVALID_PARAMS, format!("failed to read file: {e}"))),
        }
    }
    let sha256 = digest_hex(&hasher.finish());
    Ok((
        json!({
            "path": rel_path,
            "kind": "file",
            "size": hashed_bytes,
            "mtime_secs": mtime_secs,
            "sha256": sha256,
        }),
        Some((rel_path, hashed_bytes)),
    ))
}

fn files_read_blocking(
    guard: &WorkspaceGuard,
    raw_path: &str,
    offset: u64,
    len: usize,
) -> Result<Value, (i64, String)> {
    let len = len.clamp(1, FILE_CHUNK_BYTES);
    let resolved = guard
        .resolve_existing(raw_path)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("{e:#}")))?;
    let meta = std::fs::metadata(&resolved)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to stat file: {e}")))?;
    if !meta.is_file() {
        return Err((ERR_INVALID_PARAMS, "not a regular file".to_string()));
    }
    let size = meta.len();
    if size > FILE_DOWNLOAD_MAX_BYTES {
        return Err((ERR_INVALID_PARAMS, "file too large".to_string()));
    }
    let mut buf = Vec::new();
    if offset < size {
        let mut file = std::fs::File::open(&resolved)
            .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to open file: {e}")))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to seek file: {e}")))?;
        buf.resize(len, 0);
        let mut filled = 0;
        while filled < len {
            match file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err((ERR_INVALID_PARAMS, format!("failed to read file: {e}"))),
            }
        }
        buf.truncate(filled);
    }
    let eof = offset.saturating_add(buf.len() as u64) >= size;
    Ok(json!({
        "b64": b64_encode(&buf),
        "offset": offset,
        "len": buf.len(),
        "eof": eof,
        "size": size,
    }))
}

enum WriteOutcome {
    Continue(Box<ActiveUpload>),
    Finished {
        path: String,
        size: u64,
        sha256: String,
    },
}

fn files_write_blocking(
    guard: &WorkspaceGuard,
    existing: Option<Box<ActiveUpload>>,
    params: FileWriteParams,
) -> Result<WriteOutcome, (i64, String)> {
    let mut temp_to_delete: Option<PathBuf> = existing.as_ref().map(|u| u.temp_path.clone());
    let mut existing_holder = existing;
    let res = files_write_inner(guard, &mut existing_holder, &mut temp_to_delete, params);
    if res.is_err() {
        drop(existing_holder);
        if let Some(tmp) = temp_to_delete {
            let _ = std::fs::remove_file(tmp);
        }
    }
    res
}

fn file_permission_mode(metadata: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

fn files_write_inner(
    guard: &WorkspaceGuard,
    existing_holder: &mut Option<Box<ActiveUpload>>,
    temp_to_delete: &mut Option<PathBuf>,
    params: FileWriteParams,
) -> Result<WriteOutcome, (i64, String)> {
    let chunk = b64_decode(&params.b64)
        .ok_or_else(|| (ERR_INVALID_PARAMS, "invalid base64 payload".to_string()))?;
    if chunk.len() > FILE_CHUNK_BYTES {
        return Err((
            ERR_INVALID_PARAMS,
            format!("chunk exceeds maximum size of {FILE_CHUNK_BYTES} bytes"),
        ));
    }
    if let Some(ts) = params.total_size
        && ts > FILE_UPLOAD_MAX_BYTES
    {
        return Err((
            ERR_INVALID_PARAMS,
            format!("file exceeds maximum upload size of {FILE_UPLOAD_MAX_BYTES} bytes"),
        ));
    }
    if params.path.ends_with('/') || params.path.ends_with('\\') {
        return Err((ERR_INVALID_PARAMS, "target is a directory".to_string()));
    }

    let raw_path = if Path::new(&params.path).is_absolute() {
        PathBuf::from(&params.path)
    } else {
        guard.root().join(&params.path)
    };
    if let Ok(m) = std::fs::symlink_metadata(&raw_path) {
        if m.file_type().is_symlink() {
            return Err((ERR_INVALID_PARAMS, "target is a symlink".to_string()));
        }
        if m.is_dir() {
            return Err((ERR_INVALID_PARAMS, "target is a directory".to_string()));
        }
    }

    let target = guard
        .resolve_for_write(&params.path)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("{e:#}")))?;
    let Some(parent) = target.parent() else {
        return Err((
            ERR_INVALID_PARAMS,
            "target has no parent directory".to_string(),
        ));
    };
    let Some(file_name) = target.file_name().and_then(|n| n.to_str()) else {
        return Err((ERR_INVALID_PARAMS, "invalid target file name".to_string()));
    };
    match std::fs::symlink_metadata(parent) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            return Err((
                ERR_INVALID_PARAMS,
                "parent path is not a directory".to_string(),
            ));
        }
        Err(_) if params.mkdir => {
            std::fs::create_dir_all(parent).map_err(|e| {
                (
                    ERR_INVALID_PARAMS,
                    format!("failed to create parent directories: {e}"),
                )
            })?;
        }
        Err(_) => {
            return Err((
                ERR_INVALID_PARAMS,
                "parent directory does not exist".to_string(),
            ));
        }
    }

    let effective_overwrite = existing_holder
        .as_ref()
        .map_or(params.overwrite, |u| u.overwrite);
    let existing_mode = match std::fs::symlink_metadata(&target) {
        Ok(m) => {
            if m.file_type().is_symlink() {
                return Err((ERR_INVALID_PARAMS, "target is a symlink".to_string()));
            }
            if m.is_dir() {
                return Err((ERR_INVALID_PARAMS, "target is a directory".to_string()));
            }
            if !m.is_file() {
                return Err((
                    ERR_INVALID_PARAMS,
                    "target is not a regular file".to_string(),
                ));
            }
            if !effective_overwrite {
                return Err((
                    ERR_TARGET_EXISTS,
                    "target exists (use --overwrite to replace)".to_string(),
                ));
            }
            file_permission_mode(&m)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err((ERR_INVALID_PARAMS, format!("failed to inspect target: {e}")));
        }
    };

    let mut upload = match existing_holder.take() {
        Some(u) => {
            if u.target != target {
                *existing_holder = Some(u);
                return Err((
                    ERR_INVALID_PARAMS,
                    "upload path does not match initial chunk".to_string(),
                ));
            }
            if params.offset != u.next_offset {
                *existing_holder = Some(u);
                return Err((ERR_INVALID_PARAMS, "unexpected offset".to_string()));
            }
            u
        }
        None => {
            if params.offset != 0 {
                return Err((ERR_INVALID_PARAMS, "unexpected offset".to_string()));
            }
            let temp_name = format!(".{file_name}.mh-upload-{}", params.upload_id);
            let temp_path = parent.join(temp_name);
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let file = opts.open(&temp_path).map_err(|e| {
                (
                    ERR_INVALID_PARAMS,
                    format!("failed to create upload temp file: {e}"),
                )
            })?;
            *temp_to_delete = Some(temp_path.clone());
            Box::new(ActiveUpload {
                target: target.clone(),
                temp_path,
                file,
                next_offset: 0,
                bytes: 0,
                hasher: ring::digest::Context::new(&ring::digest::SHA256),
                overwrite: params.overwrite,
                mode: params
                    .mode
                    .map(|mode| mode & 0o7777)
                    .or(existing_mode)
                    .unwrap_or(0o600),
                last_activity: Instant::now(),
            })
        }
    };

    let Some(new_bytes) = upload.bytes.checked_add(chunk.len() as u64) else {
        *existing_holder = Some(upload);
        return Err((
            ERR_INVALID_PARAMS,
            "file exceeds maximum upload size".to_string(),
        ));
    };
    if new_bytes > FILE_UPLOAD_MAX_BYTES {
        *existing_holder = Some(upload);
        return Err((
            ERR_INVALID_PARAMS,
            format!("file exceeds maximum upload size of {FILE_UPLOAD_MAX_BYTES} bytes"),
        ));
    }

    if let Err(e) = upload.file.write_all(&chunk) {
        *existing_holder = Some(upload);
        return Err((
            ERR_INVALID_PARAMS,
            format!("failed to write upload chunk: {e}"),
        ));
    }
    upload.hasher.update(&chunk);
    upload.bytes = new_bytes;
    upload.next_offset = new_bytes;
    upload.last_activity = Instant::now();

    if !params.final_chunk {
        return Ok(WriteOutcome::Continue(upload));
    }

    if let Some(ts) = params.total_size
        && ts != upload.bytes
    {
        *existing_holder = Some(upload);
        return Err((ERR_INVALID_PARAMS, "size mismatch".to_string()));
    }

    let Some(ref expected_sha) = params.sha256 else {
        *existing_holder = Some(upload);
        return Err((ERR_INVALID_PARAMS, "checksum mismatch".to_string()));
    };
    let total_bytes = upload.bytes;
    let overwrite = upload.overwrite;
    let mode = upload.mode;
    let temp_path = upload.temp_path.clone();
    let actual_sha = digest_hex(&upload.hasher.finish());
    if expected_sha != &actual_sha {
        drop(upload.file);
        return Err((ERR_INVALID_PARAMS, "checksum mismatch".to_string()));
    }

    if let Err(e) = upload.file.sync_all() {
        drop(upload.file);
        return Err((
            ERR_INVALID_PARAMS,
            format!("failed to sync upload file: {e}"),
        ));
    }
    drop(upload.file);

    match std::fs::symlink_metadata(&target) {
        Ok(m) => {
            if !overwrite {
                return Err((
                    ERR_TARGET_EXISTS,
                    "target exists (use --overwrite to replace)".to_string(),
                ));
            }
            if m.file_type().is_symlink() {
                return Err((ERR_INVALID_PARAMS, "target is a symlink".to_string()));
            }
            if m.is_dir() {
                return Err((ERR_INVALID_PARAMS, "target is a directory".to_string()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err((
                ERR_INVALID_PARAMS,
                format!("failed to inspect target before rename: {e}"),
            ));
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(mode))
        {
            return Err((
                ERR_INVALID_PARAMS,
                format!("failed to apply file mode: {e}"),
            ));
        }
    }

    if let Err(e) = std::fs::rename(&temp_path, &target) {
        return Err((
            ERR_INVALID_PARAMS,
            format!("failed to finalize uploaded file: {e}"),
        ));
    }
    *temp_to_delete = None;

    Ok(WriteOutcome::Finished {
        path: format_guard_path(guard, &target),
        size: total_bytes,
        sha256: actual_sha,
    })
}

enum ConnectionExit {
    Fatal(i32),
    Shutdown,
    Disconnected {
        reason: String,
        healthy_uptime: bool,
    },
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn wait_shutdown_flag(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Runs the persistent fleet worker daemon with automatic reconnect, heartbeat watchdog,
/// strict workspace/permission enforcement, and graceful signal shutdown.
pub async fn run_worker(mut cfg: WorkerConfig) -> anyhow::Result<i32> {
    validate_worker_id(&cfg.id)?;
    if cfg.managed {
        apply_managed_file(&mut cfg);
    }
    let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace)?;
    let nonce = random_hex(16);
    let log = WorkerLog::new();
    let policy_host = PolicyHost::load(&cfg)?;
    if let Some(host) = &policy_host {
        wlog!(
            log,
            "local policy active serial={} audit={}",
            host.policy().serial,
            host.audit.path().display()
        );
    }

    let mut update_deadline: Option<Instant> = None;
    let pending_update_path = default_update_pending_path(&cfg);
    if let Ok(current_exe) = std::env::current_exe() {
        match crate::update::recover_pending(&pending_update_path, &current_exe) {
            Ok(crate::update::RecoveryOutcome::None) => {}
            Ok(crate::update::RecoveryOutcome::AwaitingCommit(p)) => {
                update_deadline = Some(Instant::now() + Duration::from_secs(90));
                wlog!(
                    log,
                    "update to {} is pending; commit after a healthy connection",
                    p.to
                );
            }
            Ok(crate::update::RecoveryOutcome::RolledBack { from, to }) => {
                wlog!(
                    log,
                    warn: "update {from} -> {to} did not become healthy; rolled back to {from}"
                );
            }
            Err(err) => wlog!(log, warn: "failed to recover pending update: {err:#}"),
        }
    }

    let desktop_host = DesktopHost::load(&cfg)?;
    desktop_host.purge();
    let purge_host = Arc::clone(&desktop_host);
    let purge_task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
            purge_host.purge();
        }
    });

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let signal_task = tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = shutdown_tx.send(true);
        wait_for_shutdown_signal().await;
        std::process::exit(130);
    });

    let mut pending_activation_token = cfg
        .activation_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let mut pending_rotate = cfg.rotate_key;
    let mut pending_reactivate = cfg.reactivate;
    let identity_path: Option<PathBuf> = cfg.identity_file.clone().or_else(|| {
        (pending_activation_token.is_some() || pending_rotate || pending_reactivate)
            .then(default_worker_identity_path)
    });

    let mut attempt: u32 = 0;
    let exit_code = loop {
        if *shutdown_rx.borrow() {
            break 0;
        }
        if cfg.managed {
            apply_managed_file(&mut cfg);
        }

        match run_worker_connection(
            &cfg,
            &guard,
            &nonce,
            &log,
            &mut shutdown_rx,
            identity_path.as_deref(),
            &mut pending_activation_token,
            &mut pending_rotate,
            &mut pending_reactivate,
            policy_host.clone(),
            Arc::clone(&desktop_host),
        )
        .await
        {
            Ok(ConnectionExit::Fatal(code)) => break code,
            Ok(ConnectionExit::Shutdown) => break 0,
            Ok(ConnectionExit::Disconnected {
                reason,
                healthy_uptime,
            }) => {
                wlog!(log, warn: "disconnected: {reason}");
                if healthy_uptime {
                    attempt = 0;
                }
            }
            Err(err) => {
                wlog!(log, error: "connection error: {err:#}");
            }
        }

        // F8: a pending update that cannot establish a healthy connection within 90 s is
        // rolled back and the supervisor restarts the old binary (exit 75).
        if let Some(deadline) = update_deadline
            && Instant::now() >= deadline
        {
            match crate::update::read_pending(&pending_update_path) {
                Ok(Some(pending)) => {
                    if let Ok(current_exe) = std::env::current_exe() {
                        match crate::update::rollback(&pending_update_path, &current_exe, &pending)
                        {
                            Ok(()) => wlog!(
                                log,
                                warn: "update {} -> {} failed the health check; rolled back",
                                pending.from,
                                pending.to
                            ),
                            Err(err) => {
                                wlog!(log, error: "update rollback failed: {err:#}");
                            }
                        }
                    }
                    break 75;
                }
                Ok(None) => {
                    update_deadline = None;
                }
                Err(err) => wlog!(log, warn: "failed to read pending update: {err:#}"),
            }
        }

        let delay = backoff_delay(attempt).min(Duration::from_secs(60));
        attempt = attempt.saturating_add(1);
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = wait_shutdown_flag(&mut shutdown_rx) => break 0,
        }
    };

    signal_task.abort();
    purge_task.abort();
    Ok(exit_code)
}

enum ChallengeOrWelcome {
    Challenge(AuthChallenge),
    Welcome(Welcome),
}

async fn read_challenge_or_welcome<R: tokio::io::AsyncBufRead + Unpin>(
    buf_reader: &mut R,
) -> anyhow::Result<ChallengeOrWelcome> {
    let line = tokio::time::timeout(
        Duration::from_secs(10),
        read_line_capped(buf_reader, 64 * 1024),
    )
    .await
    .map_err(|_| anyhow!("timed out waiting for fleet auth challenge"))??
    .ok_or_else(|| anyhow!("fleet server closed connection during auth handshake"))?;
    let trimmed = line.trim();
    let first: FirstLine =
        serde_json::from_str(trimmed).context("invalid handshake JSON from fleet server")?;
    match first.msg_type.as_str() {
        "auth_challenge" => {
            let chal: AuthChallenge = serde_json::from_str(trimmed)
                .context("invalid auth_challenge JSON from fleet server")?;
            Ok(ChallengeOrWelcome::Challenge(chal))
        }
        "welcome" => {
            let welcome: Welcome =
                serde_json::from_str(trimmed).context("invalid welcome JSON from fleet server")?;
            Ok(ChallengeOrWelcome::Welcome(welcome))
        }
        other => anyhow::bail!("unexpected handshake message type `{other}`"),
    }
}

async fn read_welcome<R: tokio::io::AsyncBufRead + Unpin>(
    buf_reader: &mut R,
) -> anyhow::Result<Welcome> {
    let welcome_line = tokio::time::timeout(
        Duration::from_secs(10),
        read_line_capped(buf_reader, 64 * 1024),
    )
    .await
    .map_err(|_| anyhow!("timed out waiting for fleet welcome handshake"))??
    .ok_or_else(|| anyhow!("fleet server closed connection during handshake"))?;

    serde_json::from_str(welcome_line.trim())
        .context("invalid welcome handshake JSON from fleet server")
}

async fn write_json_line<W: tokio::io::AsyncWriteExt + Unpin, T: serde::Serialize>(
    writer: &mut W,
    msg: &T,
) -> anyhow::Result<()> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_worker_connection(
    cfg: &WorkerConfig,
    guard: &WorkspaceGuard,
    nonce: &str,
    log: &WorkerLog,
    shutdown_rx: &mut watch::Receiver<bool>,
    identity_path: Option<&Path>,
    pending_activation_token: &mut Option<String>,
    pending_rotate: &mut bool,
    pending_reactivate: &mut bool,
    policy_host: Option<Arc<PolicyHost>>,
    desktop_host: Arc<DesktopHost>,
) -> anyhow::Result<ConnectionExit> {
    let transport = tokio::select! {
        res = crate::tls::connect_stream(&cfg.server, cfg.tls.as_ref()) => {
            res.with_context(|| format!("failed to connect to fleet server `{}`", cfg.server))?
        }
        _ = wait_shutdown_flag(shutdown_rx) => return Ok(ConnectionExit::Shutdown),
    };
    let (reader, mut writer) = tokio::io::split(transport);
    let mut buf_reader = BufReader::new(reader);

    let caps = WorkerCaps {
        tools: advertised_tools(cfg),
        prompt: cfg!(feature = "acp") && cfg.allow_prompt,
        max_tasks: cfg.max_tasks,
        max_inflight: cfg.max_inflight,
        control: cfg.allow_remote_control,
        exec_stream: true,
        shell_pty: cfg.allow_remote_shell && cfg!(all(unix, feature = "shell-pty")),
        shell_reattach: cfg.allow_remote_shell && cfg!(all(unix, feature = "shell-pty")),
        introspect: true,
        // Ask-mode exec approvals are forwarded to the F18 queue by both the full worker and
        // worker-lite, so advertise the capability whenever the effective mode is ask.
        remote_approval: cfg.permission == PermissionMode::Ask,
        sessions: cfg!(feature = "acp") && cfg.persist_history,
        files: true,
        upload: cfg.allow_remote_upload,
        ed25519_auth: true,
        configure: cfg.managed,
    };

    let make_hello = |token: Option<String>,
                      id: String,
                      auth_mode: Option<&str>,
                      pubkey: Option<String>,
                      new_pubkey: Option<String>,
                      worker_name: Option<String>| WorkerHello {
        msg_type: "worker_hello".to_string(),
        proto: FLEET_PROTO_VERSION,
        token,
        id,
        nonce: nonce.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        hostname: read_hostname_raw(),
        cwd: guard.root().to_string_lossy().into_owned(),
        tags: cfg.tags.clone(),
        permission: cfg.permission.to_string(),
        allow_outside_workspace: cfg.allow_outside_workspace,
        caps: caps.clone(),
        auth_mode: auth_mode.map(ToString::to_string),
        pubkey,
        new_pubkey,
        worker_name,
    };

    let mut effective_worker_id = cfg.id.clone();
    let welcome = if let Some(id_path) = identity_path {
        let existing_cred = if *pending_reactivate {
            None
        } else {
            load_credential_file(id_path)?
        };

        if let Some(cred) = existing_cred {
            effective_worker_id = cred.worker_id.clone();
            if *pending_rotate {
                let (new_pkcs8, new_pub) = generate_ed25519_keypair()?;
                let new_pkcs8_b64 = b64_encode(&new_pkcs8);
                let new_pub_b64 = b64_encode(&new_pub);
                let hello = make_hello(
                    None,
                    cred.worker_id.clone(),
                    Some(WORKER_AUTH_ROTATE),
                    Some(cred.pubkey_b64.clone()),
                    Some(new_pub_b64.clone()),
                    cfg.worker_name.clone(),
                );
                write_json_line(&mut writer, &hello).await?;

                match read_challenge_or_welcome(&mut buf_reader).await? {
                    ChallengeOrWelcome::Welcome(w) => w,
                    ChallengeOrWelcome::Challenge(chal) => {
                        let sig = sign_auth_challenge(
                            &cred.pkcs8_b64,
                            &cred.worker_id,
                            &chal.challenge,
                            nonce,
                            Some(&new_pub_b64),
                        )?;
                        write_json_line(
                            &mut writer,
                            &AuthResponse {
                                msg_type: "auth_response".to_string(),
                                signature: sig,
                            },
                        )
                        .await?;
                        let w = read_welcome(&mut buf_reader).await?;
                        if w.ok {
                            let new_cred = WorkerCredentialFile {
                                version: WORKER_CREDENTIAL_VERSION,
                                worker_id: cred.worker_id.clone(),
                                server: cfg.server.clone(),
                                pkcs8_b64: new_pkcs8_b64,
                                pubkey_b64: new_pub_b64,
                                created_at: now_ms() / 1000,
                            };
                            save_credential_file(id_path, &new_cred)?;
                            *pending_rotate = false;
                        }
                        w
                    }
                }
            } else {
                let hello = make_hello(
                    None,
                    cred.worker_id.clone(),
                    Some(WORKER_AUTH_ED25519),
                    Some(cred.pubkey_b64.clone()),
                    None,
                    cfg.worker_name.clone(),
                );
                write_json_line(&mut writer, &hello).await?;

                match read_challenge_or_welcome(&mut buf_reader).await? {
                    ChallengeOrWelcome::Welcome(w) => w,
                    ChallengeOrWelcome::Challenge(chal) => {
                        let sig = sign_auth_challenge(
                            &cred.pkcs8_b64,
                            &cred.worker_id,
                            &chal.challenge,
                            nonce,
                            None,
                        )?;
                        write_json_line(
                            &mut writer,
                            &AuthResponse {
                                msg_type: "auth_response".to_string(),
                                signature: sig,
                            },
                        )
                        .await?;
                        read_welcome(&mut buf_reader).await?
                    }
                }
            }
        } else if let Some(act_tok) = pending_activation_token.as_ref() {
            let (pkcs8, pubkey) = generate_ed25519_keypair()?;
            let pkcs8_b64 = b64_encode(&pkcs8);
            let pub_b64 = b64_encode(&pubkey);
            let hello = make_hello(
                Some(act_tok.clone()),
                cfg.id.clone(),
                Some(WORKER_AUTH_ACTIVATE),
                Some(pub_b64.clone()),
                None,
                cfg.worker_name.clone().or_else(|| Some(cfg.id.clone())),
            );
            write_json_line(&mut writer, &hello).await?;

            match read_challenge_or_welcome(&mut buf_reader).await? {
                ChallengeOrWelcome::Welcome(w) => w,
                ChallengeOrWelcome::Challenge(chal) => {
                    let sig = sign_auth_challenge(
                        &pkcs8_b64,
                        "__activate__",
                        &chal.challenge,
                        nonce,
                        None,
                    )?;
                    write_json_line(
                        &mut writer,
                        &AuthResponse {
                            msg_type: "auth_response".to_string(),
                            signature: sig,
                        },
                    )
                    .await?;
                    let w = read_welcome(&mut buf_reader).await?;
                    if let Some(ref assigned_id) = w.worker_id
                        && (w.ok || w.error.as_deref() == Some("pending_approval"))
                    {
                        let cred = WorkerCredentialFile {
                            version: WORKER_CREDENTIAL_VERSION,
                            worker_id: assigned_id.clone(),
                            server: cfg.server.clone(),
                            pkcs8_b64,
                            pubkey_b64: pub_b64,
                            created_at: now_ms() / 1000,
                        };
                        save_credential_file(id_path, &cred)?;
                        remove_activation_token_file(cfg, log);
                        *pending_activation_token = None;
                        *pending_reactivate = false;
                        effective_worker_id = assigned_id.clone();
                    }
                    w
                }
            }
        } else if *pending_rotate {
            wlog!(
                log,
                error: "cannot rotate key: no worker identity file at {}",
                id_path.display()
            );
            return Ok(ConnectionExit::Fatal(2));
        } else if *pending_reactivate {
            wlog!(log, error: "--reactivate requires --activation-token");
            return Ok(ConnectionExit::Fatal(2));
        } else {
            wlog!(
                log,
                error: "{}",
                with_hint(format!(
                    "no worker identity file at {} and no --activation-token provided",
                    id_path.display()
                ))
            );
            return Ok(ConnectionExit::Fatal(2));
        }
    } else {
        let hello = make_hello(
            cfg.token.clone(),
            cfg.id.clone(),
            None,
            None,
            None,
            cfg.worker_name.clone(),
        );
        write_json_line(&mut writer, &hello).await?;
        read_welcome(&mut buf_reader).await?
    };

    if welcome.msg_type != "welcome" {
        return Ok(ConnectionExit::Disconnected {
            reason: format!("unexpected handshake message type `{}`", welcome.msg_type),
            healthy_uptime: false,
        });
    }
    if !welcome.ok {
        return match welcome.error.as_deref() {
            Some("unauthorized") => {
                let msg = format!(
                    "authentication failed (unauthorized): {}",
                    welcome
                        .message
                        .as_deref()
                        .unwrap_or("server rejected the credentials")
                );
                wlog!(log, error: "{}", with_hint(msg));
                Ok(ConnectionExit::Fatal(2))
            }
            Some("invalid hello") | Some("proto_unsupported") => {
                wlog!(
                    log,
                    error: "fatal handshake error: {}",
                    welcome.message.as_deref().unwrap_or("invalid hello")
                );
                Ok(ConnectionExit::Fatal(4))
            }
            Some("id_conflict") => Ok(ConnectionExit::Disconnected {
                reason: "worker id conflict; retrying".to_string(),
                healthy_uptime: false,
            }),
            Some("worker_frozen") => {
                wlog!(
                    log,
                    warn: "worker identity `{}` is frozen; retrying",
                    effective_worker_id
                );
                Ok(ConnectionExit::Disconnected {
                    reason: welcome
                        .message
                        .unwrap_or_else(|| "worker identity is frozen".to_string()),
                    healthy_uptime: false,
                })
            }
            Some("pending_approval") => {
                wlog!(
                    log,
                    warn: "waiting for admin approval (worker id `{}` is pending); retrying",
                    effective_worker_id
                );
                Ok(ConnectionExit::Disconnected {
                    reason: welcome
                        .message
                        .unwrap_or_else(|| "worker is waiting for admin approval".to_string()),
                    healthy_uptime: false,
                })
            }
            other => {
                let code = other.unwrap_or("unknown error");
                let detail = welcome.message.as_deref().unwrap_or(code);
                let reason = with_hint(format!("handshake rejected ({code}): {detail}"));
                wlog!(log, error: "{reason}");
                Ok(ConnectionExit::Disconnected {
                    reason,
                    healthy_uptime: false,
                })
            }
        };
    }

    // The one-time token is no longer needed after a successful handshake.
    remove_activation_token_file(cfg, log);
    let connected_id = welcome
        .worker_id
        .clone()
        .unwrap_or_else(|| effective_worker_id.clone());
    wlog!(log, "connected to {} as {}", cfg.server, connected_id);

    // F8: the new binary proved it can start and authenticate; drop the rollback backup.
    if let Ok(current_exe) = std::env::current_exe() {
        match crate::update::commit_pending(&default_update_pending_path(cfg), &current_exe) {
            Ok(true) => wlog!(log, "pending update committed after a healthy connection"),
            Ok(false) => {}
            Err(err) => wlog!(log, warn: "failed to commit pending update: {err:#}"),
        }
    }

    let up_since = Instant::now();
    let heartbeat_secs = welcome.heartbeat_secs.unwrap_or(15);
    let watchdog_timeout = Duration::from_secs(heartbeat_secs.saturating_mul(3).max(15));

    let (rpc, mut req_rx, mut notif_rx) =
        RpcClient::spawn_with_limit(buf_reader, writer, 4 * 1024 * 1024);
    let mut runtime_cfg = cfg.clone();
    runtime_cfg.id = connected_id;
    let running_tasks = RunningTaskStore::new(default_running_tasks_path(cfg));
    let runtime = WorkerRuntime::with_log(
        runtime_cfg,
        guard.clone(),
        rpc.clone(),
        log.clone(),
        policy_host,
        desktop_host,
        running_tasks.clone(),
    );

    // F24: report tasks left over from a previous crash/restart, then clear the journal.
    let leftover = running_tasks.load();
    if !leftover.is_empty() {
        let count = leftover.len();
        match rpc
            .notify(
                "worker/interrupted_tasks",
                json!({ "reason": "restart", "tasks": leftover }),
            )
            .await
        {
            Ok(()) => {
                let _ = running_tasks.clear();
                wlog!(log, warn: "reported {count} interrupted task(s) after restart");
            }
            Err(err) => {
                wlog!(log, warn: "failed to report interrupted tasks: {err:#}");
            }
        }
    }

    let mut exit_rx = runtime.exit_tx.subscribe();

    let disconnect_reason = loop {
        let elapsed = runtime.last_ping.lock().await.elapsed();
        let remaining = watchdog_timeout.saturating_sub(elapsed);
        if remaining.is_zero() {
            break "heartbeat watchdog expired".to_string();
        }

        tokio::select! {
            maybe_req = req_rx.recv() => {
                let Some(req) = maybe_req else {
                    break "RPC stream closed".to_string();
                };
                let rt = Arc::clone(&runtime);
                tokio::spawn(async move {
                    rt.handle_request(req).await;
                });
            }
            maybe_notif = notif_rx.recv() => {
                let Some(notif) = maybe_notif else {
                    break "RPC notification channel closed".to_string();
                };
                runtime.handle_notification(notif).await;
            }
            _ = tokio::time::sleep(remaining) => {
                if runtime.last_ping.lock().await.elapsed() >= watchdog_timeout {
                    break "heartbeat watchdog expired".to_string();
                }
            }
            res = exit_rx.changed() => {
                if res.is_ok() && let Some(code) = *exit_rx.borrow() {
                    runtime.cancel_all_and_drain(Duration::from_secs(5)).await;
                    let _ = rpc
                        .notify("worker/goodbye", json!({ "reason": "remote_control" }))
                        .await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    return Ok(if code == 0 {
                        ConnectionExit::Shutdown
                    } else {
                        ConnectionExit::Fatal(code)
                    });
                }
            }
            _ = wait_shutdown_flag(shutdown_rx) => {
                runtime.cancel_all_and_drain(Duration::from_secs(5)).await;
                let _ = rpc
                    .notify("worker/goodbye", json!({ "reason": "signal" }))
                    .await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                return Ok(ConnectionExit::Shutdown);
            }
        }
    };

    runtime.cancel_all_and_drain(Duration::from_secs(1)).await;
    Ok(ConnectionExit::Disconnected {
        reason: disconnect_reason,
        healthy_uptime: up_since.elapsed() >= Duration::from_secs(60),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_worker_config(cwd: PathBuf, permission: PermissionMode) -> WorkerConfig {
        WorkerConfig {
            server: "127.0.0.1:0".to_string(),
            token: None,
            activation_token: None,
            activation_token_file: None,
            identity_file: None,
            worker_name: None,
            rotate_key: false,
            reactivate: false,
            tls: None,
            id: "test-worker".to_string(),
            tags: vec![],
            cwd,
            permission,
            managed: false,
            max_permission: permission,
            managed_config_file: None,
            allow_outside_workspace: false,
            allow_tools: None,
            allow_prompt: true,
            max_tasks: 2,
            max_inflight: 4,
            max_task_secs: 60,
            approval_timeout_secs: crate::fleet::proto::APPROVAL_DEFAULT_TIMEOUT_SECS,
            persist_history: false,
            allow_remote_control: false,
            allow_remote_shell: false,
            allow_remote_upload: false,
            max_shells: 2,
            shell_idle_secs: 900,
            shell_max_secs: 0,
            policy_file: None,
            policy_keys_dir: None,
            audit_log_file: None,
            allow_port_forward: PortAllowlist::default(),
            allow_unattended_desktop: false,
            desktop_consent_cmd: None,
            kvkk_policy_file: None,
            access_log_file: None,
            running_tasks_file: None,
            update_pubkeys: Vec::new(),
            allow_self_update: true,
        }
    }

    #[test]
    fn running_task_journal_persists_clears_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(RUNNING_TASKS_FILE);
        let store = RunningTaskStore::new(&path);
        store
            .add(RunningTaskRecord {
                id: "t-1".into(),
                cmd: "build the project".into(),
                pid: Some(42),
                started_at: 1_700_000_000,
                tail: "compiling".into(),
            })
            .unwrap();
        store
            .add(RunningTaskRecord {
                id: "t-2".into(),
                cmd: "run tests".into(),
                pid: None,
                started_at: 1_700_000_001,
                tail: String::new(),
            })
            .unwrap();
        assert_eq!(store.load().len(), 2);

        // A fresh store (simulating a restart) sees the same journal.
        let reloaded = RunningTaskStore::new(&path);
        let tasks = reloaded.load();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].id, "t-1");
        assert_eq!(tasks[0].pid, Some(42));
        assert!(path.exists());

        // Normal completion removes only that entry; clear empties the journal.
        reloaded.remove("t-1").unwrap();
        assert_eq!(reloaded.load().len(), 1);
        reloaded.clear().unwrap();
        assert!(RunningTaskStore::new(&path).load().is_empty());
        assert_eq!(
            serde_json::from_str::<Vec<RunningTaskRecord>>(
                &std::fs::read_to_string(&path).unwrap()
            )
            .unwrap()
            .len(),
            0
        );
    }

    #[test]
    fn default_paths_are_derived_from_the_identity_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        cfg.identity_file = Some(dir.path().join("state").join("worker-identity.json"));
        assert_eq!(
            default_running_tasks_path(&cfg),
            dir.path().join("state").join(RUNNING_TASKS_FILE)
        );
        assert_eq!(
            default_update_pending_path(&cfg),
            dir.path()
                .join("state")
                .join(crate::update::PENDING_UPDATE_FILE)
        );
        cfg.running_tasks_file = Some(dir.path().join("custom.json"));
        assert_eq!(
            default_running_tasks_path(&cfg),
            dir.path().join("custom.json")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tunnel_allowlist_and_desktop_consent_are_enforced_by_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("access.jsonl");
        let open = |port: u16, id: &str, record: bool| json!({ "tunnel_id": id, "port": port, "requester": "it-admin", "record": record });
        let make_cfg = |consent: Option<&str>, unattended: bool| {
            let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
            cfg.allow_port_forward = PortAllowlist::parse("5900,3389").unwrap();
            cfg.access_log_file = Some(log_path.clone());
            cfg.desktop_consent_cmd = consent.map(String::from);
            cfg.allow_unattended_desktop = unattended;
            cfg
        };

        // Headless without a hook: deny. Ports outside the allowlist: deny.
        let (peer, task) = spawn_test_runtime(make_cfg(None, false)).await;
        let err = peer.request("tunnel/open", open(5900, "t1", false)).await;
        assert!(err.unwrap_err().to_string().contains("not approved"));
        let err = peer.request("tunnel/open", open(22, "t2", false)).await;
        assert!(
            err.unwrap_err()
                .to_string()
                .contains("--allow-port-forward 22")
        );
        // Recording is off by default, before the user is even asked.
        let err = peer.request("tunnel/open", open(5900, "t3", true)).await;
        assert!(
            err.unwrap_err()
                .to_string()
                .contains("recording is disabled")
        );
        task.abort();

        // With consent (or unattended opt-in) the gate passes; whether anything listens on the
        // port is irrelevant to the decision.
        for (consent, unattended, want) in [
            (Some("true"), false, "approved"),
            (Some("false"), true, "unattended"),
        ] {
            let (peer, task) = spawn_test_runtime(make_cfg(consent, unattended)).await;
            if let Err(err) = peer.request("tunnel/open", open(3389, want, false)).await {
                assert!(
                    err.to_string().contains("connect to 127.0.0.1:3389"),
                    "{err}"
                );
            }
            task.abort();
            let log = harness_core::kvkk::LocalAccessLog::new(&log_path);
            let entries = log.read().unwrap();
            assert!(
                entries
                    .iter()
                    .any(|e| e.tunnel_id == want && e.consent == want),
                "{entries:?}"
            );
        }
        let log = harness_core::kvkk::LocalAccessLog::new(&log_path);
        assert!(log.verify_chain().unwrap());
        let entries = log.read().unwrap();
        assert!(entries.iter().any(|e| e.tunnel_id == "t1"
            && e.event == "rejected"
            && e.kind == "desktop"
            && e.requester == "it-admin"));
    }

    async fn spawn_test_runtime(cfg: WorkerConfig) -> (RpcClient, tokio::task::JoinHandle<()>) {
        let (peer, task, _rt) = spawn_test_runtime_rt(cfg).await;
        (peer, task)
    }

    async fn spawn_test_runtime_rt(
        cfg: WorkerConfig,
    ) -> (RpcClient, tokio::task::JoinHandle<()>, Arc<WorkerRuntime>) {
        let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
        let (worker_stream, peer_stream) = tokio::io::duplex(64 * 1024);
        let (w_read, w_write) = tokio::io::split(worker_stream);
        let (p_read, p_write) = tokio::io::split(peer_stream);

        let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
            RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
        let (peer_rpc, _peer_req_rx, _peer_notif_rx) =
            RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);

        let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
        let rt_out = Arc::clone(&rt);
        let loop_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    maybe_req = worker_req_rx.recv() => {
                        let Some(req) = maybe_req else { break; };
                        let r = Arc::clone(&rt);
                        tokio::spawn(async move {
                            r.handle_request(req).await;
                        });
                    }
                    maybe_notif = worker_notif_rx.recv() => {
                        let Some(notif) = maybe_notif else { break; };
                        rt.handle_notification(notif).await;
                    }
                }
            }
        });
        (peer_rpc, loop_task, rt_out)
    }

    #[tokio::test]
    async fn exec_stream_streams_output_and_enforces_permission_and_allowlist() {
        use crate::fleet::proto::b64_decode;
        let dir = tempfile::tempdir().unwrap();

        let spawn = |cfg: WorkerConfig| {
            let guard = WorkspaceGuard::new(cfg.cwd.clone(), false).unwrap();
            let (worker_stream, peer_stream) = tokio::io::duplex(256 * 1024);
            let (w_read, w_write) = tokio::io::split(worker_stream);
            let (p_read, p_write) = tokio::io::split(peer_stream);
            let (worker_rpc, mut worker_req_rx, _wn) =
                RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
            let (peer_rpc, _pr, peer_notif_rx) =
                RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
            let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
            tokio::spawn(async move {
                while let Some(req) = worker_req_rx.recv().await {
                    let r = Arc::clone(&rt);
                    tokio::spawn(async move { r.handle_request(req).await });
                }
            });
            (peer_rpc, peer_notif_rx, _pr, _wn)
        };

        // auto-read worker refuses exec_stream like it refuses the shell tool.
        let (peer, _n, _a, _b) = spawn(test_worker_config(
            dir.path().to_path_buf(),
            PermissionMode::AutoRead,
        ));
        let err = peer
            .request(
                "fleet/exec_stream",
                json!({ "exec_id": "e1", "command": "echo hi" }),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("permission denied"), "{err:#}");

        // allow_tools without shell refuses too.
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoAll);
        cfg.allow_tools = Some(vec!["read".to_string()]);
        let (peer, _n, _a, _b) = spawn(cfg);
        let err = peer
            .request(
                "fleet/exec_stream",
                json!({ "exec_id": "e1", "command": "echo hi" }),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("disabled"), "{err:#}");

        // auto-all streams chunks before the reply.
        let (peer, mut notifs, _a, _b) = spawn(test_worker_config(
            dir.path().to_path_buf(),
            PermissionMode::AutoAll,
        ));
        let res = peer
            .request(
                "fleet/exec_stream",
                json!({ "exec_id": "e2", "command": "echo out; echo err >&2; exit 4" }),
            )
            .await
            .unwrap();
        assert_eq!(res["status"], "failed");
        assert_eq!(res["exitCode"], 4);
        let mut out = String::new();
        let mut err = String::new();
        while let Ok(n) = notifs.try_recv() {
            assert_eq!(n.method, "fleet/exec_out");
            assert_eq!(n.params["exec_id"], "e2");
            let data = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
            match n.params["stream"].as_str().unwrap() {
                "stdout" => out.push_str(&String::from_utf8_lossy(&data)),
                _ => err.push_str(&String::from_utf8_lossy(&data)),
            }
        }
        assert_eq!(out, "out\n");
        assert_eq!(err, "err\n");

        // exec_cancel stops a long command.
        let p2 = peer.clone();
        let run = tokio::spawn(async move {
            p2.request(
                "fleet/exec_stream",
                json!({ "exec_id": "e3", "command": "sleep 20", "timeout_ms": 30000 }),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let c = peer
            .request("fleet/exec_cancel", json!({ "exec_id": "e3" }))
            .await
            .unwrap();
        assert_eq!(c["cancelled"], true);
        let res = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(res["status"], "cancelled");
    }

    #[tokio::test]
    async fn control_is_denied_without_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        assert!(!cfg.allow_remote_control);
        let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
        for action in ["drain", "shutdown", "restart"] {
            let err = peer
                .request("worker/control", json!({ "action": action }))
                .await
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("remote control is disabled"),
                "{err:#}"
            );
        }
        assert!(!rt.draining.load(Ordering::SeqCst));
        assert!(rt.exit_tx.subscribe().borrow().is_none());
        task.abort();
    }

    #[tokio::test]
    async fn control_drain_undrain_and_exit_codes() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        cfg.allow_remote_control = true;
        let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
        let tool = json!({ "name": "ls", "arguments": {} });

        let pong = peer.request("ping", json!({ "ts": 1 })).await.unwrap();
        assert_eq!(pong["draining"], false);
        assert!(pong["health"]["cpus"].as_u64().is_some());
        assert!(pong["health"]["worker_uptime_secs"].as_u64().is_some());
        assert_eq!(pong["health"]["acp_tasks"], 0);
        assert_eq!(pong["health"]["execs"], 0);

        let r = peer
            .request("worker/control", json!({ "action": "drain" }))
            .await
            .unwrap();
        assert_eq!(r["draining"], true);
        let pong = peer.request("ping", json!({ "ts": 2 })).await.unwrap();
        assert_eq!(pong["draining"], true);
        let err = peer
            .request("harness/tool_call", tool.clone())
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("draining"));

        let r = peer
            .request("worker/control", json!({ "action": "undrain" }))
            .await
            .unwrap();
        assert_eq!(r["draining"], false);
        let ok = peer.request("harness/tool_call", tool).await.unwrap();
        assert_eq!(ok["isError"], false);

        assert!(
            peer.request("worker/control", json!({ "action": "bogus" }))
                .await
                .is_err()
        );
        assert!(rt.exit_tx.subscribe().borrow().is_none());

        let mut exit_rx = rt.exit_tx.subscribe();
        peer.request("worker/control", json!({ "action": "restart" }))
            .await
            .unwrap();
        exit_rx.changed().await.unwrap();
        assert_eq!(*exit_rx.borrow(), Some(WORKER_RESTART_EXIT_CODE));
        assert!(rt.draining.load(Ordering::SeqCst));
        task.abort();
    }

    #[tokio::test]
    async fn auto_read_worker_refuses_shell_and_edit_even_with_permission_override() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        let (peer, task) = spawn_test_runtime(cfg).await;

        let shell_res = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "shell",
                    "arguments": {
                        "command": "echo pwned",
                        "permission": "auto-all"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(shell_res["isError"], true);
        assert!(
            shell_res["output"]
                .as_str()
                .unwrap()
                .contains("permission denied")
        );

        let edit_res = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "edit",
                    "arguments": {
                        "path": "evil.txt",
                        "new_text": "bad",
                        "create_if_missing": true,
                        "permission": "auto-all"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(edit_res["isError"], true);
        assert!(
            edit_res["output"]
                .as_str()
                .unwrap()
                .contains("permission denied")
        );
        assert!(!dir.path().join("evil.txt").exists());

        task.abort();
    }

    #[tokio::test]
    async fn worker_guard_blocks_parent_traversal_read() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        let (peer, task) = spawn_test_runtime(cfg).await;

        let res = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "read",
                    "arguments": {
                        "path": "../etc/passwd"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(res["isError"], true);
        let out = res["output"].as_str().unwrap();
        assert!(out.contains("escapes workspace root"));

        task.abort();
    }

    #[tokio::test]
    async fn allow_tools_filter_rejects_disallowed_tool() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ok.txt"), "hello\n").unwrap();
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        cfg.allow_tools = Some(vec!["read".to_string()]);
        let (peer, task) = spawn_test_runtime(cfg).await;

        let denied = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "ls",
                    "arguments": {}
                }),
            )
            .await
            .unwrap();
        assert_eq!(denied["isError"], true);
        assert_eq!(denied["output"], "tool 'ls' is disabled on this worker");

        let allowed = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "read",
                    "arguments": { "path": "ok.txt" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(allowed["isError"], false);
        assert!(allowed["output"].as_str().unwrap().contains("hello"));

        task.abort();
    }

    #[tokio::test]
    async fn unknown_json_rpc_method_returns_method_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        let (peer, task) = spawn_test_runtime(cfg).await;

        let err = peer
            .request("evil/exec", json!({ "cmd": "id" }))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("RPC error -32601:"), "got: {err}");

        task.abort();
    }

    #[tokio::test]
    async fn injected_cwd_and_allow_outside_are_ignored() {
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(ws.join("ws.txt"), "inside\n").unwrap();
        std::fs::write(outside.join("secret.txt"), "outside\n").unwrap();

        let mut cfg = test_worker_config(ws, PermissionMode::AutoRead);
        cfg.allow_prompt = false;
        let (peer, task) = spawn_test_runtime(cfg).await;

        // Injected cwd/allow_outside on ToolCallParams must be ignored.
        let res = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "read",
                    "cwd": outside.to_string_lossy(),
                    "allow_outside": true,
                    "allow_outside_workspace": true,
                    "arguments": {
                        "path": "../outside/secret.txt",
                        "cwd": outside.to_string_lossy(),
                        "allow_outside": true
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(res["isError"], true);
        assert!(
            res["output"]
                .as_str()
                .unwrap()
                .contains("escapes workspace root")
        );

        // Reading a file inside the worker's fixed workspace still succeeds even with injected cwd.
        let ok = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "read",
                    "cwd": outside.to_string_lossy(),
                    "allow_outside": true,
                    "arguments": { "path": "ws.txt" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(ok["isError"], false);
        assert!(ok["output"].as_str().unwrap().contains("inside"));

        // RunTaskParams also deserializes cleanly when injected cwd/allow_outside are present.
        let parsed_run: RunTaskParams = serde_json::from_value(json!({
            "task_id": "t1",
            "ticket": "k1",
            "prompt": "hi",
            "cwd": "/etc",
            "allow_outside": true,
            "allow_outside_workspace": true
        }))
        .unwrap();
        assert_eq!(parsed_run.task_id, "t1");

        task.abort();
    }

    #[cfg(all(unix, feature = "shell-pty"))]
    #[tokio::test]
    async fn remote_shell_requires_opt_in_and_enforces_limits_and_credit() {
        let dir = tempfile::tempdir().unwrap();

        let spawn_shell_rt = |cfg: WorkerConfig| {
            let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
            let (worker_stream, peer_stream) = tokio::io::duplex(512 * 1024);
            let (w_read, w_write) = tokio::io::split(worker_stream);
            let (p_read, p_write) = tokio::io::split(peer_stream);
            let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
                RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
            let (peer_rpc, _peer_req_rx, peer_notif_rx) =
                RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
            let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
            let rt_clone = Arc::clone(&rt);
            let task = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        maybe_req = worker_req_rx.recv() => {
                            let Some(req) = maybe_req else { break; };
                            let r = Arc::clone(&rt_clone);
                            tokio::spawn(async move { r.handle_request(req).await; });
                        }
                        maybe_notif = worker_notif_rx.recv() => {
                            let Some(notif) = maybe_notif else { break; };
                            rt_clone.handle_notification(notif).await;
                        }
                    }
                }
            });
            (peer_rpc, peer_notif_rx, task, rt)
        };

        // 1. Denied when allow_remote_shell=false.
        let mut denied_cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        denied_cfg.allow_outside_workspace = true;
        let (peer, _notifs, task, _rt) = spawn_shell_rt(denied_cfg);
        let err = peer
            .request(
                "shell/open",
                json!({ "shell_id": "s1", "cols": 80, "rows": 24 }),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("remote shell is disabled"),
            "{err:#}"
        );
        task.abort();

        // 2. Opted in: open, interactive input/output, max_shells, close -> single shell/exit.
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        cfg.allow_outside_workspace = true;
        cfg.allow_remote_shell = true;
        cfg.max_shells = 1;
        let (peer, mut notifs, task, _rt) = spawn_shell_rt(cfg);

        let err = peer
            .request(
                "shell/open",
                json!({ "shell_id": "", "cols": 80, "rows": 24 }),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("RPC error -32602:"), "{err:#}");

        let opened = peer
            .request(
                "shell/open",
                json!({ "shell_id": "s1", "cols": 80, "rows": 24 }),
            )
            .await
            .unwrap();
        assert_eq!(opened["shell_id"], "s1");
        assert!(opened["pid"].as_i64().is_some());

        // Duplicate shell_id and max_shells=1 enforcement.
        let dup_err = peer
            .request(
                "shell/open",
                json!({ "shell_id": "s1", "cols": 80, "rows": 24 }),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{dup_err:#}").contains("duplicate shell_id"),
            "{dup_err:#}"
        );
        let busy_err = peer
            .request(
                "shell/open",
                json!({ "shell_id": "s2", "cols": 80, "rows": 24 }),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{busy_err:#}").contains("max_shells"),
            "{busy_err:#}"
        );

        peer.notify(
            "shell/input",
            json!({ "shell_id": "s1", "b64": b64_encode(b"echo hi_$((1+1))\n") }),
        )
        .await
        .unwrap();

        let mut collected = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !collected.contains("hi_2") {
            let n = tokio::time::timeout_at(deadline, notifs.recv())
                .await
                .expect("timed out waiting for shell/output")
                .expect("notif channel closed");
            if n.method == "shell/output" && n.params["shell_id"] == "s1" {
                let raw = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
                peer.notify(
                    "shell/ack",
                    json!({ "shell_id": "s1", "bytes": raw.len() as u64 }),
                )
                .await
                .unwrap();
                collected.push_str(&String::from_utf8_lossy(&raw));
            }
        }
        assert!(collected.contains("hi_2"), "{collected}");

        let closed = peer
            .request("shell/close", json!({ "shell_id": "s1" }))
            .await
            .unwrap();
        assert_eq!(closed["closed"], true);

        // Drain any trailing output and confirm exactly one shell/exit with reason "closed".
        let mut exits = Vec::new();
        let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            match tokio::time::timeout_at(exit_deadline, notifs.recv()).await {
                Ok(Some(n)) if n.method == "shell/exit" && n.params["shell_id"] == "s1" => {
                    exits.push(n.params);
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        // Make sure no second shell/exit arrives.
        if let Ok(Some(extra)) =
            tokio::time::timeout(Duration::from_millis(100), notifs.recv()).await
            && extra.method == "shell/exit"
        {
            exits.push(extra.params);
        }
        assert_eq!(exits.len(), 1, "exits={exits:?}");
        assert_eq!(exits[0]["reason"], "closed");
        task.abort();
    }

    #[cfg(all(unix, feature = "shell-pty"))]
    #[tokio::test]
    async fn remote_shell_credit_window_and_idle_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let spawn_shell_rt = |cfg: WorkerConfig| {
            let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
            let (worker_stream, peer_stream) = tokio::io::duplex(512 * 1024);
            let (w_read, w_write) = tokio::io::split(worker_stream);
            let (p_read, p_write) = tokio::io::split(peer_stream);
            let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
                RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
            let (peer_rpc, _peer_req_rx, peer_notif_rx) =
                RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
            let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
            let rt_clone = Arc::clone(&rt);
            let task = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        maybe_req = worker_req_rx.recv() => {
                            let Some(req) = maybe_req else { break; };
                            let r = Arc::clone(&rt_clone);
                            tokio::spawn(async move { r.handle_request(req).await; });
                        }
                        maybe_notif = worker_notif_rx.recv() => {
                            let Some(notif) = maybe_notif else { break; };
                            rt_clone.handle_notification(notif).await;
                        }
                    }
                }
            });
            (peer_rpc, peer_notif_rx, task)
        };

        // 1. Credit window pauses without acks after ~256 KiB and resumes on ack.
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        cfg.allow_outside_workspace = true;
        cfg.allow_remote_shell = true;
        let (peer, mut notifs, task) = spawn_shell_rt(cfg);
        peer.request(
            "shell/open",
            json!({ "shell_id": "cw", "cols": 80, "rows": 24 }),
        )
        .await
        .unwrap();
        peer.notify(
            "shell/input",
            json!({ "shell_id": "cw", "b64": b64_encode(b"yes\n") }),
        )
        .await
        .unwrap();

        let mut total_received = 0usize;
        while let Ok(Some(n)) =
            tokio::time::timeout(Duration::from_millis(300), notifs.recv()).await
        {
            if n.method == "shell/output" && n.params["shell_id"] == "cw" {
                let raw = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
                total_received += raw.len();
            }
        }
        assert!(
            total_received >= SHELL_CREDIT_WINDOW as usize,
            "expected at least 256 KiB before pausing, got {total_received}"
        );
        assert!(
            total_received < SHELL_CREDIT_WINDOW as usize + EXEC_CHUNK_BYTES,
            "exceeded credit window + 1 chunk: {total_received}"
        );

        // Send an ack (even larger than sent is clamped, and unblocks reading).
        peer.notify(
            "shell/ack",
            json!({ "shell_id": "cw", "bytes": (total_received as u64) + 10_000_000 }),
        )
        .await
        .unwrap();

        let mut more_received = 0usize;
        let resume_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while more_received == 0 {
            let n = tokio::time::timeout_at(resume_deadline, notifs.recv())
                .await
                .expect("credit ack did not resume output")
                .expect("notif channel closed");
            if n.method == "shell/output" && n.params["shell_id"] == "cw" {
                let raw = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
                more_received += raw.len();
            }
        }
        assert!(more_received > 0);
        peer.request("shell/close", json!({ "shell_id": "cw" }))
            .await
            .unwrap();
        task.abort();

        // 2. Idle timeout (1s) kills the shell with reason "idle timeout".
        let mut idle_cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        idle_cfg.allow_outside_workspace = true;
        idle_cfg.allow_remote_shell = true;
        idle_cfg.shell_idle_secs = 1;
        let (peer2, mut notifs2, task2) = spawn_shell_rt(idle_cfg);
        peer2
            .request(
                "shell/open",
                json!({ "shell_id": "idle1", "cols": 80, "rows": 24 }),
            )
            .await
            .unwrap();

        let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let exit_reason = loop {
            let n = tokio::time::timeout_at(exit_deadline, notifs2.recv())
                .await
                .expect("timed out waiting for idle timeout exit")
                .expect("notif channel closed");
            if n.method == "shell/exit" && n.params["shell_id"] == "idle1" {
                break n.params["reason"].as_str().map(ToString::to_string);
            }
        };
        assert_eq!(exit_reason.as_deref(), Some("idle timeout"));
        task2.abort();
    }

    #[cfg(all(unix, feature = "shell-pty"))]
    #[tokio::test]
    async fn remote_shell_detach_ring_buffer_and_reattach() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        cfg.allow_outside_workspace = true;
        cfg.allow_remote_shell = true;

        let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
        let (worker_stream, peer_stream) = tokio::io::duplex(512 * 1024);
        let (w_read, w_write) = tokio::io::split(worker_stream);
        let (p_read, p_write) = tokio::io::split(peer_stream);
        let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
            RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
        let (peer, _peer_req_rx, mut notifs) =
            RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
        let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
        let rt_clone = Arc::clone(&rt);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    maybe_req = worker_req_rx.recv() => {
                        let Some(req) = maybe_req else { break; };
                        let r = Arc::clone(&rt_clone);
                        tokio::spawn(async move { r.handle_request(req).await; });
                    }
                    maybe_notif = worker_notif_rx.recv() => {
                        let Some(notif) = maybe_notif else { break; };
                        rt_clone.handle_notification(notif).await;
                    }
                }
            }
        });

        peer.request(
            "shell/open",
            json!({ "shell_id": "s-ring", "cols": 80, "rows": 24 }),
        )
        .await
        .unwrap();

        peer.notify(
            "shell/input",
            json!({ "shell_id": "s-ring", "b64": b64_encode(b"echo hello-ring\n") }),
        )
        .await
        .unwrap();

        let mut initial_out = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !String::from_utf8_lossy(&initial_out).contains("hello-ring") {
            let n = tokio::time::timeout_at(deadline, notifs.recv())
                .await
                .expect("timed out waiting for hello-ring output")
                .expect("notif channel closed");
            if n.method == "shell/output" && n.params["shell_id"] == "s-ring" {
                let raw = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
                initial_out.extend_from_slice(&raw);
            }
        }
        // Drain any remaining prompt output before detaching.
        while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(80), notifs.recv()).await
        {
        }

        // Detach: new output must NOT be sent while detached.
        peer.notify("shell/detach", json!({ "shell_id": "s-ring" }))
            .await
            .unwrap();
        // Give the shell loop a brief moment to process Detach before sending input.
        tokio::time::sleep(Duration::from_millis(50)).await;

        peer.notify(
            "shell/input",
            json!({ "shell_id": "s-ring", "b64": b64_encode(b"echo while-detached\n") }),
        )
        .await
        .unwrap();

        let detached_window = tokio::time::Instant::now() + Duration::from_millis(300);
        while let Ok(Some(n)) = tokio::time::timeout_at(detached_window, notifs.recv()).await {
            if n.method == "shell/output" && n.params["shell_id"] == "s-ring" {
                let raw = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
                panic!(
                    "unexpected shell/output while detached: {:?}",
                    String::from_utf8_lossy(&raw)
                );
            }
        }

        // Attach: replay must contain both hello-ring and while-detached.
        let attach_res = peer
            .request(
                "shell/attach",
                json!({ "shell_id": "s-ring", "cols": 100, "rows": 30 }),
            )
            .await
            .unwrap();
        let replay_bytes = attach_res["replay_bytes"].as_u64().unwrap() as usize;
        assert!(replay_bytes > 0, "expected non-empty replay_bytes");

        let mut replay_out = Vec::new();
        let replay_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while replay_out.len() < replay_bytes {
            let n = tokio::time::timeout_at(replay_deadline, notifs.recv())
                .await
                .expect("timed out waiting for replay output")
                .expect("notif channel closed");
            if n.method == "shell/output" && n.params["shell_id"] == "s-ring" {
                let raw = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
                replay_out.extend_from_slice(&raw);
            }
        }
        let replay_text = String::from_utf8_lossy(&replay_out);
        assert!(
            replay_text.contains("hello-ring"),
            "replay missing hello-ring: {replay_text}"
        );
        assert!(
            replay_text.contains("while-detached"),
            "replay missing while-detached: {replay_text}"
        );

        // Attach to unknown shell_id -> error.
        let err = peer
            .request(
                "shell/attach",
                json!({ "shell_id": "s-missing", "cols": 80, "rows": 24 }),
            )
            .await
            .err()
            .unwrap();
        assert!(
            format!("{err:#}").contains("unknown shell_id"),
            "unexpected attach error: {err:#}"
        );

        peer.request("shell/close", json!({ "shell_id": "s-ring" }))
            .await
            .unwrap();
        task.abort();
    }

    #[test]
    fn worker_log_ring_caps_lines_bytes_and_queries() {
        let log = WorkerLog::new();
        for i in 0..1100 {
            log.push_at(1000 + i as u64, "info", format!("line-{i}"));
        }
        let lines = log.query(None, None);
        assert_eq!(lines.len(), WORKER_LOG_MAX_LINES);
        assert_eq!(lines.first().unwrap().msg, "line-100");
        assert_eq!(lines.last().unwrap().msg, "line-1099");

        // since_ts_ms and limit filtering.
        let since = log.query(Some(2097), None);
        assert_eq!(since.len(), 2);
        assert_eq!(since[0].msg, "line-1098");
        assert_eq!(since[1].msg, "line-1099");

        let limited = log.query(None, Some(3));
        assert_eq!(limited.len(), 3);
        assert_eq!(limited[0].msg, "line-1097");
        assert_eq!(limited[2].msg, "line-1099");

        // Byte cap (256 KiB): 300 messages of ~1 KiB each -> evicted so total <= 256 KiB.
        let byte_log = WorkerLog::new();
        let payload = "x".repeat(1020);
        for i in 0..300 {
            byte_log.push_at(i as u64, "warn", format!("{i:04}{payload}"));
        }
        let kept = byte_log.query(None, None);
        let total_bytes: usize = kept.iter().map(log_line_bytes).sum();
        assert!(
            total_bytes <= WORKER_LOG_MAX_BYTES,
            "total_bytes={total_bytes}"
        );
        assert!(kept.len() < 300);
        assert!(kept.last().unwrap().msg.starts_with("0299"));

        // wlog! records to WorkerLog.
        wlog!(byte_log, "hello {}", 42);
        let tail = byte_log.query(None, Some(1));
        assert_eq!(tail[0].level, "info");
        assert_eq!(tail[0].msg, "hello 42");
    }

    #[tokio::test]
    async fn worker_introspect_logs_processes_and_kill_exec() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoAll);
        cfg.allow_remote_control = true;
        let (peer, task, _rt) = spawn_test_runtime_rt(cfg).await;

        // Start a long exec via fleet/exec_stream.
        let p2 = peer.clone();
        let long_cmd = format!("sleep 20 # {}", "a".repeat(250));
        let exec_fut = tokio::spawn(async move {
            p2.request(
                "fleet/exec_stream",
                json!({ "exec_id": "e-long", "command": long_cmd, "timeout_ms": 30_000 }),
            )
            .await
        });

        // Wait until worker/processes lists the running exec.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let procs = loop {
            let resp = peer.request("worker/processes", json!({})).await.unwrap();
            let list = resp["processes"].as_array().unwrap().clone();
            if !list.is_empty() {
                break list;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for e-long in worker/processes"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        assert_eq!(procs.len(), 1);
        assert_eq!(procs[0]["kind"], "exec");
        assert_eq!(procs[0]["id"], "e-long");
        assert!(procs[0]["started_ms"].as_u64().is_some());
        assert!(procs[0]["pid"].is_null());
        let summary = procs[0]["summary"].as_str().unwrap();
        assert_eq!(summary.chars().count(), PROCESS_SUMMARY_MAX_CHARS);
        assert!(summary.starts_with("sleep 20 # "));

        // worker/logs captured exec start without leaking the command body.
        let logs = peer.request("worker/logs", json!({})).await.unwrap();
        let lines = logs["lines"].as_array().unwrap();
        assert!(lines.iter().any(|l| {
            l["msg"]
                .as_str()
                .is_some_and(|m| m.contains("exec start id=e-long"))
        }));
        assert!(
            lines
                .iter()
                .all(|l| { !l["msg"].as_str().unwrap_or("").contains("aaaaaaaaaa") })
        );

        // Kill exec via worker/kill.
        let kill_res = peer
            .request("worker/kill", json!({ "kind": "exec", "id": "e-long" }))
            .await
            .unwrap();
        assert_eq!(kill_res["killed"], true);

        let exec_res = tokio::time::timeout(Duration::from_secs(5), exec_fut)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(exec_res["status"], "cancelled");

        // Process list is empty now.
        let after = peer.request("worker/processes", json!({})).await.unwrap();
        assert_eq!(after["processes"].as_array().unwrap().len(), 0);

        // Unknown id -> killed: false; invalid kind -> -32602; shell kill without opt-in -> denied.
        let miss = peer
            .request("worker/kill", json!({ "kind": "exec", "id": "missing" }))
            .await
            .unwrap();
        assert_eq!(miss["killed"], false);
        let bad_kind = peer
            .request("worker/kill", json!({ "kind": "bogus", "id": "1" }))
            .await
            .unwrap_err();
        assert!(format!("{bad_kind:#}").contains("-32602"));
        let denied_shell = peer
            .request("worker/kill", json!({ "kind": "shell", "id": "s1" }))
            .await
            .unwrap_err();
        assert!(format!("{denied_shell:#}").contains("remote shell is disabled"));

        task.abort();
    }

    #[cfg(all(unix, feature = "shell-pty"))]
    #[tokio::test]
    async fn worker_introspect_lists_and_kills_shell_with_admin_reason() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        cfg.allow_outside_workspace = true;
        cfg.allow_remote_shell = true;

        let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
        let (worker_stream, peer_stream) = tokio::io::duplex(512 * 1024);
        let (w_read, w_write) = tokio::io::split(worker_stream);
        let (p_read, p_write) = tokio::io::split(peer_stream);
        let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
            RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
        let (peer, _peer_req_rx, mut notifs) =
            RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
        let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
        let rt_clone = Arc::clone(&rt);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    maybe_req = worker_req_rx.recv() => {
                        let Some(req) = maybe_req else { break; };
                        let r = Arc::clone(&rt_clone);
                        tokio::spawn(async move { r.handle_request(req).await; });
                    }
                    maybe_notif = worker_notif_rx.recv() => {
                        let Some(notif) = maybe_notif else { break; };
                        rt_clone.handle_notification(notif).await;
                    }
                }
            }
        });

        let opened = peer
            .request(
                "shell/open",
                json!({ "shell_id": "s-kill", "cols": 80, "rows": 24 }),
            )
            .await
            .unwrap();
        let pid = opened["pid"].as_i64().unwrap();

        let procs = peer.request("worker/processes", json!({})).await.unwrap();
        let list = procs["processes"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["kind"], "shell");
        assert_eq!(list[0]["id"], "s-kill");
        assert_eq!(list[0]["pid"], pid);
        assert_eq!(list[0]["summary"], opened["sandbox"]);

        let kill = peer
            .request("worker/kill", json!({ "kind": "shell", "id": "s-kill" }))
            .await
            .unwrap();
        assert_eq!(kill["killed"], true);

        let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let reason = loop {
            let n = tokio::time::timeout_at(exit_deadline, notifs.recv())
                .await
                .expect("timed out waiting for shell/exit")
                .expect("notif channel closed");
            if n.method == "shell/exit" && n.params["shell_id"] == "s-kill" {
                break n.params["reason"].as_str().map(ToString::to_string);
            }
        };
        assert_eq!(reason.as_deref(), Some("killed by admin"));

        let after = peer.request("worker/processes", json!({})).await.unwrap();
        assert_eq!(after["processes"].as_array().unwrap().len(), 0);
        task.abort();
    }

    #[test]
    fn select_remote_permission_decision_prefers_allow_once_and_never_allow_always() {
        let opt = |id: &str, kind: &str| PermissionOption {
            option_id: id.to_string(),
            name: id.to_string(),
            kind: kind.to_string(),
        };

        // allow -> allow_once preferred even if allow_always or another allow* comes first.
        let opts = vec![
            opt("opt-always", "allow_always"),
            opt("opt-session", "allow_session"),
            opt("opt-once", "allow_once"),
            opt("opt-reject", "reject_once"),
        ];
        match select_remote_permission_decision(true, &opts) {
            PermissionDecision::SelectOption(id) => assert_eq!(id, "opt-once"),
            other => panic!("expected SelectOption(opt-once), got {other:?}"),
        }

        // allow -> fallback to first allow* that is not allow_always.
        let no_once = vec![
            opt("opt-always", "allow_always"),
            opt("opt-session", "allow_session"),
            opt("opt-reject", "reject_once"),
        ];
        match select_remote_permission_decision(true, &no_once) {
            PermissionDecision::SelectOption(id) => assert_eq!(id, "opt-session"),
            other => panic!("expected SelectOption(opt-session), got {other:?}"),
        }

        // allow with only allow_always (and reject) -> Reject (never AllowAlways).
        let only_always = vec![
            opt("opt-always", "allow_always"),
            opt("opt-reject", "reject_once"),
        ];
        assert!(matches!(
            select_remote_permission_decision(true, &only_always),
            PermissionDecision::Reject
        ));

        // deny -> Reject even when allow_once is available.
        assert!(matches!(
            select_remote_permission_decision(false, &opts),
            PermissionDecision::Reject
        ));
    }

    #[test]
    fn worker_sessions_list_filters_cwd_redacts_and_includes_running() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::new(dir.path().join("hist"));
        let ws1 = dir.path().join("ws1");
        let ws2 = dir.path().join("ws2");
        std::fs::create_dir_all(&ws1).unwrap();
        std::fs::create_dir_all(&ws2).unwrap();

        store
            .init_session("sess-ws1", "agy", "Agy", &ws1, Some("gemini-4"))
            .unwrap();
        store
            .append_turn(
                "sess-ws1",
                "user",
                "debug token=sk-0123456789abcdef please",
                Some("gemini-4"),
            )
            .unwrap();
        store
            .init_session("sess-ws2", "claude", "Claude", &ws2, None)
            .unwrap();
        store
            .append_turn("sess-ws2", "user", "other workspace", None)
            .unwrap();

        let running = vec![
            RunningSessionInfo {
                task_id: "t-1".to_string(),
                session_id: "sess-ws1".to_string(),
                started_ms: 1_700_000_000_000,
                summary: "running".to_string(),
                backend: "agy".to_string(),
                model: Some("gemini-4".to_string()),
            },
            RunningSessionInfo {
                task_id: "t-2".to_string(),
                session_id: "sess-live-only".to_string(),
                started_ms: 1_700_000_100_000,
                summary: "live prompt with mht_0123456789abcdef secret".to_string(),
                backend: "claude".to_string(),
                model: None,
            },
        ];

        let listed = list_worker_sessions(&store, &ws1, &running, 50).unwrap();
        let sessions = listed["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(
            sessions
                .iter()
                .all(|s| s["session_id"].as_str() != Some("sess-ws2")),
            "other cwd session should be excluded: {sessions:?}"
        );

        let live_only = sessions
            .iter()
            .find(|s| s["session_id"] == "sess-live-only")
            .unwrap();
        assert_eq!(live_only["active_task_id"], "t-2");
        let live_preview = live_only["preview"].as_str().unwrap();
        assert!(!live_preview.contains("mht_0123456789abcdef"));
        assert!(live_preview.contains("[REDACTED]"));

        let hist_row = sessions
            .iter()
            .find(|s| s["session_id"] == "sess-ws1")
            .unwrap();
        assert_eq!(hist_row["active_task_id"], "t-1");
        assert_eq!(hist_row["turn_count"], 1);
        let hist_preview = hist_row["preview"].as_str().unwrap();
        assert!(!hist_preview.contains("sk-0123456789abcdef"));
        assert!(hist_preview.contains("[REDACTED]"));

        // Limit = 1 returns at most 1 item.
        let one = list_worker_sessions(&store, &ws1, &running, 1).unwrap();
        assert_eq!(one["sessions"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn worker_session_history_sanitizes_redacts_budgets_and_enforces_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::new(dir.path().join("hist"));
        let ws1 = dir.path().join("ws1");
        let ws2 = dir.path().join("ws2");
        std::fs::create_dir_all(&ws1).unwrap();
        std::fs::create_dir_all(&ws2).unwrap();

        // Session in ws2 is denied when queried for ws1.
        store
            .init_session("sess-other", "agy", "Agy", &ws2, None)
            .unwrap();
        let err = get_worker_session_history(&store, &ws1, "sess-other", SESSION_HISTORY_MAX_BYTES)
            .unwrap_err();
        assert_eq!(err.0, ERR_DENIED);

        // Invalid session ids are rejected.
        for bad in ["", ".dot", "a..b", "a/b", &"x".repeat(129)] {
            let err = get_worker_session_history(&store, &ws1, bad, SESSION_HISTORY_MAX_BYTES)
                .unwrap_err();
            assert_eq!(err.0, ERR_INVALID_PARAMS, "bad id `{bad}`");
        }

        // Session in ws1 with secrets and long text.
        store
            .init_session("sess-ok", "agy", "Agy", &ws1, Some("m1"))
            .unwrap();
        store
            .append_entry(
                "sess-ok",
                &HistoryEntry::Turn {
                    role: "user".to_string(),
                    text: format!(
                        "Authorization: Bearer secret_tok_999 {}",
                        "z".repeat(SESSION_HISTORY_ENTRY_MAX_CHARS + 200)
                    ),
                    model: None,
                    ts_secs: 10,
                },
            )
            .unwrap();
        store
            .append_entry(
                "sess-ok",
                &HistoryEntry::Tool {
                    name: "shell".to_string(),
                    summary: "DB_PASSWORD=hunter2 ok".to_string(),
                    is_error: false,
                    ts_secs: 11,
                },
            )
            .unwrap();
        store
            .append_entry(
                "sess-ok",
                &HistoryEntry::Subagent {
                    session_id: "sub-1".to_string(),
                    backend: "claude".to_string(),
                    model: Some("sonnet".to_string()),
                    worker: Some("w1".to_string()),
                    task_summary: "check ghp_0123456789abcdef".to_string(),
                    status: "done".to_string(),
                    ts_secs: 12,
                    role: Some("coder".to_string()),
                },
            )
            .unwrap();

        let full =
            get_worker_session_history(&store, &ws1, "sess-ok", SESSION_HISTORY_MAX_BYTES).unwrap();
        assert_eq!(full["truncated"], false);
        assert_eq!(full["total_entries"], 4);
        let entries = full["entries"].as_array().unwrap();
        assert_eq!(entries[0]["kind"], "meta");
        assert!(entries[0].get("cwd").is_none());
        assert_eq!(entries[1]["kind"], "turn");
        let turn_text = entries[1]["text"].as_str().unwrap();
        assert!(!turn_text.contains("secret_tok_999"));
        assert!(turn_text.contains("Bearer [REDACTED]"));
        assert_eq!(turn_text.chars().count(), SESSION_HISTORY_ENTRY_MAX_CHARS);
        assert_eq!(entries[2]["kind"], "tool");
        assert_eq!(entries[2]["summary"], "DB_PASSWORD=[REDACTED] ok");
        assert_eq!(entries[3]["kind"], "subagent");
        assert_eq!(entries[3]["task_summary"], "check [REDACTED]");
        assert!(entries[3].get("worker").is_none());

        // Budget truncation keeps newest entries that fit.
        let one_entry_budget = serde_json::to_vec(&entries[3]).unwrap().len() + 20;
        let budgeted =
            get_worker_session_history(&store, &ws1, "sess-ok", one_entry_budget).unwrap();
        assert_eq!(budgeted["truncated"], true);
        assert_eq!(budgeted["total_entries"], 4);
        let kept = budgeted["entries"].as_array().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["kind"], "subagent");

        // Oversized history file in worker cwd is refused.
        store
            .init_session("sess-huge", "agy", "Agy", &ws1, None)
            .unwrap();
        let huge_path = store.session_path("sess-huge");
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&huge_path)
            .unwrap();
        f.set_len(SESSION_HISTORY_FILE_MAX_BYTES + 1).unwrap();
        let err = get_worker_session_history(&store, &ws1, "sess-huge", SESSION_HISTORY_MAX_BYTES)
            .unwrap_err();
        assert_eq!(err.0, ERR_INVALID_PARAMS);
        assert!(err.1.contains("history too large"));
    }

    #[tokio::test]
    async fn worker_rpc_sessions_and_execute_resume_validation() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        cfg.persist_history = false;
        let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;

        // Invalid session_id rejected by sessions/history RPC.
        let err = peer
            .request("sessions/history", json!({ "session_id": "../bad" }))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("-32602"));

        // Unknown session returns denied.
        let err = peer
            .request(
                "sessions/history",
                json!({ "session_id": "nonexistent-sess-123" }),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("-32006"));

        // Running task with an active session_id appears in sessions/list.
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        rt.active_tasks.lock().await.insert(
            "t-live".to_string(),
            ActiveTaskEntry {
                cancel_tx,
                started_ms: 1_700_000_500_000,
                summary: "inspect token=mht_0123456789abcdef".to_string(),
                backend: "agy".to_string(),
                model: None,
                session_id: Arc::new(std::sync::Mutex::new(Some("live-sess-1".to_string()))),
            },
        );
        let listed = peer
            .request("sessions/list", json!({ "limit": 10 }))
            .await
            .unwrap();
        let arr = listed["sessions"].as_array().unwrap();
        let row = arr
            .iter()
            .find(|s| s["session_id"] == "live-sess-1")
            .expect("live session listed");
        assert_eq!(row["active_task_id"], "t-live");
        assert!(
            !row["preview"]
                .as_str()
                .unwrap()
                .contains("mht_0123456789abcdef")
        );

        // execute_fleet_task rejects invalid resume_session and missing persist_history.
        let (_ctx, crx) = watch::channel(false);
        let sid_slot = Arc::new(std::sync::Mutex::new(None));
        let bad_params = RunTaskParams {
            task_id: "t-bad".to_string(),
            ticket: "tk".to_string(),
            prompt: "hi".to_string(),
            backend: None,
            model: None,
            reasoning: None,
            timeout_secs: Some(5),
            show_thoughts: false,
            advisor: None,
            resume_session: Some("..".to_string()),
        };
        let (sr, err_msg) =
            execute_fleet_task(&rt, bad_params, crx, Arc::clone(&sid_slot), &mut None).await;
        assert!(sr.is_none());
        assert!(err_msg.unwrap().contains("invalid resume_session id"));

        let (_ctx2, crx2) = watch::channel(false);
        let no_hist_params = RunTaskParams {
            task_id: "t-nohist".to_string(),
            ticket: "tk".to_string(),
            prompt: "hi".to_string(),
            backend: None,
            model: None,
            reasoning: None,
            timeout_secs: Some(5),
            show_thoughts: false,
            advisor: None,
            resume_session: Some("valid-sess-1".to_string()),
        };
        let (sr, err_msg) =
            execute_fleet_task(&rt, no_hist_params, crx2, sid_slot, &mut None).await;
        assert!(sr.is_none());
        assert!(err_msg.unwrap().contains("persist_history"));

        task.abort();
    }

    #[tokio::test]
    async fn files_list_stat_read_and_security_gates() {
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(ws.join("a.txt"), "alpha").unwrap();
        std::fs::write(ws.join("sub/b.bin"), vec![42u8; 300_000]).unwrap();
        std::fs::write(outside.join("secret.txt"), "topsecret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.join("secret.txt"), ws.join("escape_link")).unwrap();

        let cfg = test_worker_config(ws.clone(), PermissionMode::AutoRead);
        let (peer, task) = spawn_test_runtime(cfg).await;

        // List root: dirs first, then files/symlinks by name.
        let root_list = peer
            .request("files/list", json!({ "path": "" }))
            .await
            .unwrap();
        assert_eq!(root_list["path"], "");
        assert_eq!(root_list["truncated"], false);
        let entries = root_list["entries"].as_array().unwrap();
        assert_eq!(entries[0]["name"], "sub");
        assert_eq!(entries[0]["kind"], "dir");
        assert_eq!(entries[1]["name"], "a.txt");
        assert_eq!(entries[1]["kind"], "file");
        assert_eq!(entries[1]["size"], 5);
        #[cfg(unix)]
        {
            assert_eq!(entries[2]["name"], "escape_link");
            assert_eq!(entries[2]["kind"], "symlink");
        }

        // List subdir.
        let sub_list = peer
            .request("files/list", json!({ "path": "sub" }))
            .await
            .unwrap();
        assert_eq!(sub_list["path"], "sub");
        assert_eq!(sub_list["entries"][0]["name"], "b.bin");

        // `..` escape denied.
        let err = peer
            .request("files/list", json!({ "path": "../outside" }))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("escapes workspace root"));

        // Symlink pointing outside denied for stat and read.
        #[cfg(unix)]
        {
            let err = peer
                .request(
                    "files/read",
                    json!({ "path": "escape_link", "offset": 0, "len": 64 }),
                )
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains("escapes workspace root"));
        }

        // Stat file sha256 matches, and dir stat has no sha256.
        let st = peer
            .request("files/stat", json!({ "path": "sub/b.bin" }))
            .await
            .unwrap();
        assert_eq!(st["kind"], "file");
        assert_eq!(st["size"], 300_000);
        let expected_sha = digest_hex(&ring::digest::digest(
            &ring::digest::SHA256,
            &vec![42u8; 300_000],
        ));
        assert_eq!(st["sha256"], expected_sha);

        let dir_st = peer
            .request("files/stat", json!({ "path": "sub" }))
            .await
            .unwrap();
        assert_eq!(dir_st["kind"], "dir");
        assert!(dir_st.get("sha256").is_none());

        // Chunked read reassembles original bytes and reports eof.
        let mut assembled = Vec::new();
        let mut offset = 0u64;
        loop {
            let chunk = peer
                .request(
                    "files/read",
                    json!({ "path": "sub/b.bin", "offset": offset, "len": FILE_CHUNK_BYTES }),
                )
                .await
                .unwrap();
            let data = b64_decode(chunk["b64"].as_str().unwrap()).unwrap();
            assembled.extend_from_slice(&data);
            offset += data.len() as u64;
            if chunk["eof"].as_bool().unwrap() {
                break;
            }
        }
        assert_eq!(assembled, vec![42u8; 300_000]);

        task.abort();

        // allow_tools without `read` denies files/read and files/stat.
        let mut no_read_cfg = test_worker_config(ws, PermissionMode::AutoRead);
        no_read_cfg.allow_tools = Some(vec!["ls".to_string()]);
        let (peer2, task2) = spawn_test_runtime(no_read_cfg).await;
        assert!(
            peer2
                .request("files/list", json!({ "path": "" }))
                .await
                .is_ok()
        );
        let err = peer2
            .request(
                "files/read",
                json!({ "path": "a.txt", "offset": 0, "len": 16 }),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("disabled"));
        let err_stat = peer2
            .request("files/stat", json!({ "path": "a.txt" }))
            .await
            .unwrap_err();
        assert!(format!("{err_stat:#}").contains("disabled"));
        task2.abort();
    }

    #[tokio::test]
    async fn files_write_opt_in_checksum_overwrite_and_offset_checks() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().to_path_buf();

        // Disabled by default.
        let (peer_dis, task_dis) =
            spawn_test_runtime(test_worker_config(ws.clone(), PermissionMode::AutoAll)).await;
        let err = peer_dis
            .request(
                "files/write",
                json!({
                    "upload_id": "u1",
                    "path": "x.txt",
                    "offset": 0,
                    "b64": b64_encode(b"hi"),
                    "final_chunk": true,
                    "sha256": digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hi")),
                }),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("--allow-remote-upload"));
        task_dis.abort();

        // Enabled worker.
        let mut cfg = test_worker_config(ws.clone(), PermissionMode::AutoRead);
        cfg.allow_remote_upload = true;
        let (peer, task) = spawn_test_runtime(cfg).await;

        // Happy path: multi-chunk upload with checksum.
        let part1 = b"hello ";
        let part2 = b"world!";
        let full = b"hello world!";
        let sha = digest_hex(&ring::digest::digest(&ring::digest::SHA256, full));
        let r1 = peer
            .request(
                "files/write",
                json!({
                    "upload_id": "up_ok",
                    "path": "greeting.txt",
                    "offset": 0,
                    "b64": b64_encode(part1),
                    "final_chunk": false,
                    "overwrite": false,
                }),
            )
            .await
            .unwrap();
        assert_eq!(r1["ok"], true);
        let r2 = peer
            .request(
                "files/write",
                json!({
                    "upload_id": "up_ok",
                    "path": "greeting.txt",
                    "offset": part1.len() as u64,
                    "b64": b64_encode(part2),
                    "final_chunk": true,
                    "sha256": sha,
                    "total_size": full.len() as u64,
                    "overwrite": false,
                }),
            )
            .await
            .unwrap();
        assert_eq!(r2["path"], "greeting.txt");
        assert_eq!(r2["size"], full.len() as u64);
        assert_eq!(r2["sha256"], sha);
        assert_eq!(std::fs::read(ws.join("greeting.txt")).unwrap(), full);

        // overwrite=false refuses existing target.
        let err = peer
            .request(
                "files/write",
                json!({
                    "upload_id": "up_exists",
                    "path": "greeting.txt",
                    "offset": 0,
                    "b64": b64_encode(b"new"),
                    "final_chunk": true,
                    "sha256": digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"new")),
                    "overwrite": false,
                }),
            )
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("target exists"), "{msg}");
        assert!(
            msg.contains("-32009"),
            "target-exists must use ERR_TARGET_EXISTS: {msg}"
        );

        // Checksum mismatch deletes temp file and creates no target file.
        let err = peer
            .request(
                "files/write",
                json!({
                    "upload_id": "up_badsha",
                    "path": "bad.txt",
                    "offset": 0,
                    "b64": b64_encode(b"payload"),
                    "final_chunk": true,
                    "sha256": "0".repeat(64),
                    "overwrite": false,
                }),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("checksum mismatch"));
        assert!(!ws.join("bad.txt").exists());
        assert!(!ws.join(".bad.txt.mh-upload-up_badsha").exists());

        // Wrong offset rejected and aborts upload.
        peer.request(
            "files/write",
            json!({
                "upload_id": "up_off",
                "path": "off.txt",
                "offset": 0,
                "b64": b64_encode(b"abc"),
                "final_chunk": false,
            }),
        )
        .await
        .unwrap();
        assert!(ws.join(".off.txt.mh-upload-up_off").exists());
        let err = peer
            .request(
                "files/write",
                json!({
                    "upload_id": "up_off",
                    "path": "off.txt",
                    "offset": 99,
                    "b64": b64_encode(b"def"),
                    "final_chunk": true,
                    "sha256": digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"abcdef")),
                }),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("unexpected offset"));
        assert!(!ws.join("off.txt").exists());
        assert!(!ws.join(".off.txt.mh-upload-up_off").exists());

        task.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn files_write_mkdir_mode_preserve_and_target_exists_code() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().to_path_buf();
        let mut cfg = test_worker_config(ws.clone(), PermissionMode::AutoRead);
        cfg.allow_remote_upload = true;
        let (peer, task) = spawn_test_runtime(cfg).await;

        let upload = |path: &'static str,
                      upload_id: &'static str,
                      data: &'static [u8],
                      overwrite: bool,
                      mkdir: bool,
                      mode: Option<u32>| {
            let sha = digest_hex(&ring::digest::digest(&ring::digest::SHA256, data));
            let peer = peer.clone();
            async move {
                let mut params = json!({
                    "upload_id": upload_id,
                    "path": path,
                    "offset": 0,
                    "b64": b64_encode(data),
                    "final_chunk": true,
                    "sha256": sha,
                    "total_size": data.len() as u64,
                    "overwrite": overwrite,
                    "mkdir": mkdir,
                });
                if let Some(mode) = mode {
                    params["mode"] = json!(mode);
                }
                peer.request("files/write", params).await
            }
        };

        // --mkdir creates missing parent directories inside the workspace.
        let target = ws.join("nested/deep/new.txt");
        upload(
            "nested/deep/new.txt",
            "up_mkdir",
            b"nested",
            false,
            true,
            Some(0o640),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"nested");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );

        // Existing target without --overwrite uses the dedicated target-exists code.
        let err = upload(
            "nested/deep/new.txt",
            "up_exists2",
            b"replacement",
            false,
            true,
            None,
        )
        .await
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("-32009"), "{msg}");
        assert!(msg.contains("target exists"), "{msg}");

        // Overwriting without --mode preserves the existing file's permissions.
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o604)).unwrap();
        upload(
            "nested/deep/new.txt",
            "up_preserve",
            b"preserved",
            true,
            true,
            None,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"preserved");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o604
        );

        // An explicit --mode overrides the existing permissions.
        upload(
            "nested/deep/new.txt",
            "up_mode",
            b"explicit",
            true,
            true,
            Some(0o600),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );

        task.abort();
    }

    async fn spawn_test_runtime_with_peer_requests(
        cfg: WorkerConfig,
    ) -> (
        RpcClient,
        mpsc::UnboundedReceiver<IncomingRequest>,
        tokio::task::JoinHandle<()>,
        Arc<WorkerRuntime>,
    ) {
        let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
        let (worker_stream, peer_stream) = tokio::io::duplex(64 * 1024);
        let (w_read, w_write) = tokio::io::split(worker_stream);
        let (p_read, p_write) = tokio::io::split(peer_stream);
        let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
            RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
        let (peer_rpc, peer_req_rx, _peer_notif_rx) =
            RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
        let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
        let rt_out = Arc::clone(&rt);
        let loop_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    maybe_req = worker_req_rx.recv() => {
                        let Some(req) = maybe_req else { break; };
                        let r = Arc::clone(&rt);
                        tokio::spawn(async move { r.handle_request(req).await });
                    }
                    maybe_notif = worker_notif_rx.recv() => {
                        let Some(notif) = maybe_notif else { break; };
                        rt.handle_notification(notif).await;
                    }
                }
            }
        });
        (peer_rpc, peer_req_rx, loop_task, rt_out)
    }

    #[tokio::test]
    async fn configure_rejects_unmanaged_and_enforces_permission_ceiling() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        assert!(!cfg.managed);
        let (peer, task, _rt) = spawn_test_runtime_rt(cfg).await;
        let err = peer
            .request("worker/configure", json!({ "permission": "ask" }))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("not managed"), "{err:#}");
        task.abort();

        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        cfg.managed = true;
        cfg.max_permission = PermissionMode::AutoRead;
        cfg.managed_config_file = Some(dir.path().join("worker-managed.json"));
        let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
        let err = peer
            .request("worker/configure", json!({ "permission": "auto-all" }))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("exceeds"), "{err:#}");
        assert_eq!(rt.permission_mode().await, PermissionMode::AutoRead);
        // A change at/below the ceiling is accepted.
        let res = peer
            .request(
                "worker/configure",
                json!({ "permission": "auto-read", "max_tasks": 2 }),
            )
            .await
            .unwrap();
        assert_eq!(res["permission"], "auto-read");
        assert_eq!(res["max_tasks"], 2);
        task.abort();
    }

    #[tokio::test]
    async fn configure_persists_runtime_settings_with_0600() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("state").join("worker-managed.json");
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        cfg.managed = true;
        cfg.max_permission = PermissionMode::AutoAll;
        cfg.managed_config_file = Some(config_path.clone());
        let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
        let res = peer
            .request(
                "worker/configure",
                json!({
                    "permission": "ask",
                    "allow_remote_shell": true,
                    "allow_remote_upload": true,
                    "allow_remote_control": true,
                    "max_tasks": 3,
                    "tags": ["ci", "edge"]
                }),
            )
            .await
            .unwrap();
        assert_eq!(res["permission"], "ask");
        assert_eq!(res["max_permission"], "auto-all");
        assert_eq!(res["tags"], json!(["ci", "edge"]));
        assert_eq!(rt.permission_mode().await, PermissionMode::Ask);
        let settings = rt.settings_snapshot();
        assert!(settings.allow_remote_shell && settings.allow_remote_upload);
        assert_eq!(settings.max_tasks, 3);

        let persisted = load_managed_settings(&config_path).unwrap().unwrap();
        assert_eq!(persisted.permission, PermissionMode::Ask);
        assert_eq!(persisted.tags, vec!["ci", "edge"]);
        assert_eq!(persisted.max_tasks, 3);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&config_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        task.abort();
    }

    #[tokio::test]
    async fn ask_mode_exec_routes_to_remote_approval() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::Ask);
        cfg.approval_timeout_secs = crate::fleet::proto::APPROVAL_MIN_TIMEOUT_SECS;
        let (peer, mut peer_rx, task, _rt) = spawn_test_runtime_with_peer_requests(cfg).await;
        let approvals = tokio::spawn(async move {
            while let Some(req) = peer_rx.recv().await {
                if req.method == "fleet/permission_request" {
                    let task_id = req.params["task_id"].as_str().unwrap_or_default();
                    assert!(task_id.starts_with("exec:"), "{task_id}");
                    assert_eq!(req.params["kind"], "exec");
                    let _ = req
                        .responder
                        .ok(json!({ "decision": "allow", "approval_id": "ap-test" }))
                        .await;
                    return;
                }
            }
        });
        let res = peer
            .request(
                "fleet/exec_stream",
                json!({ "exec_id": "e-ask", "command": "echo approved" }),
            )
            .await
            .unwrap();
        assert_eq!(res["status"], "ok");
        tokio::time::timeout(Duration::from_secs(2), approvals)
            .await
            .unwrap()
            .unwrap();
        task.abort();
    }

    #[tokio::test]
    async fn exec_approval_times_out_to_deny() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::Ask);
        let (peer, mut peer_rx, task, _rt) = spawn_test_runtime_with_peer_requests(cfg).await;
        // Hold the request without answering so the client-side timeout fires.
        let holder = tokio::spawn(async move {
            if let Some(req) = peer_rx.recv().await {
                tokio::time::sleep(Duration::from_millis(400)).await;
                drop(req);
            }
        });
        let approved = WorkerRuntime::request_remote_exec_approval_with_timeout(
            &peer,
            "exec:timeout".to_string(),
            "exec: sleep".to_string(),
            "sleep 1".to_string(),
            crate::fleet::proto::APPROVAL_MIN_TIMEOUT_SECS,
            Duration::from_millis(100),
        )
        .await;
        assert!(!approved, "approval must default to deny on timeout");
        let _ = tokio::time::timeout(Duration::from_secs(2), holder).await;
        task.abort();
    }

    fn private_write(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
        set_private_mode(path).unwrap();
    }

    /// Workspace + out-of-workspace policy state; permissive U3 flags so only the policy gates.
    fn policy_config(
        policy: &str,
    ) -> (tempfile::TempDir, tempfile::TempDir, WorkerConfig, PathBuf) {
        let work = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("pub")).unwrap();
        std::fs::write(root.join("pub/a.txt"), "hello").unwrap();
        std::fs::write(root.join("pub/secret.txt"), "s3cret").unwrap();
        std::fs::write(root.join("other.txt"), "other").unwrap();
        let policy_path = state.path().join("policy.toml");
        private_write(
            &policy_path,
            &policy.replace("ROOT", root.to_str().unwrap()),
        );
        let mut cfg = test_worker_config(root.clone(), PermissionMode::AutoAll);
        cfg.allow_remote_upload = true;
        cfg.allow_remote_shell = true;
        cfg.policy_file = Some(policy_path);
        cfg.audit_log_file = Some(state.path().join("audit.jsonl"));
        cfg.identity_file = Some(state.path().join("identity.json"));
        (work, state, cfg, root)
    }

    const BASE_POLICY: &str = r#"
serial = 1
max_lease_ttl_secs = 60
[paths]
read = ["ROOT/pub", "ROOT/pub/**"]
write = ["ROOT/pub/**"]
deny = ["**/secret.txt"]
[actions.greet]
capability = "demo.greet"
argv = ["/usr/bin/printf", "%s", "{who}"]
params.who = { type = "string" }
[actions.guarded]
capability = "demo.guarded"
argv = ["/usr/bin/true"]
"#;

    fn test_lease(id: &str, task: &str, capability: &str) -> Value {
        let now = now_ms() / 1000;
        json!({
            "lease_id": id, "task_id": task, "principal": "user:alice",
            "worker_id": "test-worker", "capability": capability,
            "issued_at": now, "expires_at": now + 600,
        })
    }

    async fn rpc_err(peer: &RpcClient, method: &str, params: Value) -> String {
        match peer.request(method, params).await {
            Ok(v) => panic!("{method} unexpectedly succeeded: {v}"),
            Err(err) => format!("{err:#}"),
        }
    }

    #[tokio::test]
    async fn policy_denies_free_access_and_gates_paths_with_leases() {
        let (_work, state, cfg, _root) = policy_config(BASE_POLICY);
        let (peer, task, _rt) = spawn_test_runtime_rt(cfg).await;

        // Free exec / shell stay closed even with permission auto-all, and no lease helps.
        let exec = json!({ "exec_id": "e1", "command": "id" });
        assert!(
            rpc_err(&peer, "fleet/exec_stream", exec)
                .await
                .contains("allow_free_exec")
        );
        let shell = json!({ "shell_id": "s1", "cols": 80, "rows": 24 });
        assert!(
            rpc_err(&peer, "shell/open", shell)
                .await
                .contains("allow_free_shell")
        );
        let err = rpc_err(&peer, "worker/lease_grant", test_lease("x", "t", "shell")).await;
        assert!(err.contains("exceeds"), "{err}");
        let tool = json!({ "name": "shell", "arguments": { "command": "id" } });
        assert!(
            rpc_err(&peer, "harness/tool_call", tool)
                .await
                .contains("allow_free_exec")
        );
        let search = json!({ "name": "search", "arguments": { "query": "s3cret" } });
        rpc_err(&peer, "harness/tool_call", search).await;
        rpc_err(&peer, "sessions/list", json!({})).await;

        // U3 cannot lift the ceiling.
        let mut managed = test_worker_config(_work.path().to_path_buf(), PermissionMode::AutoRead);
        managed.policy_file = Some(state.path().join("policy.toml"));
        managed.audit_log_file = Some(state.path().join("audit2.jsonl"));
        managed.managed = true;
        managed.max_permission = PermissionMode::AutoAll;
        managed.managed_config_file = Some(state.path().join("managed.json"));
        let (mpeer, mtask, _mrt) = spawn_test_runtime_rt(managed).await;
        for change in [
            json!({ "permission": "auto-all" }),
            json!({ "allow_remote_shell": true }),
        ] {
            let err = rpc_err(&mpeer, "worker/configure", change).await;
            assert!(err.contains("ceiling"), "{err}");
        }
        mtask.abort();

        // Path allowed by policy, but still needs a lease.
        let read = json!({ "path": "pub/a.txt", "offset": 0, "len": 100 });
        assert!(
            rpc_err(&peer, "files/read", read.clone())
                .await
                .contains("no active lease")
        );
        peer.request("worker/lease_grant", test_lease("r1", "t1", "files.read"))
            .await
            .unwrap();
        assert_eq!(
            peer.request("files/read", read.clone()).await.unwrap()["size"],
            5
        );
        // Intersection: a lease never widens [paths]; deny wins.
        for path in ["other.txt", "pub/secret.txt", "pub/../other.txt"] {
            let err = rpc_err(
                &peer,
                "files/read",
                json!({ "path": path, "offset": 0, "len": 10 }),
            )
            .await;
            assert!(err.contains("not allowed"), "{path}: {err}");
        }
        let listing = peer
            .request("files/list", json!({ "path": "pub" }))
            .await
            .unwrap();
        assert!(listing.to_string().contains("a.txt"));
        assert!(!listing.to_string().contains("secret"));
        // A wrong owner cannot use it.
        let mut stolen = read.clone();
        stolen["lease"] = json!({ "task_id": "t1", "principal": "user:eve", "lease_id": "r1" });
        rpc_err(&peer, "files/read", stolen).await;

        let ended = peer
            .request("worker/task_ended", json!({ "task_id": "t1" }))
            .await
            .unwrap();
        assert_eq!(ended["revoked"], 1);
        assert!(
            rpc_err(&peer, "files/read", read)
                .await
                .contains("no active lease")
        );

        let (entries, _) =
            harness_core::lease::verify_chain(&state.path().join("audit.jsonl")).unwrap();
        assert!(entries > 5);
        let log = std::fs::read_to_string(state.path().join("audit.jsonl")).unwrap();
        for event in [
            "policy_applied",
            "lease_granted",
            "lease_used",
            "lease_denied",
            "lease_revoked",
        ] {
            assert!(log.contains(event), "missing {event}");
        }
        task.abort();
    }

    #[tokio::test]
    async fn named_actions_leases_revocation_and_disconnect() {
        let policy = BASE_POLICY.replace(
            "serial = 1",
            "serial = 1\nallow_free_exec = true\nrequire_lease = [\"shell\", \"action:guarded\"]",
        );
        let (_work, _state, cfg, _root) = policy_config(&policy);
        let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;

        let out = peer
            .request(
                "worker/action",
                json!({ "action": "greet", "params": { "who": "bob" } }),
            )
            .await
            .unwrap();
        assert_eq!(out["stdout"], "bob");
        let bad = json!({ "action": "greet", "params": { "who": "--help" } });
        assert!(
            rpc_err(&peer, "worker/action", bad)
                .await
                .contains("leading")
        );
        rpc_err(&peer, "worker/action", json!({ "action": "rm" })).await;

        let guarded = json!({ "action": "guarded" });
        assert!(
            rpc_err(&peer, "worker/action", guarded.clone())
                .await
                .contains("lease reference")
        );
        let mut lease = test_lease("a1", "t1", "action:guarded");
        lease["max_uses"] = json!(1);
        peer.request("worker/lease_grant", lease).await.unwrap();
        let mut with_ref = guarded.clone();
        with_ref["lease"] = json!({ "task_id": "t1", "principal": "user:alice", "lease_id": "a1" });
        assert_eq!(
            peer.request("worker/action", with_ref.clone())
                .await
                .unwrap()["exit_code"],
            0
        );
        rpc_err(&peer, "worker/action", with_ref).await; // max_uses exhausted

        // A running exec is cancelled when its lease is revoked.
        peer.request("worker/lease_grant", test_lease("s1", "t2", "shell"))
            .await
            .unwrap();
        let running = {
            let peer = peer.clone();
            tokio::spawn(async move {
                peer.request(
                    "fleet/exec_stream",
                    json!({ "exec_id": "long", "command": "sleep 20" }),
                )
                .await
            })
        };
        for _ in 0..100 {
            if rt.active_execs.lock().await.contains_key("long") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let revoked = peer
            .request("worker/lease_revoke", json!({ "lease_id": "s1" }))
            .await
            .unwrap();
        assert_eq!(revoked["revoked"], true);
        let done = tokio::time::timeout(Duration::from_secs(10), running)
            .await
            .expect("exec must stop")
            .unwrap()
            .unwrap();
        assert_eq!(done["status"], "cancelled");

        // Reusing an id that already finished is still tied to the newer lease.
        peer.request("worker/lease_grant", test_lease("s3", "t4", "shell"))
            .await
            .unwrap();
        peer.request(
            "fleet/exec_stream",
            json!({ "exec_id": "re", "command": "true" }),
        )
        .await
        .unwrap();
        peer.request("worker/lease_grant", test_lease("s4", "t5", "shell"))
            .await
            .unwrap();
        peer.request("worker/lease_revoke", json!({ "lease_id": "s3" }))
            .await
            .unwrap();
        peer.request(
            "fleet/exec_stream",
            json!({ "exec_id": "re", "command": "true" }),
        )
        .await
        .unwrap();
        let held = rt.lease_state_has_exec_lease("re", "s4");
        assert!(held, "the newer lease must be tracked");
        peer.request("worker/lease_revoke", json!({ "lease_id": "s4" }))
            .await
            .unwrap();

        // Disconnect drops every lease.
        peer.request("worker/lease_grant", test_lease("s2", "t3", "shell"))
            .await
            .unwrap();
        rt.cancel_all_and_drain(Duration::from_secs(1)).await;
        let err = rpc_err(
            &peer,
            "fleet/exec_stream",
            json!({ "exec_id": "e2", "command": "true" }),
        )
        .await;
        assert!(err.contains("no active lease"), "{err}");
        task.abort();
    }

    #[tokio::test]
    async fn signed_policy_updates_only() {
        let (_work, state, mut cfg, _root) = policy_config(BASE_POLICY);
        let keys = state.path().join("keys");
        std::fs::create_dir(&keys).unwrap();
        let (pkcs8, public) = generate_ed25519_keypair().unwrap();
        private_write(&keys.join("ops.pub"), &b64_encode(&public));
        cfg.policy_keys_dir = Some(keys);
        let policy_path = cfg.policy_file.clone().unwrap();
        let (peer, task, _rt) = spawn_test_runtime_rt(cfg).await;
        peer.request("worker/lease_grant", test_lease("r1", "t1", "files.read"))
            .await
            .unwrap();

        let new_policy = "serial = 2\n";
        rpc_err(
            &peer,
            "worker/policy_update",
            json!({ "payload": b64_encode(new_policy.as_bytes()) }),
        )
        .await;
        let envelope = harness_core::policy::sign_policy_envelope(
            &pkcs8,
            "ops",
            "test-worker",
            new_policy,
            now_ms() / 1000,
            600,
        )
        .unwrap();
        let envelope = serde_json::to_value(envelope).unwrap();
        let applied = peer
            .request("worker/policy_update", envelope.clone())
            .await
            .unwrap();
        assert_eq!(applied["serial"], 2);
        assert_eq!(std::fs::read_to_string(&policy_path).unwrap(), new_policy);
        let err = rpc_err(&peer, "worker/policy_update", envelope).await;
        assert!(err.contains("replay"), "{err}");
        // The new policy is in force and old leases are gone.
        rpc_err(
            &peer,
            "files/read",
            json!({ "path": "pub/a.txt", "offset": 0, "len": 5 }),
        )
        .await;
        rpc_err(
            &peer,
            "worker/action",
            json!({ "action": "greet", "params": { "who": "x" } }),
        )
        .await;
        let log = std::fs::read_to_string(state.path().join("audit.jsonl")).unwrap();
        assert!(log.contains("policy_rejected"));
        task.abort();
    }

    #[tokio::test]
    async fn without_policy_actions_and_leases_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoAll);
        let (peer, task) = spawn_test_runtime(cfg).await;
        rpc_err(&peer, "worker/action", json!({ "action": "x" })).await;
        rpc_err(&peer, "worker/lease_grant", test_lease("l", "t", "shell")).await;
        rpc_err(&peer, "worker/policy_update", json!({})).await;
        task.abort();
    }

    #[test]
    fn advertised_tools_defaults_to_worker_toolset() {
        let cfg = test_worker_config(PathBuf::from("."), PermissionMode::AutoRead);
        let tools = advertised_tools(&cfg);
        let mut expected = vec![
            "ls".to_string(),
            "read".to_string(),
            "edit".to_string(),
            "shell".to_string(),
            "search".to_string(),
        ];
        if cfg!(feature = "acp") {
            expected.push("subagent".to_string());
        }
        assert_eq!(tools, expected);
        assert!(!tools.iter().any(|t| t == "fleet"));
    }

    #[test]
    fn advertised_tools_respects_explicit_allow_tools() {
        let mut cfg = test_worker_config(PathBuf::from("."), PermissionMode::AutoRead);
        cfg.allow_tools = Some(vec!["read".to_string(), "ls".to_string()]);
        assert_eq!(
            advertised_tools(&cfg),
            vec!["ls".to_string(), "read".to_string()]
        );
    }

    #[tokio::test]
    async fn default_worker_rejects_fleet_tool_call() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoAll);
        let (peer, task) = spawn_test_runtime(cfg).await;
        let denied = peer
            .request(
                "harness/tool_call",
                json!({
                    "name": "fleet",
                    "arguments": {}
                }),
            )
            .await
            .unwrap();
        assert_eq!(denied["isError"], true);
        assert_eq!(denied["output"], "tool 'fleet' is disabled on this worker");
        task.abort();
    }
}
