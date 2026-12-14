//! Append-only, persistent audit log for fleet / admin actions (TODO F1).
//!
//! Every security-relevant action (authentication, connections, fleet exec/tool/prompt/cancel,
//! token management, admin logins, admin agent prompts and approvals) is written as one JSON
//! object per line to `audit.jsonl`. The file is size-rotated (`audit.jsonl.1` .. `.N`), opened
//! with `0600` permissions on Unix, and the most recent records are also kept in an in-memory
//! ring buffer so the admin API can serve them without re-reading the file.
//!
//! Secrets are never logged: callers pass only token ids/names, and long free-text fields such
//! as prompts are truncated by [`truncate_detail`].

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default maximum size of the active audit file before rotation (10 MiB).
pub const DEFAULT_AUDIT_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Default number of rotated files kept (`audit.jsonl.1` .. `audit.jsonl.5`).
pub const DEFAULT_AUDIT_KEEP_FILES: usize = 5;
/// Number of recent records kept in memory for the admin API.
pub const AUDIT_RING_CAPACITY: usize = 2000;
/// Maximum characters kept for free-text detail fields (prompts, commands).
pub const AUDIT_TEXT_MAX_CHARS: usize = 2000;

/// Individually recorded denials per peer IP per window before coalescing kicks in.
pub const DENIAL_BURST_LIMIT: u32 = 5;
/// Length of the denial coalescing window.
pub const DENIAL_WINDOW: Duration = Duration::from_secs(60);
/// Maximum number of peer IPs tracked by the denial coalescer.
pub const DENIAL_MAX_TRACKED_IPS: usize = 4096;

/// Outcome of an audited action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditOutcome {
    Ok,
    Error,
    Denied,
}

/// Who performed an audited action.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditActor {
    /// Token id (`tok_…`, `cli:…`, `internal:…`); old records may carry the historical
    /// `admin-web` label from retired cookie sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_name: Option<String>,
    /// Role / channel: `worker`, `client`, `ctl`, `admin_web` (Admin HTTP API requests; legacy label), `admin_agent`, `system`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    /// Admin-panel privilege level (`viewer`, `operator`, `admin`) for `admin_*` actors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_level: Option<String>,
}

impl AuditActor {
    pub fn admin_level(mut self, level: impl Into<String>) -> Self {
        self.admin_level = Some(level.into());
        self
    }

    pub fn new(role: impl Into<String>) -> Self {
        Self {
            role: Some(role.into()),
            ..Self::default()
        }
    }

    pub fn token(mut self, id: impl Into<String>, name: impl Into<String>) -> Self {
        self.token_id = Some(id.into());
        self.token_name = Some(name.into());
        self
    }

    pub fn peer(mut self, peer: SocketAddr) -> Self {
        self.peer = Some(peer.to_string());
        self
    }

    pub fn peer_str(mut self, peer: impl Into<String>) -> Self {
        self.peer = Some(peer.into());
        self
    }

    pub fn system() -> Self {
        Self::new("system")
    }
}

/// One audit log line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditRecord {
    /// Monotonic sequence number within this server process (resumes after restart).
    pub seq: u64,
    /// Unix timestamp in milliseconds.
    pub ts_ms: u64,
    /// Dotted action name, e.g. `fleet.exec`, `token.revoke`, `admin.login`.
    pub action: String,
    pub outcome: AuditOutcome,
    pub actor: AuditActor,
    /// Primary target: worker selector / worker id / token id / conn id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub detail: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Query filter for [`AuditLog::recent`].
#[derive(Debug, Clone, Default)]
pub struct AuditQuery {
    pub limit: usize,
    /// Only records whose action starts with this prefix (e.g. `fleet.` or `token.`).
    pub action_prefix: Option<String>,
    /// Only records whose actor token id, token name or target contains this text.
    pub contains: Option<String>,
    pub outcome: Option<AuditOutcome>,
    /// Only records with `seq < before_seq` (pagination, newest first).
    pub before_seq: Option<u64>,
}

struct FileSink {
    path: PathBuf,
    file: Option<File>,
    size: u64,
    max_bytes: u64,
    keep_files: usize,
}

struct AuditInner {
    seq: u64,
    ring: VecDeque<AuditRecord>,
    sink: Option<FileSink>,
    write_errors: u64,
}

/// Summary of denials that were suppressed for one peer IP in one window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuppressedDenials {
    /// Normalized key (IPv4, or IPv6 /64 prefix); unspecified for the global summary.
    pub ip: IpAddr,
    /// True for the global-budget summary (not tied to one key).
    pub global: bool,
    pub roles: Vec<String>,
    pub count: u64,
}

struct DenialEntry {
    window_start: Instant,
    /// Denials seen in the current window (recorded + suppressed).
    seen: u32,
    roles: BTreeSet<String>,
}

/// Per-IP rate limiter for unauthenticated denial records (bounded, time injected by caller).
///
/// The first `limit` denials per IP per `window` are recorded normally; further ones are
/// counted and later reported as a single [`SuppressedDenials`] summary.
pub struct DenialCoalescer {
    limit: u32,
    window: Duration,
    max_entries: usize,
    map: HashMap<IpAddr, DenialEntry>,
    global_limit: u32,
    global_window_start: Option<Instant>,
    /// Individually recorded denials in the current global window.
    global_recorded: u32,
    /// Denials suppressed by the global budget in the current global window.
    global_suppressed: u64,
}

/// Maximum individually recorded denials per window across all keys.
pub const DENIAL_GLOBAL_LIMIT: u32 = 60;

/// Normalizes a peer address into a coalescing key: IPv4 as-is, IPv4-mapped IPv6 as IPv4,
/// other IPv6 masked to its /64 prefix.
pub fn denial_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let masked = u128::from(v6) & !0u128 << 64;
                IpAddr::V6(masked.into())
            }
        },
    }
}

/// Result of [`DenialCoalescer::observe`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DenialDecision {
    /// Whether this denial should be recorded individually.
    pub record: bool,
    /// Summaries of suppressed denials from windows that just ended.
    pub suppressed: Vec<SuppressedDenials>,
}

impl DenialCoalescer {
    pub fn new(limit: u32, window: Duration, max_entries: usize) -> Self {
        Self {
            limit,
            window,
            max_entries: max_entries.max(1),
            map: HashMap::new(),
            global_limit: DENIAL_GLOBAL_LIMIT,
            global_window_start: None,
            global_recorded: 0,
            global_suppressed: 0,
        }
    }

    /// Overrides the global per-window budget.
    pub fn with_global_limit(mut self, limit: u32) -> Self {
        self.global_limit = limit;
        self
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    /// Number of tracked IPs.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    fn summary(&self, ip: IpAddr, e: &DenialEntry) -> Option<SuppressedDenials> {
        (e.seen > self.limit).then(|| SuppressedDenials {
            ip,
            global: false,
            roles: e.roles.iter().cloned().collect(),
            count: u64::from(e.seen - self.limit),
        })
    }

    /// Registers one denial from `ip` (acting as `role`) at time `now`.
    pub fn observe(&mut self, ip: IpAddr, role: &str, now: Instant) -> DenialDecision {
        let ip = denial_key(ip);
        let mut suppressed = Vec::new();
        match self.global_window_start {
            Some(start) if now.saturating_duration_since(start) >= self.window => {
                if self.global_suppressed > 0 {
                    suppressed.push(SuppressedDenials {
                        ip: IpAddr::from([0, 0, 0, 0]),
                        global: true,
                        roles: Vec::new(),
                        count: self.global_suppressed,
                    });
                }
                self.global_window_start = Some(now);
                self.global_recorded = 0;
                self.global_suppressed = 0;
            }
            None => self.global_window_start = Some(now),
            _ => {}
        }
        if let Some(e) = self.map.get(&ip)
            && now.saturating_duration_since(e.window_start) >= self.window
        {
            suppressed.extend(self.summary(ip, e));
            self.map.remove(&ip);
        }
        if !self.map.contains_key(&ip) && self.map.len() >= self.max_entries {
            let window = self.window;
            let expired: Vec<IpAddr> = self
                .map
                .iter()
                .filter(|(_, e)| now.saturating_duration_since(e.window_start) >= window)
                .map(|(k, _)| *k)
                .collect();
            for k in expired {
                if let Some(e) = self.map.remove(&k) {
                    suppressed.extend(self.summary(k, &e));
                }
            }
            if self.map.len() >= self.max_entries
                && let Some(oldest) = self
                    .map
                    .iter()
                    .min_by_key(|(_, e)| e.window_start)
                    .map(|(k, _)| *k)
                && let Some(e) = self.map.remove(&oldest)
            {
                suppressed.extend(self.summary(oldest, &e));
            }
        }
        let e = self.map.entry(ip).or_insert_with(|| DenialEntry {
            window_start: now,
            seen: 0,
            roles: BTreeSet::new(),
        });
        e.seen = e.seen.saturating_add(1);
        e.roles.insert(role.to_string());
        let mut record = e.seen <= self.limit;
        if record {
            if self.global_recorded >= self.global_limit {
                // Do not consume the per-key budget for globally suppressed denials.
                e.seen -= 1;
                self.global_suppressed += 1;
                record = false;
            } else {
                self.global_recorded += 1;
            }
        }
        DenialDecision { record, suppressed }
    }
}

/// Thread-safe audit log. Cheap to share via `Arc`.
pub struct AuditLog {
    inner: Mutex<AuditInner>,
    denials: Mutex<DenialCoalescer>,
}

impl std::fmt::Debug for AuditLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditLog")
            .field("path", &self.path())
            .finish()
    }
}

impl AuditLog {
    /// In-memory only audit log (no persistence). Used by tests and when disabled.
    pub fn memory() -> Self {
        Self {
            inner: Mutex::new(AuditInner {
                seq: 0,
                ring: VecDeque::new(),
                sink: None,
                write_errors: 0,
            }),
            denials: Mutex::new(default_coalescer()),
        }
    }

    /// Opens (or creates) a persistent audit log at `path` with default rotation settings.
    pub fn open(path: impl Into<PathBuf>) -> anyhow::Result<Self> {
        Self::open_with(path, DEFAULT_AUDIT_MAX_BYTES, DEFAULT_AUDIT_KEEP_FILES)
    }

    /// Opens a persistent audit log with explicit rotation settings.
    pub fn open_with(
        path: impl Into<PathBuf>,
        max_bytes: u64,
        keep_files: usize,
    ) -> anyhow::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| {
                anyhow::anyhow!("failed to create audit log dir `{}`: {e}", parent.display())
            })?;
        }
        let ring = load_tail(&path, AUDIT_RING_CAPACITY);
        let seq = ring.back().map(|r| r.seq).unwrap_or(0);
        let file = open_append(&path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            inner: Mutex::new(AuditInner {
                seq,
                ring,
                sink: Some(FileSink {
                    path,
                    file: Some(file),
                    size,
                    max_bytes: max_bytes.max(1024),
                    keep_files,
                }),
                write_errors: 0,
            }),
            denials: Mutex::new(default_coalescer()),
        })
    }

    /// Overrides the unauthenticated-denial coalescing parameters (mainly for tests).
    pub fn set_denial_coalescing(&self, limit: u32, window: Duration) {
        *self.denials.lock().expect("audit denial lock poisoned") =
            DenialCoalescer::new(limit, window, DENIAL_MAX_TRACKED_IPS);
    }

    /// Deletes rotated files (`<path>.N`) last written more than `max_age` ago; returns how many.
    pub fn prune_rotated(&self, max_age: Duration) -> usize {
        let inner = self.inner.lock().expect("audit lock poisoned");
        let Some(sink) = inner.sink.as_ref() else {
            return 0;
        };
        (1..=sink.keep_files)
            .map(|n| rotated_path(&sink.path, n))
            .filter(|p| {
                std::fs::metadata(p)
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > max_age))
                    && std::fs::remove_file(p).is_ok()
            })
            .count()
    }

    /// Path of the active audit file, if persistent.
    pub fn path(&self) -> Option<PathBuf> {
        let inner = self.inner.lock().expect("audit lock poisoned");
        inner.sink.as_ref().map(|s| s.path.clone())
    }

    /// Number of failed file writes since startup (records are still kept in memory).
    pub fn write_errors(&self) -> u64 {
        self.inner.lock().expect("audit lock poisoned").write_errors
    }

    /// Records one audit event and returns the stored record.
    pub fn record(
        &self,
        action: &str,
        outcome: AuditOutcome,
        actor: AuditActor,
        target: Option<String>,
        detail: Value,
        error: Option<String>,
    ) -> AuditRecord {
        let mut inner = self.inner.lock().expect("audit lock poisoned");
        inner.seq += 1;
        let rec = AuditRecord {
            seq: inner.seq,
            ts_ms: now_ms(),
            action: action.to_string(),
            outcome,
            actor,
            target,
            detail,
            error: error.map(|e| truncate_detail(&e)),
        };
        if let Some(sink) = inner.sink.as_mut()
            && sink.write(&rec).is_err()
        {
            inner.write_errors += 1;
        }
        if inner.ring.len() >= AUDIT_RING_CAPACITY {
            inner.ring.pop_front();
        }
        inner.ring.push_back(rec.clone());
        rec
    }

    /// Convenience: successful action.
    pub fn ok(&self, action: &str, actor: AuditActor, target: Option<String>, detail: Value) {
        self.record(action, AuditOutcome::Ok, actor, target, detail, None);
    }

    /// Convenience: failed action.
    pub fn error(
        &self,
        action: &str,
        actor: AuditActor,
        target: Option<String>,
        detail: Value,
        error: impl Into<String>,
    ) {
        self.record(
            action,
            AuditOutcome::Error,
            actor,
            target,
            detail,
            Some(error.into()),
        );
    }

    /// Convenience: denied action (auth failure, permission refusal).
    pub fn denied(
        &self,
        action: &str,
        actor: AuditActor,
        target: Option<String>,
        detail: Value,
        reason: impl Into<String>,
    ) {
        self.record(
            action,
            AuditOutcome::Denied,
            actor,
            target,
            detail,
            Some(reason.into()),
        );
    }

    /// Records a denial caused by an unauthenticated peer, coalescing floods per peer IP.
    ///
    /// The first few denials per IP per window are recorded as usual; the rest are counted and
    /// reported by one `auth.suppressed` record once the window has rolled over.
    pub fn denied_coalesced(
        &self,
        action: &str,
        actor: AuditActor,
        ip: IpAddr,
        detail: Value,
        reason: impl Into<String>,
    ) {
        self.denied_coalesced_at(action, actor, ip, detail, reason, Instant::now());
    }

    /// Like [`Self::denied_coalesced`] with an explicit clock (for tests).
    pub fn denied_coalesced_at(
        &self,
        action: &str,
        actor: AuditActor,
        ip: IpAddr,
        detail: Value,
        reason: impl Into<String>,
        now: Instant,
    ) {
        let role = actor.role.clone().unwrap_or_default();
        let (decision, window) = {
            let mut c = self.denials.lock().expect("audit denial lock poisoned");
            (c.observe(ip, &role, now), c.window())
        };
        for s in decision.suppressed {
            let (target, detail) = if s.global {
                (
                    None,
                    serde_json::json!({
                        "scope": "global",
                        "count": s.count,
                        "window_secs": window.as_secs(),
                    }),
                )
            } else {
                (
                    Some(s.ip.to_string()),
                    serde_json::json!({
                        "ip": s.ip.to_string(),
                        "roles": s.roles,
                        "count": s.count,
                        "window_secs": window.as_secs(),
                    }),
                )
            };
            self.record(
                "auth.suppressed",
                AuditOutcome::Denied,
                AuditActor::system(),
                target,
                detail,
                Some("repeated authentication failures suppressed".to_string()),
            );
        }
        if decision.record {
            self.denied(action, actor, None, detail, reason);
        }
    }

    /// Returns matching records from the in-memory ring, newest first.
    pub fn recent(&self, q: &AuditQuery) -> Vec<AuditRecord> {
        let limit = if q.limit == 0 {
            200
        } else {
            q.limit.min(AUDIT_RING_CAPACITY)
        };
        let needle = q
            .contains
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let inner = self.inner.lock().expect("audit lock poisoned");
        inner
            .ring
            .iter()
            .rev()
            .filter(|r| q.before_seq.is_none_or(|b| r.seq < b))
            .filter(|r| {
                q.action_prefix
                    .as_deref()
                    .is_none_or(|p| r.action.starts_with(p))
            })
            .filter(|r| q.outcome.is_none_or(|o| r.outcome == o))
            .filter(|r| {
                needle.as_deref().is_none_or(|n| {
                    [
                        r.actor.token_id.as_deref(),
                        r.actor.token_name.as_deref(),
                        r.actor.peer.as_deref(),
                        r.target.as_deref(),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|s| s.to_ascii_lowercase().contains(n))
                })
            })
            .take(limit)
            .cloned()
            .collect()
    }
}

impl FileSink {
    fn write(&mut self, rec: &AuditRecord) -> std::io::Result<()> {
        let mut line = serde_json::to_string(rec).map_err(std::io::Error::other)?;
        line.push('\n');
        if self.size > 0 && self.size + line.len() as u64 > self.max_bytes {
            self.rotate()?;
        }
        if self.file.is_none() {
            self.file = Some(open_append(&self.path).map_err(std::io::Error::other)?);
            self.size = 0;
        }
        let file = self.file.as_mut().expect("file opened above");
        file.write_all(line.as_bytes())?;
        file.flush()?;
        self.size += line.len() as u64;
        Ok(())
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        self.file = None;
        if self.keep_files == 0 {
            std::fs::remove_file(&self.path)?;
        } else {
            let _ = std::fs::remove_file(rotated_path(&self.path, self.keep_files));
            for i in (1..self.keep_files).rev() {
                let from = rotated_path(&self.path, i);
                if from.exists() {
                    std::fs::rename(&from, rotated_path(&self.path, i + 1))?;
                }
            }
            std::fs::rename(&self.path, rotated_path(&self.path, 1))?;
        }
        self.file = Some(open_append(&self.path).map_err(std::io::Error::other)?);
        self.size = 0;
        Ok(())
    }
}

fn default_coalescer() -> DenialCoalescer {
    DenialCoalescer::new(DENIAL_BURST_LIMIT, DENIAL_WINDOW, DENIAL_MAX_TRACKED_IPS)
}

fn rotated_path(path: &Path, n: usize) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".{n}"));
    PathBuf::from(s)
}

fn open_append(path: &Path) -> anyhow::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .map_err(|e| anyhow::anyhow!("failed to open audit log `{}`: {e}", path.display()))
}

fn load_tail(path: &Path, cap: usize) -> VecDeque<AuditRecord> {
    let mut ring = VecDeque::new();
    let Ok(file) = File::open(path) else {
        return ring;
    };
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if let Ok(rec) = serde_json::from_str::<AuditRecord>(&line) {
            if ring.len() >= cap {
                ring.pop_front();
            }
            ring.push_back(rec);
        }
    }
    ring
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Truncates free text to [`AUDIT_TEXT_MAX_CHARS`] characters, appending a marker.
pub fn truncate_detail(s: &str) -> String {
    let count = s.chars().count();
    if count <= AUDIT_TEXT_MAX_CHARS {
        return s.to_string();
    }
    let kept: String = s.chars().take(AUDIT_TEXT_MAX_CHARS).collect();
    format!("{kept}… (+{} chars)", count - AUDIT_TEXT_MAX_CHARS)
}

/// Default audit log path next to the token store: `<dir of tokens.json>/audit.jsonl`.
pub fn default_audit_path_for(token_store: &Path) -> PathBuf {
    token_store
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("audit.jsonl"))
        .unwrap_or_else(|| PathBuf::from("audit.jsonl"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn actor() -> AuditActor {
        AuditActor::new("ctl")
            .token("tok_1", "ops")
            .peer_str("10.0.0.1:5000")
    }

    #[test]
    fn memory_log_records_and_filters_newest_first() {
        let log = AuditLog::memory();
        log.ok(
            "fleet.exec",
            actor(),
            Some("tag:web".into()),
            json!({"command": "ls"}),
        );
        log.denied(
            "auth.ctl",
            AuditActor::new("ctl"),
            None,
            json!({}),
            "invalid_token",
        );
        log.ok("token.create", actor(), Some("tok_2".into()), json!({}));

        let all = log.recent(&AuditQuery::default());
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].action, "token.create");
        assert_eq!(all[2].seq, 1);

        let fleet = log.recent(&AuditQuery {
            action_prefix: Some("fleet.".into()),
            ..Default::default()
        });
        assert_eq!(fleet.len(), 1);
        assert_eq!(fleet[0].target.as_deref(), Some("tag:web"));

        let denied = log.recent(&AuditQuery {
            outcome: Some(AuditOutcome::Denied),
            ..Default::default()
        });
        assert_eq!(denied.len(), 1);
        assert_eq!(denied[0].error.as_deref(), Some("invalid_token"));

        let by_name = log.recent(&AuditQuery {
            contains: Some("OPS".into()),
            ..Default::default()
        });
        assert_eq!(by_name.len(), 2);

        let page = log.recent(&AuditQuery {
            before_seq: Some(3),
            limit: 1,
            ..Default::default()
        });
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].seq, 2);
    }

    #[test]
    fn persistent_log_survives_reopen_and_continues_seq() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("audit.jsonl");
        {
            let log = AuditLog::open(&path).unwrap();
            log.ok("a.one", actor(), None, Value::Null);
            log.ok("a.two", actor(), None, Value::Null);
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(!text.contains("detail"), "null detail is omitted: {text}");

        let log = AuditLog::open(&path).unwrap();
        assert_eq!(log.recent(&AuditQuery::default()).len(), 2);
        let rec = log.record(
            "a.three",
            AuditOutcome::Ok,
            actor(),
            None,
            Value::Null,
            None,
        );
        assert_eq!(rec.seq, 3);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o077,
                0,
                "audit file must not be group/world readable"
            );
        }
    }

    #[test]
    fn rotation_keeps_bounded_number_of_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let log = AuditLog::open_with(&path, 1024, 2).unwrap();
        for i in 0..100 {
            log.ok(
                "x.y",
                actor(),
                Some(format!("t{i}")),
                json!({"pad": "z".repeat(40)}),
            );
        }
        assert!(path.exists());
        assert!(rotated_path(&path, 1).exists());
        assert!(rotated_path(&path, 2).exists());
        assert!(!rotated_path(&path, 3).exists());
        assert!(std::fs::metadata(&path).unwrap().len() <= 1024);
        assert_eq!(log.write_errors(), 0);
        assert_eq!(
            log.recent(&AuditQuery {
                limit: 1000,
                ..Default::default()
            })
            .len(),
            100
        );
    }

    #[test]
    fn truncates_long_text() {
        let long = "a".repeat(AUDIT_TEXT_MAX_CHARS + 10);
        let t = truncate_detail(&long);
        assert!(t.ends_with("(+10 chars)"));
        assert_eq!(truncate_detail("short"), "short");
    }

    #[test]
    fn default_path_is_next_to_token_store() {
        assert_eq!(
            default_audit_path_for(Path::new("/x/y/tokens.json")),
            PathBuf::from("/x/y/audit.jsonl")
        );
        assert_eq!(
            default_audit_path_for(Path::new("tokens.json")),
            PathBuf::from("audit.jsonl")
        );
    }

    fn ip(n: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, n])
    }

    #[test]
    fn coalescer_records_burst_then_suppresses_and_flushes_on_rollover() {
        let t0 = Instant::now();
        let mut c = DenialCoalescer::new(2, Duration::from_secs(60), 16);
        assert!(c.observe(ip(1), "worker", t0).record);
        assert!(c.observe(ip(1), "ctl", t0).record);
        for _ in 0..3 {
            let d = c.observe(ip(1), "worker", t0 + Duration::from_secs(1));
            assert!(!d.record && d.suppressed.is_empty());
        }
        // Another IP is independent.
        assert!(c.observe(ip(2), "worker", t0).record);
        let d = c.observe(ip(1), "worker", t0 + Duration::from_secs(61));
        assert!(d.record, "new window records again");
        assert_eq!(
            d.suppressed,
            vec![SuppressedDenials {
                ip: ip(1),
                global: false,
                roles: vec!["ctl".into(), "worker".into()],
                count: 3,
            }]
        );
    }

    #[test]
    fn coalescer_is_bounded_and_evicts_oldest() {
        let t0 = Instant::now();
        let mut c = DenialCoalescer::new(1, Duration::from_secs(60), 3);
        // ip(1) has suppressed denials and is the oldest.
        c.observe(ip(1), "worker", t0);
        c.observe(ip(1), "worker", t0);
        c.observe(ip(2), "worker", t0 + Duration::from_secs(1));
        c.observe(ip(3), "worker", t0 + Duration::from_secs(2));
        assert_eq!(c.len(), 3);
        let d = c.observe(ip(4), "worker", t0 + Duration::from_secs(3));
        assert!(d.record);
        assert_eq!(c.len(), 3);
        assert_eq!(d.suppressed.len(), 1);
        assert_eq!(d.suppressed[0].ip, ip(1));
        assert_eq!(d.suppressed[0].count, 1);
    }

    #[test]
    fn denied_coalesced_writes_single_suppressed_record() {
        let log = AuditLog::memory();
        log.set_denial_coalescing(2, Duration::from_secs(60));
        let t0 = Instant::now();
        let a = || AuditActor::new("worker");
        for i in 0..10 {
            log.denied_coalesced_at(
                "auth.worker",
                a(),
                ip(9),
                json!({}),
                "invalid_token",
                t0 + Duration::from_millis(i),
            );
        }
        let denials = log.recent(&AuditQuery {
            action_prefix: Some("auth.".into()),
            ..Default::default()
        });
        assert_eq!(denials.len(), 2, "only the burst is recorded");
        log.denied_coalesced_at(
            "auth.worker",
            a(),
            ip(9),
            json!({}),
            "invalid_token",
            t0 + Duration::from_secs(61),
        );
        let sup = log.recent(&AuditQuery {
            action_prefix: Some("auth.suppressed".into()),
            ..Default::default()
        });
        assert_eq!(sup.len(), 1);
        assert_eq!(sup[0].detail["count"], 8);
        assert_eq!(sup[0].detail["ip"], "10.0.0.9");
        assert_eq!(sup[0].detail["roles"], json!(["worker"]));
        assert_eq!(sup[0].detail["window_secs"], 60);
    }

    #[test]
    fn denial_key_normalizes_ipv6_and_mapped() {
        let a: IpAddr = "2001:db8:1:2:aaaa:bbbb:cccc:dddd".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:1::1".parse().unwrap();
        assert_eq!(denial_key(a), denial_key(b));
        assert_eq!(denial_key(a), "2001:db8:1:2::".parse::<IpAddr>().unwrap());
        let other: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_ne!(denial_key(a), denial_key(other));
        let mapped: IpAddr = "::ffff:10.0.0.5".parse().unwrap();
        assert_eq!(denial_key(mapped), IpAddr::from([10, 0, 0, 5]));
        assert_eq!(denial_key(ip(7)), ip(7));
        // Same /64 shares one budget.
        let t0 = Instant::now();
        let mut c = DenialCoalescer::new(1, Duration::from_secs(60), 16);
        assert!(c.observe(a, "worker", t0).record);
        assert!(!c.observe(b, "worker", t0).record);
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn coalescer_global_budget_suppresses_and_reports() {
        let t0 = Instant::now();
        let mut c = DenialCoalescer::new(5, Duration::from_secs(60), 1024).with_global_limit(3);
        let mut recorded = 0;
        for n in 0..10u8 {
            if c.observe(ip(n), "worker", t0).record {
                recorded += 1;
            }
        }
        assert_eq!(recorded, 3);
        let d = c.observe(ip(1), "worker", t0 + Duration::from_secs(61));
        assert!(d.record);
        let g: Vec<_> = d.suppressed.iter().filter(|s| s.global).collect();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].count, 7);
    }

    #[test]
    fn global_suppressed_audit_record_has_scope() {
        let log = AuditLog::memory();
        let t0 = Instant::now();
        {
            let mut c = log.denials.lock().unwrap();
            *c = DenialCoalescer::new(5, Duration::from_secs(60), 1024).with_global_limit(2);
        }
        for n in 0..5u8 {
            log.denied_coalesced_at(
                "auth.worker",
                AuditActor::new("worker"),
                ip(n),
                json!({}),
                "x",
                t0,
            );
        }
        log.denied_coalesced_at(
            "auth.worker",
            AuditActor::new("worker"),
            ip(1),
            json!({}),
            "x",
            t0 + Duration::from_secs(61),
        );
        let sup = log.recent(&AuditQuery {
            action_prefix: Some("auth.suppressed".into()),
            ..Default::default()
        });
        assert_eq!(sup.len(), 1);
        assert_eq!(sup[0].detail["scope"], "global");
        assert_eq!(sup[0].detail["count"], 3);
    }
}
