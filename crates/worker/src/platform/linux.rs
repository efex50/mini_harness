//! Linux systemd install/uninstall wrappers (R5 host).
//!
//! Unit building is delegated to crate::install (the U4 installer). These helpers expose
//! the pure unit and command argv so tests can verify them without systemd.

use std::fs;
use std::path::{Path, PathBuf};

pub use crate::install::SERVICE_NAME as SYSTEMD_UNIT_NAME;

/// Builds the worker systemd unit.
pub fn build_unit(
    server: &str,
    binary_path: &Path,
    state_dir: &Path,
    full: bool,
    tls: bool,
    tls_ca: Option<&Path>,
    tls_insecure: bool,
) -> String {
    crate::install::build_systemd_unit(
        server,
        binary_path,
        false,
        state_dir,
        full,
        tls,
        tls_ca,
        tls_insecure,
    )
}

/// Writes a unit file with mode 0644 (dry_run only returns the path).
pub fn install_unit_file(unit_path: &Path, unit: &str, dry_run: bool) -> anyhow::Result<PathBuf> {
    if dry_run {
        return Ok(unit_path.to_path_buf());
    }
    if let Some(parent) = unit_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("failed to create {}: {e}", parent.display()))?;
    }
    let tmp = unit_path.with_file_name(format!(
        ".{}.tmp-{}",
        unit_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unit"),
        std::process::id()
    ));
    {
        use std::io::Write;
        let mut opts = fs::OpenOptions::new();
        opts.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o644);
        }
        let mut file = opts
            .open(&tmp)
            .map_err(|e| anyhow::anyhow!("failed to write {}: {e}", tmp.display()))?;
        file.write_all(unit.as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&tmp, unit_path)
        .map_err(|e| anyhow::anyhow!("failed to install {}: {e}", unit_path.display()))?;
    Ok(unit_path.to_path_buf())
}

/// Removes a unit file (false when it was already absent).
pub fn uninstall_unit_file(unit_path: &Path, dry_run: bool) -> anyhow::Result<bool> {
    if dry_run {
        return Ok(unit_path.exists());
    }
    match fs::remove_file(unit_path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(anyhow::anyhow!(
            "failed to remove {}: {err}",
            unit_path.display()
        )),
    }
}

/// Commands to reload and enable the unit.
pub fn install_commands(unit_path: &Path) -> Vec<Vec<String>> {
    let unit = unit_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mini-harness-worker.service");
    vec![
        vec!["systemctl".to_string(), "daemon-reload".to_string()],
        vec![
            "systemctl".to_string(),
            "enable".to_string(),
            "--now".to_string(),
            unit.to_string(),
        ],
    ]
}

/// Commands to stop, disable and remove the unit.
pub fn uninstall_commands(unit_path: &Path) -> Vec<Vec<String>> {
    let unit = unit_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mini-harness-worker.service");
    vec![
        vec![
            "systemctl".to_string(),
            "disable".to_string(),
            "--now".to_string(),
            unit.to_string(),
        ],
        vec!["systemctl".to_string(), "daemon-reload".to_string()],
    ]
}

/// Runs the install commands unless dry_run is set. Only meaningful on Linux.
pub fn run_install(unit_path: &Path, dry_run: bool) -> anyhow::Result<()> {
    if dry_run {
        return Ok(());
    }
    for argv in install_commands(unit_path) {
        if let Some((program, args)) = argv.split_first() {
            let status = std::process::Command::new(program)
                .args(args)
                .status()
                .map_err(|e| anyhow::anyhow!("failed to run {program}: {e}"))?;
            if !status.success() {
                return Err(anyhow::anyhow!(
                    "{program} exited with {}",
                    status.code().unwrap_or(-1)
                ));
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn service_manager() -> &'static str {
    "systemd"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_and_commands_are_generated() {
        let unit = build_unit(
            "127.0.0.1:7878",
            Path::new("/usr/local/bin/worker-lite"),
            Path::new("/var/lib/mini_harness"),
            false,
            false,
            None,
            false,
        );
        assert!(unit.contains("[Service]"));
        assert!(unit.contains("ExecStart=/usr/local/bin/worker-lite"));
        assert!(unit.contains("RestartForceExitStatus=75"));
        assert!(unit.contains("/var/lib/mini_harness"));

        let path = Path::new("/etc/systemd/system/mini-harness-worker.service");
        assert_eq!(
            install_commands(path),
            vec![
                vec!["systemctl".to_string(), "daemon-reload".to_string()],
                vec![
                    "systemctl".to_string(),
                    "enable".to_string(),
                    "--now".to_string(),
                    "mini-harness-worker.service".to_string()
                ]
            ]
        );
        assert_eq!(
            uninstall_commands(path)[0],
            vec![
                "systemctl".to_string(),
                "disable".to_string(),
                "--now".to_string(),
                "mini-harness-worker.service".to_string()
            ]
        );
    }

    #[test]
    fn install_and_uninstall_unit_file_in_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mini-harness-worker.service");
        let unit = build_unit(
            "10.0.0.1:7878",
            Path::new("/opt/worker"),
            dir.path(),
            true,
            true,
            None,
            true,
        );
        assert_eq!(install_unit_file(&path, &unit, false).unwrap(), path);
        assert!(path.exists());
        assert!(install_unit_file(&path, &unit, true).unwrap() == path);
        assert!(uninstall_unit_file(&path, false).unwrap());
        assert!(!uninstall_unit_file(&path, false).unwrap());
    }
}
