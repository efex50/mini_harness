//! KVKK (Law 6698) transparency: disclosure policy and the employee-viewable access log (R4/R12).

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const DEFAULT_RETENTION_DAYS: u32 = 365;
pub const MAX_RETENTION_DAYS: u32 = 3650;
pub const ACCESS_LOG_FILE_NAME: &str = "access.jsonl";

const DEFAULT_NOTICE: &str = "KVKK (6698) aydınlatma / disclosure: Your organisation (data \
controller) allows authorised IT staff to view or control this screen for technical support and \
security (legal basis: KVKK Art. 5/2). Who accessed, when, for how long and your decision are \
recorded locally and on the IT server; recipients are authorised IT staff. Screen recording is off \
unless stated otherwise. You have the rights listed in KVKK Art. 11. View this log with \
`worker access-log`.";

/// Local transparency policy. Only the worker's local configuration sets it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KvkkPolicy {
    pub disclosure_notice: String,
    pub retention_days: u32,
    pub require_consent: bool,
    pub recording_enabled: bool,
}

impl Default for KvkkPolicy {
    fn default() -> Self {
        Self {
            disclosure_notice: DEFAULT_NOTICE.to_string(),
            retention_days: DEFAULT_RETENTION_DAYS,
            require_consent: true,
            recording_enabled: false,
        }
    }
}

impl KvkkPolicy {
    /// Loads a JSON policy file; omitted fields keep their defaults.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("failed to read KVKK policy {}: {e}", path.display()))?;
        let policy: Self = serde_json::from_str(&raw)
            .map_err(|e| anyhow::anyhow!("invalid KVKK policy {}: {e}", path.display()))?;
        if !(1..=MAX_RETENTION_DAYS).contains(&policy.retention_days) {
            anyhow::bail!("KVKK retention_days must be 1..={MAX_RETENTION_DAYS}");
        }
        if policy.disclosure_notice.trim().is_empty() {
            anyhow::bail!("KVKK disclosure_notice must not be empty");
        }
        Ok(policy)
    }
}

/// One access record. `prev_sha256` chains each line to the one before it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessEntry {
    /// Unix seconds.
    pub ts: u64,
    /// `session_start`, `session_end` or `rejected`.
    pub event: String,
    /// `desktop` or `port-forward`.
    pub kind: String,
    pub requester: String,
    pub tunnel_id: String,
    pub port: u16,
    /// `approved`, `unattended`, `denied`, `timeout` or `not_required`.
    pub consent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    #[serde(default)]
    pub recording: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(default)]
    pub prev_sha256: String,
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn line_hash(line: &str) -> String {
    crate::fleet::proto::digest_hex(&ring::digest::digest(
        &ring::digest::SHA256,
        line.as_bytes(),
    ))
}

/// Append-only (apart from retention purging), owner-only JSONL access log.
#[derive(Debug)]
pub struct LocalAccessLog {
    path: PathBuf,
    lock: Mutex<()>,
}

impl LocalAccessLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_raw(&self) -> io::Result<String> {
        match std::fs::read_to_string(&self.path) {
            Ok(s) => Ok(s),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(e),
        }
    }

    fn open_private(path: &Path, options: &mut OpenOptions) -> io::Result<std::fs::File> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let file = options.mode(0o600).open(path)?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            Ok(file)
        }
        #[cfg(not(unix))]
        options.open(path)
    }

    /// Appends `entry`, filling in `prev_sha256`.
    pub fn append(&self, mut entry: AccessEntry) -> io::Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        entry.prev_sha256 = self
            .read_raw()?
            .lines()
            .next_back()
            .map(line_hash)
            .unwrap_or_default();
        let mut line = serde_json::to_string(&entry)?;
        line.push('\n');
        let mut file =
            Self::open_private(&self.path, OpenOptions::new().append(true).create(true))?;
        file.write_all(line.as_bytes())?;
        file.sync_data()
    }

    /// All readable entries, oldest first. A missing log is empty.
    pub fn read(&self) -> io::Result<Vec<AccessEntry>> {
        Ok(self
            .read_raw()?
            .lines()
            .enumerate()
            .filter_map(|(idx, line)| match serde_json::from_str(line) {
                Ok(entry) => Some(entry),
                Err(err) => {
                    // Position only: the line and the serde message can hold personal data.
                    let (line_no, column) = (idx + 1, err.column());
                    tracing::warn!(target: "mh::kvkk", "skipping corrupt access log line {line_no} (column {column})");
                    if !crate::console::owned() {
                        eprintln!("[warn] skipping corrupt access log line {line_no} (column {column})");
                    }
                    None
                }
            })
            .collect())
    }

    /// Whether every retained line parses and chains to its predecessor.
    pub fn verify_chain(&self) -> io::Result<bool> {
        let raw = self.read_raw()?;
        let mut previous: Option<&str> = None;
        for line in raw.lines() {
            let Ok(entry) = serde_json::from_str::<AccessEntry>(line) else {
                return Ok(false);
            };
            // The first line may point at an entry removed by retention.
            if previous.is_some_and(|p| line_hash(p) != entry.prev_sha256) {
                return Ok(false);
            }
            previous = Some(line);
        }
        Ok(true)
    }

    /// Removes entries older than `retention_days`; returns how many were removed.
    pub fn purge(&self, retention_days: u32, now: u64) -> io::Result<usize> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let cutoff = now.saturating_sub(u64::from(retention_days) * 86_400);
        let raw = self.read_raw()?;
        // Only a leading run is dropped so the hash chain of the remainder stays intact.
        let expired = raw
            .lines()
            .take_while(|l| serde_json::from_str::<AccessEntry>(l).is_ok_and(|e| e.ts < cutoff))
            .count();
        if expired == 0 {
            return Ok(0);
        }
        let kept: String = raw
            .lines()
            .skip(expired)
            .map(|l| format!("{l}\n"))
            .collect();
        let temp = self.path.with_extension("jsonl.tmp");
        let mut file = Self::open_private(
            &temp,
            OpenOptions::new().write(true).create(true).truncate(true),
        )?;
        file.write_all(kept.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp, &self.path)?;
        Ok(expired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(ts: u64, requester: &str) -> AccessEntry {
        AccessEntry {
            ts,
            event: "session_start".into(),
            kind: "desktop".into(),
            requester: requester.into(),
            port: 5900,
            consent: "approved".into(),
            ..AccessEntry::default()
        }
    }

    #[test]
    fn defaults_require_consent_and_disable_recording() {
        let p = KvkkPolicy::default();
        assert!(p.require_consent);
        assert!(!p.recording_enabled);
        assert_eq!(p.retention_days, DEFAULT_RETENTION_DAYS);
        let partial: KvkkPolicy = serde_json::from_str(r#"{"retention_days": 30}"#).unwrap();
        assert!(partial.require_consent && !partial.recording_enabled);
    }

    #[test]
    fn access_log_is_private_chained_and_purged() {
        let dir = tempfile::tempdir().unwrap();
        let log = LocalAccessLog::new(dir.path().join("sub").join(ACCESS_LOG_FILE_NAME));
        assert!(log.read().unwrap().is_empty());
        let now = 100 * 86_400;
        log.append(entry(10, "old")).unwrap();
        log.append(entry(now - 5, "new")).unwrap();
        log.append(entry(now, "newest")).unwrap();
        assert!(log.verify_chain().unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(log.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        assert_eq!(log.purge(30, now).unwrap(), 1);
        let left = log.read().unwrap();
        assert_eq!(left.len(), 2);
        assert_eq!(left[0].requester, "new");
        assert!(log.verify_chain().unwrap());

        let tampered =
            std::fs::read_to_string(log.path())
                .unwrap()
                .replacen("\"new\"", "\"nobody\"", 1);
        std::fs::write(log.path(), tampered).unwrap();
        assert!(!log.verify_chain().unwrap());
    }
}
