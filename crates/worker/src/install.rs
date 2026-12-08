//! One-command `worker install` / `worker uninstall` (U4).
//!
//! The installer is intentionally usable without root when `--bin-dir`, `--systemd-dir` and
//! `--state-dir` point at writable temp directories (or with `--dry-run`, which writes nothing).
//! See the tests at the bottom for that workflow.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

use crate::cli::{InstallArgs, UninstallArgs};

/// Fixed systemd unit name for the worker service.
pub const SERVICE_NAME: &str = "mini-harness-worker";

/// Result of a planned/performed install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    pub unit_path: PathBuf,
    pub binary_path: PathBuf,
    pub token_path: PathBuf,
    pub identity_path: PathBuf,
    pub managed_config_path: PathBuf,
    pub unit: String,
    pub wrote: bool,
    pub profile: &'static str,
}

/// Result of a planned/performed uninstall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallReport {
    pub removed: Vec<PathBuf>,
    pub missing: Vec<PathBuf>,
    pub wrote: bool,
}

fn set_mode(path: &Path, mode: u32) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .with_context(|| format!("failed to set permissions on {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

fn systemd_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '@'))
    {
        return value.to_string();
    }
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn profile_flags(full: bool) -> &'static [&'static str] {
    if full {
        &[
            "--permission",
            "auto-all",
            "--max-permission",
            "auto-all",
            "--allow-remote-shell",
            "--allow-remote-upload",
            "--allow-remote-control",
        ]
    } else {
        &["--permission", "auto-read", "--max-permission", "auto-read"]
    }
}

/// Builds the systemd unit for an installed worker. Pure function (unit tested).
#[allow(clippy::too_many_arguments)]
pub fn build_systemd_unit(
    server: &str,
    binary_path: &Path,
    worker_subcommand: bool,
    state_dir: &Path,
    full: bool,
    tls: bool,
    tls_ca: Option<&Path>,
    tls_insecure: bool,
) -> String {
    let identity = state_dir.join("worker-identity.json");
    let token = state_dir.join("activation-token");
    let managed = state_dir.join("worker-managed.json");
    let mut exec = vec![systemd_quote(&binary_path.to_string_lossy())];
    if worker_subcommand {
        exec.push("worker".to_string());
    }
    exec.push("--server".to_string());
    exec.push(systemd_quote(server));
    exec.push("--identity-file".to_string());
    exec.push(systemd_quote(&identity.to_string_lossy()));
    exec.push("--activation-token-file".to_string());
    exec.push(systemd_quote(&token.to_string_lossy()));
    exec.push("--managed".to_string());
    exec.push("--managed-config-file".to_string());
    exec.push(systemd_quote(&managed.to_string_lossy()));
    for flag in profile_flags(full) {
        exec.push((*flag).to_string());
    }
    if tls {
        exec.push("--tls".to_string());
    }
    if let Some(ca) = tls_ca {
        exec.push("--tls-ca".to_string());
        exec.push(systemd_quote(&ca.to_string_lossy()));
    }
    if tls_insecure {
        exec.push("--tls-insecure".to_string());
    }

    format!(
        "[Unit]\n\
         Description=mini_harness fleet worker ({profile})\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec}\n\
         Restart=always\n\
         RestartForceExitStatus=75\n\
         RestartSec=5\n\
         ProtectSystem=strict\n\
         ReadWritePaths={state}\n\
         NoNewPrivileges=true\n\
         PrivateTmp=true\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        profile = if full { "full" } else { "restricted" },
        exec = exec.join(" "),
        state = systemd_quote(&state_dir.to_string_lossy()),
    )
}

/// Chooses which binary to install and whether it needs the `worker` subcommand.
fn resolve_source(full: bool) -> anyhow::Result<(PathBuf, String, bool)> {
    let current = std::env::current_exe().context("failed to locate the current executable")?;
    let stem = current
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("mini_harness");
    if !full && let Some(parent) = current.parent() {
        let lite = parent.join("worker-lite");
        if lite.is_file() {
            return Ok((lite, "worker-lite".to_string(), false));
        }
    }
    if stem == "mini_harness" {
        Ok((current, "mini_harness".to_string(), true))
    } else {
        let name = stem.to_string();
        Ok((current, name, false))
    }
}

fn install_with_source(
    args: &InstallArgs,
    source: &Path,
    install_name: &str,
    worker_subcommand: bool,
) -> anyhow::Result<InstallReport> {
    let binary_path = args.bin_dir.join(install_name);
    let unit_path = args.systemd_dir.join(format!("{SERVICE_NAME}.service"));
    let token_path = args.state_dir.join("activation-token");
    let identity_path = args.state_dir.join("worker-identity.json");
    let managed_config_path = args.state_dir.join("worker-managed.json");
    let unit = build_systemd_unit(
        &args.server,
        &binary_path,
        worker_subcommand,
        &args.state_dir,
        args.full,
        args.tls,
        args.tls_ca.as_deref(),
        args.tls_insecure,
    );
    let report = InstallReport {
        unit_path: unit_path.clone(),
        binary_path: binary_path.clone(),
        token_path: token_path.clone(),
        identity_path,
        managed_config_path,
        unit: unit.clone(),
        wrote: !args.dry_run,
        profile: if args.full { "full" } else { "restricted" },
    };
    if args.dry_run {
        return Ok(report);
    }

    fs::create_dir_all(&args.bin_dir)
        .with_context(|| format!("failed to create {}", args.bin_dir.display()))?;
    fs::create_dir_all(&args.systemd_dir)
        .with_context(|| format!("failed to create {}", args.systemd_dir.display()))?;
    fs::create_dir_all(&args.state_dir)
        .with_context(|| format!("failed to create {}", args.state_dir.display()))?;
    set_mode(&args.state_dir, 0o700)?;

    fs::copy(source, &binary_path).with_context(|| {
        format!(
            "failed to copy {} to {}",
            source.display(),
            binary_path.display()
        )
    })?;
    set_mode(&binary_path, 0o755)?;

    // The secret is read once and removed by the worker after successful activation.
    let mut token_file = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&token_path)
        .with_context(|| format!("failed to write {}", token_path.display()))?;
    set_mode(&token_path, 0o600)?;
    token_file.write_all(args.activation_token.trim().as_bytes())?;
    token_file.write_all(b"\n")?;
    token_file.flush()?;

    fs::write(&unit_path, &unit)
        .with_context(|| format!("failed to write {}", unit_path.display()))?;
    set_mode(&unit_path, 0o644)?;

    Ok(report)
}

/// Installs the worker binary, writes the activation token file and the systemd unit.
pub fn install(args: InstallArgs) -> anyhow::Result<InstallReport> {
    if args.server.trim().is_empty() {
        bail!("--server is required");
    }
    if args.activation_token.trim().is_empty() {
        bail!("--activation-token is required");
    }
    let (source, install_name, worker_subcommand) = resolve_source(args.full)?;
    install_with_source(&args, &source, &install_name, worker_subcommand)
}

/// Removes the service unit, installed binary and worker state files.
pub fn uninstall(args: UninstallArgs) -> anyhow::Result<UninstallReport> {
    let candidates = [
        args.systemd_dir.join(format!("{SERVICE_NAME}.service")),
        args.bin_dir.join("mini_harness"),
        args.bin_dir.join("worker-lite"),
        args.bin_dir.join("worker"),
        args.state_dir.join("activation-token"),
        args.state_dir.join("worker-identity.json"),
        args.state_dir.join("worker-managed.json"),
    ];
    let mut removed = Vec::new();
    let mut missing = Vec::new();
    for path in candidates {
        if path.exists() {
            if !args.dry_run {
                fs::remove_file(&path)
                    .with_context(|| format!("failed to remove {}", path.display()))?;
                removed.push(path);
            } else {
                removed.push(path);
            }
        } else {
            missing.push(path);
        }
    }
    if !args.dry_run {
        // Best-effort: remove the state directory only when empty.
        let _ = fs::remove_dir(&args.state_dir);
    }
    Ok(UninstallReport {
        removed,
        missing,
        wrote: !args.dry_run,
    })
}

/// Renders the follow-up commands for the operator after an install.
pub fn post_install_steps(report: &InstallReport) -> Vec<String> {
    vec![
        "systemctl daemon-reload".to_string(),
        format!("systemctl enable --now {SERVICE_NAME}"),
        format!("journalctl -u {SERVICE_NAME} -f"),
        format!(
            "the activation token at {} is deleted automatically after the first successful connection",
            report.token_path.display()
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{InstallArgs, UninstallArgs};

    fn args(root: &Path) -> InstallArgs {
        InstallArgs {
            server: "fleet.example:7878".to_string(),
            activation_token: "mht_secret".to_string(),
            full: false,
            dry_run: false,
            bin_dir: root.join("bin"),
            systemd_dir: root.join("systemd"),
            state_dir: root.join("state"),
            tls: false,
            tls_ca: None,
            tls_insecure: false,
        }
    }

    #[test]
    fn unit_has_hardening_and_secret_file() {
        let state = Path::new("/var/lib/mini_harness");
        let unit = build_systemd_unit(
            "fleet.example:7878",
            Path::new("/usr/local/bin/mini_harness"),
            true,
            state,
            false,
            true,
            Some(Path::new("/etc/mini/ca.pem")),
            false,
        );
        assert!(unit.contains("Restart=always"));
        assert!(unit.contains("RestartForceExitStatus=75"));
        assert!(unit.contains("ProtectSystem=strict"));
        assert!(unit.contains("ReadWritePaths=/var/lib/mini_harness"));
        assert!(unit.contains("--activation-token-file /var/lib/mini_harness/activation-token"));
        assert!(unit.contains("--identity-file /var/lib/mini_harness/worker-identity.json"));
        assert!(unit.contains("--managed-config-file /var/lib/mini_harness/worker-managed.json"));
        assert!(unit.contains("--permission auto-read"));
        assert!(unit.contains("--max-permission auto-read"));
        assert!(!unit.contains("--allow-remote-shell"));
        assert!(unit.contains("--tls"));
        assert!(unit.contains("--tls-ca /etc/mini/ca.pem"));
        // The activation token value never appears in the unit.
        assert!(!unit.contains("mht_secret"));
    }

    #[test]
    fn full_profile_opens_remote_features() {
        let unit = build_systemd_unit(
            "127.0.0.1:7878",
            Path::new("/usr/local/bin/mini_harness"),
            true,
            Path::new("/tmp/state"),
            true,
            false,
            None,
            false,
        );
        assert!(unit.contains("--permission auto-all"));
        assert!(unit.contains("--allow-remote-shell"));
        assert!(unit.contains("--allow-remote-upload"));
        assert!(unit.contains("--allow-remote-control"));
        assert!(unit.contains("(full)"));
    }

    #[test]
    fn install_and_uninstall_in_temp_dirs() {
        let root = tempfile::tempdir().unwrap();
        let mut a = args(root.path());
        let source = root.path().join("fake-worker");
        fs::write(&source, b"binary").unwrap();

        let report = install_with_source(&a, &source, "mini_harness", true).unwrap();
        assert!(report.wrote);
        assert!(report.binary_path.is_file());
        assert!(report.unit_path.is_file());
        assert!(report.token_path.is_file());
        assert_eq!(
            fs::read_to_string(&report.token_path).unwrap().trim(),
            "mht_secret"
        );
        let mode = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::metadata(&report.token_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777
            }
            #[cfg(not(unix))]
            {
                0o600
            }
        };
        assert_eq!(mode, 0o600);
        assert!(report.unit.contains("--activation-token-file"));

        // Dry-run writes nothing.
        let dry_root = tempfile::tempdir().unwrap();
        a.dry_run = true;
        a.bin_dir = dry_root.path().join("bin");
        a.systemd_dir = dry_root.path().join("systemd");
        a.state_dir = dry_root.path().join("state");
        let dry = install_with_source(&a, &source, "mini_harness", true).unwrap();
        assert!(!dry.wrote);
        assert!(!dry_root.path().join("systemd").exists());
        assert!(!dry_root.path().join("state").exists());

        let out = uninstall(UninstallArgs {
            dry_run: false,
            bin_dir: report.binary_path.parent().unwrap().to_path_buf(),
            systemd_dir: report.unit_path.parent().unwrap().to_path_buf(),
            state_dir: report.token_path.parent().unwrap().to_path_buf(),
        })
        .unwrap();
        assert!(out.wrote);
        assert!(
            out.removed
                .iter()
                .any(|p| p.file_name().is_some_and(|n| n == "mini_harness")),
            "removed: {:?}",
            out.removed
        );
        assert!(!report.token_path.exists());
    }
}
