//! macOS launchd and privacy-permission helpers (R6).
//!
//! The plist generator and TCC parsers are pure and unit tested on Linux. The permission
//! probes call CoreGraphics/ApplicationServices only when compiled for macOS.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::platform::PermissionState;

/// Launchd label and plist file name (com.mini-harness.worker.plist).
pub const LAUNCHD_LABEL: &str = "com.mini-harness.worker";
pub const LAUNCHD_PLIST_NAME: &str = "com.mini-harness.worker.plist";

/// Inputs for a launchd daemon/agent plist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchdConfig {
    pub label: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub working_dir: Option<PathBuf>,
    pub stdout_path: Option<PathBuf>,
    pub stderr_path: Option<PathBuf>,
    pub run_at_load: bool,
    pub keep_alive: bool,
}

impl LaunchdConfig {
    pub fn new(program: PathBuf) -> Self {
        Self {
            label: LAUNCHD_LABEL.to_string(),
            program,
            args: vec!["--service".to_string()],
            working_dir: None,
            stdout_path: None,
            stderr_path: None,
            run_at_load: true,
            keep_alive: true,
        }
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn plist_string(value: &str) -> String {
    format!("        <string>{}</string>", xml_escape(value))
}

/// Builds the launchd plist XML. Includes RunAtLoad and KeepAlive by default.
pub fn build_launchd_plist(cfg: &LaunchdConfig) -> String {
    let mut args = String::new();
    args.push_str("        <array>\n");
    args.push_str(&plist_string(&cfg.program.to_string_lossy()));
    args.push('\n');
    for arg in &cfg.args {
        args.push_str(&plist_string(arg));
        args.push('\n');
    }
    args.push_str("        </array>\n");

    let mut extra = String::new();
    if let Some(dir) = &cfg.working_dir {
        extra.push_str("    <key>WorkingDirectory</key>\n");
        extra.push_str(&plist_string(&dir.to_string_lossy()));
        extra.push('\n');
    }
    if let Some(out) = &cfg.stdout_path {
        extra.push_str("    <key>StandardOutPath</key>\n");
        extra.push_str(&plist_string(&out.to_string_lossy()));
        extra.push('\n');
    }
    if let Some(err) = &cfg.stderr_path {
        extra.push_str("    <key>StandardErrorPath</key>\n");
        extra.push_str(&plist_string(&err.to_string_lossy()));
        extra.push('\n');
    }

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \x20   <key>Label</key>\n{label}\n\
         \x20   <key>ProgramArguments</key>\n{args}\
         \x20   <key>RunAtLoad</key>\n    <{run}/>\n\
         \x20   <key>KeepAlive</key>\n    <{keep}/>\n\
         {extra}</dict>\n\
         </plist>\n",
        label = plist_string(&cfg.label),
        args = args,
        run = if cfg.run_at_load { "true" } else { "false" },
        keep = if cfg.keep_alive { "true" } else { "false" },
        extra = extra,
    )
}

/// Writes the plist into dir with mode 0644 (dry_run only returns the path).
pub fn install_plist(dir: &Path, cfg: &LaunchdConfig, dry_run: bool) -> anyhow::Result<PathBuf> {
    let path = dir.join(LAUNCHD_PLIST_NAME);
    if dry_run {
        return Ok(path);
    }
    fs::create_dir_all(dir)
        .map_err(|e| anyhow::anyhow!("failed to create {}: {e}", dir.display()))?;
    let tmp = dir.join(format!(".{LAUNCHD_PLIST_NAME}.tmp-{}", std::process::id()));
    {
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
        file.write_all(build_launchd_plist(cfg).as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&tmp, &path)
        .map_err(|e| anyhow::anyhow!("failed to install {}: {e}", path.display()))?;
    Ok(path)
}

/// Removes a plist (false when it was already absent).
pub fn uninstall_plist(path: &Path) -> anyhow::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(anyhow::anyhow!(
            "failed to remove {}: {err}",
            path.display()
        )),
    }
}

/// Command argv to load a plist into the system domain.
pub fn launchctl_bootstrap_command(plist: &Path) -> Vec<String> {
    vec![
        "launchctl".to_string(),
        "bootstrap".to_string(),
        "system".to_string(),
        plist.to_string_lossy().into_owned(),
    ]
}

/// Command argv to unload a label from the system domain.
pub fn launchctl_bootout_command(label: &str) -> Vec<String> {
    vec![
        "launchctl".to_string(),
        "bootout".to_string(),
        "system".to_string(),
        format!("/Library/LaunchDaemons/{label}.plist"),
    ]
}

/// TCC permissions relevant to remote support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TccPermission {
    ScreenRecording,
    Accessibility,
}

impl TccPermission {
    pub fn service_name(self) -> &'static str {
        match self {
            Self::ScreenRecording => "kTCCServiceScreenCapture",
            Self::Accessibility => "kTCCServiceAccessibility",
        }
    }

    pub fn pane(self) -> &'static str {
        match self {
            Self::ScreenRecording => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            Self::Accessibility => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
        }
    }
}

/// TCC auth_value mapping: 2 = allowed, 0 = denied, anything else unknown.
pub fn parse_tcc_auth_value(raw: &str) -> PermissionState {
    match raw.trim() {
        "2" | "true" => PermissionState::Granted,
        "0" | "false" => PermissionState::Denied,
        _ => PermissionState::Unknown,
    }
}

/// SQL used to read a client's TCC grant (useful when the caller has Full Disk Access).
pub fn tcc_query_sql(permission: TccPermission, bundle_id: &str) -> String {
    format!(
        "SELECT auth_value FROM access WHERE service='{}' AND client='{}' LIMIT 1;",
        permission.service_name(),
        bundle_id.replace('\'', "''")
    )
}

/// sqlite3 argv that prints the current auth_value.
pub fn tcc_query_command(permission: TccPermission, bundle_id: &str) -> Vec<String> {
    vec![
        "sqlite3".to_string(),
        "/Library/Application Support/com.apple.TCC/TCC.db".to_string(),
        tcc_query_sql(permission, bundle_id),
    ]
}

/// Command argv that opens the matching Privacy pane.
pub fn open_privacy_pane_command(permission: TccPermission) -> Vec<String> {
    vec!["open".to_string(), permission.pane().to_string()]
}

#[cfg(target_os = "macos")]
mod ffi {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        pub fn CGPreflightScreenCaptureAccess() -> bool;
        pub fn CGRequestScreenCaptureAccess() -> bool;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        pub fn AXIsProcessTrusted() -> bool;
    }
}

/// Screen Recording permission (macOS only; Unknown elsewhere).
pub fn screen_recording_status() -> PermissionState {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: documented CoreGraphics preflight call with no arguments.
        if unsafe { ffi::CGPreflightScreenCaptureAccess() } {
            PermissionState::Granted
        } else {
            PermissionState::Denied
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        PermissionState::Unknown
    }
}

/// Prompts for Screen Recording permission (macOS only; no-op elsewhere).
pub fn request_screen_recording() -> PermissionState {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: documented CoreGraphics request call with no arguments.
        if unsafe { ffi::CGRequestScreenCaptureAccess() } {
            PermissionState::Granted
        } else {
            PermissionState::Denied
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        PermissionState::Unknown
    }
}

/// Accessibility permission (macOS only; Unknown elsewhere).
pub fn accessibility_status() -> PermissionState {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: documented ApplicationServices query with no arguments.
        if unsafe { ffi::AXIsProcessTrusted() } {
            PermissionState::Granted
        } else {
            PermissionState::Denied
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        PermissionState::Unknown
    }
}

#[cfg(target_os = "macos")]
pub fn service_manager() -> &'static str {
    "launchd"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_contains_required_keys_and_escapes_xml() {
        let mut cfg = LaunchdConfig::new(PathBuf::from("/usr/local/bin/worker"));
        cfg.args = vec!["--service".into(), "--tag".into(), "a&b".into()];
        cfg.working_dir = Some(PathBuf::from("/var/lib/mini_harness"));
        cfg.stdout_path = Some(PathBuf::from("/var/log/mh.out"));
        cfg.stderr_path = Some(PathBuf::from("/var/log/mh.err"));
        let plist = build_launchd_plist(&cfg);
        assert!(plist.contains("<string>com.mini-harness.worker</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(plist.contains("<key>KeepAlive</key>"));
        assert!(plist.contains("<true/>"));
        assert!(plist.contains("a&amp;b"));
        assert!(!plist.contains("a&b"));
        assert!(plist.contains("/usr/local/bin/worker"));
        assert!(plist.ends_with("</plist>\n"));
    }

    #[test]
    fn plist_install_and_uninstall_are_testable_in_temp_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = LaunchdConfig::new(PathBuf::from("/bin/worker"));
        let path = install_plist(dir.path(), &cfg, false).unwrap();
        assert_eq!(path.file_name().unwrap(), LAUNCHD_PLIST_NAME);
        assert!(path.exists());
        assert!(fs::read_to_string(&path).unwrap().contains(LAUNCHD_LABEL));
        assert!(uninstall_plist(&path).unwrap());
        assert!(!uninstall_plist(&path).unwrap());

        let dry = install_plist(dir.path(), &cfg, true).unwrap();
        assert_eq!(dry, path);
    }

    #[test]
    fn tcc_helpers_and_launchctl_argv_are_well_formed() {
        assert_eq!(parse_tcc_auth_value("2"), PermissionState::Granted);
        assert_eq!(parse_tcc_auth_value("0"), PermissionState::Denied);
        assert_eq!(parse_tcc_auth_value("1"), PermissionState::Unknown);
        assert_eq!(parse_tcc_auth_value(""), PermissionState::Unknown);

        let q = tcc_query_command(TccPermission::ScreenRecording, "com.example.app");
        assert_eq!(q[0], "sqlite3");
        assert!(q[2].contains("kTCCServiceScreenCapture"));
        assert!(q[2].contains("com.example.app"));
        let sql = tcc_query_sql(TccPermission::Accessibility, "a'b");
        assert!(sql.contains("a''b"));

        assert_eq!(
            open_privacy_pane_command(TccPermission::ScreenRecording),
            vec![
                "open".to_string(),
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
                    .to_string()
            ]
        );
        assert_eq!(
            launchctl_bootstrap_command(Path::new(
                "/Library/LaunchDaemons/com.mini-harness.worker.plist"
            )),
            vec![
                "launchctl".to_string(),
                "bootstrap".to_string(),
                "system".to_string(),
                "/Library/LaunchDaemons/com.mini-harness.worker.plist".to_string()
            ]
        );
        assert!(launchctl_bootout_command(LAUNCHD_LABEL)[3].contains(LAUNCHD_LABEL));
    }
}
