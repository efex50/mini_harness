//! Worker side of the signed self-update flow (F8/R9).
//!
//! The manifest/signature and artifact bytes are verified with harness_core::update before
//! anything is written. The binary swap is done with same-directory renames so it works on
//! Unix and Windows (renaming a running executable is allowed on Windows):
//!
//! 1. stage the verified artifact as <bin>.new (same filesystem),
//! 2. rename <bin> to <bin>.old,
//! 3. rename <bin>.new to <bin>,
//! 4. write update_pending.json {from, to, attempts}.
//!
//! On the next start the marker is either committed (after a healthy connection) or, when
//! attempts >= 1, rolled back to the backup and reported as failed.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

pub use harness_core::update::{
    UPDATE_PUBKEYS, UpdateArtifact, UpdateManifest, configured_pubkeys, parse_version, sha256_hex,
    sign_manifest_bytes, verify_artifact_bytes, verify_manifest_signature,
};

/// Filename of the pending-update marker written next to the worker state files.
pub const PENDING_UPDATE_FILE: &str = "update_pending.json";
/// Maximum artifact accepted by the worker.
pub const MAX_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;
/// Safety timeout for OS update checks.
pub const OS_UPDATE_TIMEOUT: Duration = Duration::from_secs(120);

/// Marker written after a successful binary swap and removed after the health check.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingUpdate {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub attempts: u32,
    /// Absolute path of the previous binary.
    pub backup: String,
    #[serde(default)]
    pub updated_at: u64,
}

/// Result of checking the pending marker on startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryOutcome {
    /// No marker exists: this is a normal start.
    None,
    /// First start after an update; the caller must commit after a successful health check.
    AwaitingCommit(PendingUpdate),
    /// The previous attempt did not become healthy; the old binary was restored.
    RolledBack { from: String, to: String },
}

/// Path of the backup next to target.
pub fn backup_path(target: &Path) -> PathBuf {
    sibling(target, ".old")
}

/// Path of the staged new binary next to target.
pub fn staged_path(target: &Path) -> PathBuf {
    sibling(target, ".new")
}

fn sibling(target: &Path, suffix: &str) -> PathBuf {
    let name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("worker");
    target.with_file_name(format!("{name}{suffix}"))
}

fn set_mode(path: &Path, mode: u32) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .with_context(|| format!("failed to chmod {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn sync_parent(path: &Path) {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return;
    };
    #[cfg(unix)]
    {
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
    }
}

/// Verifies the artifact size/SHA-256 and writes it to "<target>.new" with mode 0755.
pub fn stage_artifact(
    bytes: &[u8],
    artifact: &UpdateArtifact,
    target_bin: &Path,
) -> anyhow::Result<PathBuf> {
    if bytes.len() as u64 > MAX_ARTIFACT_BYTES {
        bail!(
            "artifact exceeds maximum size of {MAX_ARTIFACT_BYTES} bytes ({} bytes)",
            bytes.len()
        );
    }
    verify_artifact_bytes(bytes, artifact)?;
    let staged = staged_path(target_bin);
    let mut opts = fs::OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o755);
    }
    let mut file = opts
        .open(&staged)
        .with_context(|| format!("failed to create {}", staged.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("failed to write {}", staged.display()))?;
    file.sync_all()?;
    drop(file);
    set_mode(&staged, 0o755)?;
    Ok(staged)
}

/// Executes the rename sequence and writes the pending marker. Returns the marker.
pub fn install_staged(
    staged: &Path,
    target_bin: &Path,
    pending_path: &Path,
    from: &str,
    to: &str,
) -> anyhow::Result<PendingUpdate> {
    if !staged.is_file() {
        bail!("staged update {} does not exist", staged.display());
    }
    let backup = backup_path(target_bin);
    if backup.exists() {
        fs::remove_file(&backup)
            .with_context(|| format!("failed to remove stale backup {}", backup.display()))?;
    }
    let had_old = target_bin.exists();
    if had_old {
        fs::rename(target_bin, &backup).with_context(|| {
            format!(
                "failed to move {} to backup {}",
                target_bin.display(),
                backup.display()
            )
        })?;
    }
    if let Err(err) = fs::rename(staged, target_bin) {
        // Restore the previous binary if the second rename failed.
        if had_old && backup.exists() {
            let _ = fs::rename(&backup, target_bin);
        }
        return Err(err).with_context(|| {
            format!(
                "failed to install {} -> {}",
                staged.display(),
                target_bin.display()
            )
        });
    }
    set_mode(target_bin, 0o755)?;
    sync_parent(target_bin);

    let pending = PendingUpdate {
        from: from.to_string(),
        to: to.to_string(),
        attempts: 0,
        backup: backup.to_string_lossy().into_owned(),
        updated_at: now_unix(),
    };
    write_pending(pending_path, &pending)?;
    Ok(pending)
}

/// Atomically writes the pending marker with mode 0600.
pub fn write_pending(path: &Path, pending: &PendingUpdate) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let json = serde_json::to_vec_pretty(pending)?;
    let tmp = path.with_file_name(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("update"),
        std::process::id()
    ));
    {
        let mut opts = fs::OpenOptions::new();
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
    fs::rename(&tmp, path).with_context(|| format!("failed to replace {}", path.display()))?;
    Ok(())
}

/// Reads the pending marker (None when absent).
pub fn read_pending(path: &Path) -> anyhow::Result<Option<PendingUpdate>> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(Some(serde_json::from_str(&raw).with_context(|| {
            format!("invalid pending update JSON in {}", path.display())
        })?)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// Startup recovery: commit is deferred, a second unsuccessful start rolls back.
pub fn recover_pending(pending_path: &Path, target_bin: &Path) -> anyhow::Result<RecoveryOutcome> {
    let Some(mut pending) = read_pending(pending_path)? else {
        return Ok(RecoveryOutcome::None);
    };
    if pending.attempts >= 1 {
        rollback(pending_path, target_bin, &pending)?;
        return Ok(RecoveryOutcome::RolledBack {
            from: pending.from,
            to: pending.to,
        });
    }
    pending.attempts = 1;
    write_pending(pending_path, &pending)?;
    Ok(RecoveryOutcome::AwaitingCommit(pending))
}

/// Removes the backup and the marker after a successful health check.
pub fn commit_pending(pending_path: &Path, target_bin: &Path) -> anyhow::Result<bool> {
    let Some(pending) = read_pending(pending_path)? else {
        return Ok(false);
    };
    let backup = backup_path(target_bin);
    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }
    // Prefer the recorded backup path when it still exists (custom layout).
    let recorded = PathBuf::from(&pending.backup);
    if recorded.exists() && recorded != backup {
        let _ = fs::remove_file(recorded);
    }
    let _ = fs::remove_file(pending_path);
    Ok(true)
}

/// Explicit rollback: replace the new binary with the backup and drop the marker.
pub fn rollback(
    pending_path: &Path,
    target_bin: &Path,
    pending: &PendingUpdate,
) -> anyhow::Result<()> {
    let backup = PathBuf::from(&pending.backup);
    let backup = if backup.exists() {
        backup
    } else {
        backup_path(target_bin)
    };
    if !backup.exists() {
        bail!("cannot roll back: backup {} is missing", backup.display());
    }
    if target_bin.exists() {
        let failed = sibling(target_bin, ".failed");
        let _ = fs::remove_file(&failed);
        let _ = fs::rename(target_bin, &failed);
    }
    fs::rename(&backup, target_bin).with_context(|| {
        format!(
            "failed to restore backup {} -> {}",
            backup.display(),
            target_bin.display()
        )
    })?;
    set_mode(target_bin, 0o755)?;
    sync_parent(target_bin);
    let _ = fs::remove_file(pending_path);
    Ok(())
}

/// Reads artifact bytes from explicit bytes, a local path, a file:// URI or a plain path.
pub fn read_artifact_bytes(
    artifact: &UpdateArtifact,
    b64: Option<&str>,
    path: Option<&str>,
) -> anyhow::Result<Vec<u8>> {
    let bytes = if let Some(raw) = b64 {
        harness_core::fleet::proto::b64_decode(raw)
            .ok_or_else(|| anyhow::anyhow!("invalid artifact base64"))?
    } else {
        let raw = path.unwrap_or(&artifact.url);
        let file_path = raw.strip_prefix("file://").unwrap_or(raw);
        if file_path.starts_with("http://") || file_path.starts_with("https://") {
            bail!(
                "HTTP artifact download is not available in this worker build; stage the \
                 artifact locally and pass artifact_path/artifact_b64"
            );
        }
        fs::read(file_path)
            .with_context(|| format!("failed to read update artifact {file_path}"))?
    };
    verify_artifact_bytes(&bytes, artifact)?;
    Ok(bytes)
}

/// OS package-manager update state (R9).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OsUpdateStatus {
    /// Number of pending updates.
    pub pending_count: u64,
    /// Subset of pending updates classified as security updates.
    pub security: u64,
    pub reboot_required: bool,
    /// apt, dnf, softwareupdate, windows-update or unknown.
    pub manager: String,
    pub last_checked_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Detects the platform package manager without executing anything.
pub fn detect_manager() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        for (bin, name) in [
            ("/usr/bin/apt", "apt"),
            ("/usr/bin/apt-get", "apt"),
            ("/usr/bin/dnf", "dnf"),
            ("/usr/bin/yum", "dnf"),
        ] {
            if Path::new(bin).exists() {
                return name;
            }
        }
        "unknown"
    }
    #[cfg(target_os = "macos")]
    {
        if Path::new("/usr/sbin/softwareupdate").exists() {
            "softwareupdate"
        } else {
            "unknown"
        }
    }
    #[cfg(target_os = "windows")]
    {
        "windows-update"
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        "unknown"
    }
}

/// Parses output of apt list --upgradable, dnf check-update, softwareupdate -l or the
/// PowerShell update JSON. Pure and unit tested on every platform.
pub fn parse_update_listing(manager: &str, stdout: &str) -> (u64, u64) {
    match manager {
        "apt" => {
            let mut pending = 0u64;
            let mut security = 0u64;
            for line in stdout.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with("Listing") || line.starts_with("WARNING") {
                    continue;
                }
                // package/jammy-updates 1.2 amd64 [upgradable from: ...]
                if line.contains('/') && !line.starts_with('=') {
                    pending += 1;
                    if line.contains("-security") {
                        security += 1;
                    }
                }
            }
            (pending, security)
        }
        "dnf" => {
            let mut pending = 0u64;
            let mut security = 0u64;
            for line in stdout.lines() {
                let line = line.trim();
                if line.is_empty()
                    || line.starts_with("Last metadata")
                    || line.starts_with("Obsoleting")
                    || line.contains("Metadata cache")
                {
                    continue;
                }
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() >= 3
                    && cols[0].contains('.')
                    && cols[1].chars().next().is_some_and(|c| c.is_ascii_digit())
                {
                    pending += 1;
                    if line.to_ascii_lowercase().contains("security") {
                        security += 1;
                    }
                }
            }
            (pending, security)
        }
        "softwareupdate" => {
            let mut pending = 0u64;
            let mut security = 0u64;
            for line in stdout.lines() {
                let line = line.trim();
                if line.starts_with('*') {
                    pending += 1;
                    if line.to_ascii_lowercase().contains("security") {
                        security += 1;
                    }
                }
            }
            (pending, security)
        }
        "windows-update" => match serde_json::from_str::<serde_json::Value>(stdout) {
            Ok(serde_json::Value::Array(items)) => {
                let pending = items.len() as u64;
                let security = items
                    .iter()
                    .filter(|v| {
                        let s = v.to_string().to_ascii_lowercase();
                        s.contains("security") || s.contains("critical")
                    })
                    .count() as u64;
                (pending, security)
            }
            _ => (0, 0),
        },
        _ => (0, 0),
    }
}

async fn run_output(mut cmd: tokio::process::Command) -> anyhow::Result<std::process::Output> {
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(OS_UPDATE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "update check timed out after {}s",
                OS_UPDATE_TIMEOUT.as_secs()
            )
        })??;
    Ok(out)
}

/// Collects OS update state with a bounded, kill-on-drop command and a hard timeout.
/// Errors are reported in error instead of failing the RPC.
pub async fn collect_os_update_status() -> OsUpdateStatus {
    let manager = detect_manager().to_string();
    let now = now_unix();
    let mut status = OsUpdateStatus {
        manager: manager.clone(),
        last_checked_unix: now,
        reboot_required: cfg!(target_os = "linux")
            && Path::new("/var/run/reboot-required").exists(),
        ..Default::default()
    };
    if manager == "unknown" {
        status.error = Some("no supported package manager detected".to_string());
        return status;
    }
    let result = match manager.as_str() {
        "apt" => {
            let mut cmd = tokio::process::Command::new("apt");
            cmd.args(["list", "--upgradable"]).env("LC_ALL", "C");
            run_output(cmd).await
        }
        "dnf" => {
            let mut cmd = tokio::process::Command::new("dnf");
            cmd.args(["check-update"]).env("LC_ALL", "C");
            run_output(cmd).await
        }
        "softwareupdate" => {
            let mut cmd = tokio::process::Command::new("/usr/sbin/softwareupdate");
            cmd.arg("-l").env("LC_ALL", "C");
            run_output(cmd).await
        }
        "windows-update" => {
            let script = "Get-WindowsUpdate -ErrorAction SilentlyContinue | Select-Object -Property Title | ConvertTo-Json -Compress";
            let mut cmd = tokio::process::Command::new("powershell.exe");
            cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
            run_output(cmd).await
        }
        _ => unreachable!(),
    };
    match result {
        Ok(out) => {
            let (pending, security) =
                parse_update_listing(&manager, &String::from_utf8_lossy(&out.stdout));
            status.pending_count = pending;
            status.security = security;
            if pending == 0 && !out.status.success() && manager != "apt" && manager != "dnf" {
                status.error = Some(format!(
                    "update command exited with {}",
                    out.status.code().unwrap_or(-1)
                ));
            }
        }
        Err(err) => status.error = Some(format!("{err:#}")),
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    fn artifact(bytes: &[u8]) -> UpdateArtifact {
        UpdateArtifact {
            target: "x86_64-unknown-linux-gnu".into(),
            url: "file:///tmp/new".into(),
            size: bytes.len() as u64,
            sha256: sha256_hex(bytes),
        }
    }

    #[test]
    fn stage_install_commit_and_rollback_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("worker");
        let pending = dir.path().join(PENDING_UPDATE_FILE);
        fs::write(&target, b"old-binary").unwrap();

        let staged = stage_artifact(b"new-binary", &artifact(b"new-binary"), &target).unwrap();
        assert_eq!(staged, dir.path().join("worker.new"));
        assert_eq!(fs::read(&staged).unwrap(), b"new-binary");

        let marker = install_staged(&staged, &target, &pending, "0.1.0", "0.2.0").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new-binary");
        assert_eq!(
            fs::read(dir.path().join("worker.old")).unwrap(),
            b"old-binary"
        );
        assert_eq!(marker.attempts, 0);
        assert_eq!(read_pending(&pending).unwrap(), Some(marker));

        // First startup after the swap waits for the health check.
        assert!(matches!(
            recover_pending(&pending, &target).unwrap(),
            RecoveryOutcome::AwaitingCommit(_)
        ));
        assert_eq!(fs::read(&target).unwrap(), b"new-binary");
        assert!(read_pending(&pending).unwrap().unwrap().attempts >= 1);

        // Healthy start commits and drops backup + marker.
        assert!(commit_pending(&pending, &target).unwrap());
        assert!(!dir.path().join("worker.old").exists());
        assert!(!pending.exists());
        assert_eq!(fs::read(&target).unwrap(), b"new-binary");
    }

    #[test]
    fn second_unhealthy_start_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("worker");
        let pending = dir.path().join(PENDING_UPDATE_FILE);
        fs::write(&target, b"old").unwrap();
        let staged = stage_artifact(b"new", &artifact(b"new"), &target).unwrap();
        install_staged(&staged, &target, &pending, "1.0.0", "1.1.0").unwrap();

        // Simulate one failed start: the marker now says attempts=1.
        assert!(matches!(
            recover_pending(&pending, &target).unwrap(),
            RecoveryOutcome::AwaitingCommit(_)
        ));
        // The next start rolls back to the old binary.
        let outcome = recover_pending(&pending, &target).unwrap();
        assert_eq!(
            outcome,
            RecoveryOutcome::RolledBack {
                from: "1.0.0".into(),
                to: "1.1.0".into()
            }
        );
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert!(!pending.exists());
        assert!(!dir.path().join("worker.old").exists());
    }

    #[test]
    fn stage_rejects_size_and_hash_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("worker");
        let mut a = artifact(b"payload");
        a.sha256 = sha256_hex(b"different");
        assert!(stage_artifact(b"payload", &a, &target).is_err());
        assert!(!target.with_file_name("worker.new").exists());
        a.sha256 = sha256_hex(b"payload");
        a.size = 99;
        assert!(stage_artifact(b"payload", &a, &target).is_err());
    }

    #[test]
    fn read_artifact_prefers_explicit_bytes_and_file_uri() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.bin");
        fs::write(&p, b"hello").unwrap();
        let a = artifact(b"hello");
        assert_eq!(
            read_artifact_bytes(&a, None, Some(p.to_str().unwrap())).unwrap(),
            b"hello"
        );
        let a_uri = UpdateArtifact {
            url: format!("file://{}", p.display()),
            ..a.clone()
        };
        assert_eq!(read_artifact_bytes(&a_uri, None, None).unwrap(), b"hello");
        let b64 = harness_core::fleet::proto::b64_encode(b"hello");
        assert_eq!(read_artifact_bytes(&a, Some(&b64), None).unwrap(), b"hello");
        let http = UpdateArtifact {
            url: "https://example.invalid/a".into(),
            ..a
        };
        assert!(read_artifact_bytes(&http, None, None).is_err());
    }

    #[test]
    fn parses_apt_dnf_softwareupdate_and_windows_listings() {
        let apt = "Listing...\nlibc6/jammy-updates 2.35 amd64 [upgradable from: 2.34]\n\
                   openssl/jammy-security 3.0 amd64 [upgradable from: 2.9]\n";
        assert_eq!(parse_update_listing("apt", apt), (2, 1));

        let dnf = "Last metadata expiration check: 1 day ago\n\
                   kernel.x86_64 6.1.1-1 updates\n\
                   openssl.x86_64 3.0.1-1 security\n";
        assert_eq!(parse_update_listing("dnf", dnf), (2, 1));

        let mac = "Software Update Tool\n\nFinding available software\n\
                   Software Update found the following new or updated software:\n\
                   * Security Update 2024-001 (14.1)\n\
                   * Safari 17.1 (17.1)\n";
        assert_eq!(parse_update_listing("softwareupdate", mac), (2, 1));

        let win = r#"[{"Title":"Security Intelligence Update"},{"Title":"Driver update"}]"#;
        assert_eq!(parse_update_listing("windows-update", win), (2, 1));
        assert_eq!(parse_update_listing("unknown", "anything"), (0, 0));
    }
}
