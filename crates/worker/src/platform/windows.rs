//! Windows service, PowerShell and path-confinement helpers (R5).
//!
//! The generators are pure strings and the path guard is pure logic, so they are tested
//! on Linux. The thin action wrappers only run on Windows.

use std::path::{Path, PathBuf};

/// Default Windows service name.
pub const DEFAULT_SERVICE_NAME: &str = "MiniHarnessWorker";
/// Default restricted service account.
pub const DEFAULT_SERVICE_ACCOUNT: &str = "NT AUTHORITY\\LocalService";

/// Description of a Windows service install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceConfig {
    pub name: String,
    pub display_name: String,
    pub binary: PathBuf,
    pub args: Vec<String>,
    pub account: String,
    pub state_dir: PathBuf,
    pub auto_start: bool,
}

impl ServiceConfig {
    pub fn new(binary: PathBuf, state_dir: PathBuf) -> Self {
        Self {
            name: DEFAULT_SERVICE_NAME.to_string(),
            display_name: "mini_harness fleet worker".to_string(),
            binary,
            args: vec!["--service".to_string()],
            account: DEFAULT_SERVICE_ACCOUNT.to_string(),
            state_dir,
            auto_start: true,
        }
    }
}

/// Quotes one Windows command-line argument with double quotes.
pub fn win_quote(value: &str) -> String {
    let escaped = value.replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn command_line(binary: &Path, args: &[String]) -> String {
    let mut parts = vec![win_quote(&binary.to_string_lossy())];
    parts.extend(args.iter().map(|a| win_quote(a)));
    parts.join(" ")
}

/// Builds the sc.exe install script. Uses a restricted account by default and grants it
/// modify rights on the state directory so the worker does not run as LocalSystem.
pub fn build_service_install_script(cfg: &ServiceConfig) -> String {
    let start = if cfg.auto_start { "auto" } else { "demand" };
    let mut lines = vec![
        format!(
            "sc.exe create {} binPath= {} start= {} obj= {} DisplayName= {}",
            win_quote(&cfg.name),
            win_quote(&command_line(&cfg.binary, &cfg.args)),
            start,
            win_quote(&cfg.account),
            win_quote(&cfg.display_name)
        ),
        format!(
            "sc.exe description {} {}",
            win_quote(&cfg.name),
            win_quote("mini_harness fleet worker (remote management agent)")
        ),
        format!(
            "sc.exe failure {} reset= 86400 actions= restart/5000/restart/10000/restart/30000",
            win_quote(&cfg.name)
        ),
        format!(
            "icacls {} /grant {}:(OI)(CI)M",
            win_quote(&cfg.state_dir.to_string_lossy()),
            win_quote(&cfg.account)
        ),
    ];
    if cfg.auto_start {
        lines.push(format!("sc.exe start {}", win_quote(&cfg.name)));
    }
    lines.join("\r\n") + "\r\n"
}

/// Builds the sc.exe uninstall script (stop is best-effort, delete is unconditional).
pub fn build_service_uninstall_script(name: &str) -> String {
    format!(
        "sc.exe stop {}\r\nsc.exe delete {}\r\n",
        win_quote(name),
        win_quote(name)
    )
}

/// PowerShell argv that removes shell quoting ambiguity: the whole script is one argument.
pub fn powershell_argv(script: &str) -> Vec<String> {
    vec![
        "powershell.exe".to_string(),
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-Command".to_string(),
        script.to_string(),
    ]
}

/// Builds a ready-to-run PowerShell command with the required flags.
pub fn powershell_command(script: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    cmd
}

/// Base64-encoded UTF-16LE command for -EncodedCommand (injection-proof).
pub fn powershell_encoded_script(script: &str) -> String {
    let mut utf16 = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    crate::fleet::proto::b64_encode(&utf16)
}

// ---------------------------------------------------------------------------
// Windows path confinement
// ---------------------------------------------------------------------------

/// Strips the extended-length prefix (both drive and UNC forms).
pub fn strict_path_prefix(raw: &str) -> String {
    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Normalizes separators and redundant separators while preserving UNC/drive roots.
pub fn normalize_windows_path(raw: &str) -> String {
    let stripped = strict_path_prefix(raw);
    let replaced = stripped.replace('/', "\\");
    let unc = replaced.starts_with(r"\\");
    let comps: Vec<&str> = replaced.split('\\').filter(|p| !p.is_empty()).collect();
    if unc {
        return format!(r"\\{}", comps.join("\\"));
    }
    if comps.is_empty() {
        return String::new();
    }
    if comps.len() == 1 && comps[0].len() == 2 && comps[0].as_bytes()[1] == b':' {
        return format!("{}\\", comps[0]);
    }
    comps.join("\\")
}

/// True for DOS device names (CON, NUL, COM1-9, LPT1-9, ...).
pub fn is_reserved_windows_name(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim()
        .to_ascii_uppercase();
    matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) || (base.len() == 4
        && (base.starts_with("COM") || base.starts_with("LPT"))
        && base.as_bytes()[3].is_ascii_digit()
        && base.as_bytes()[3] != b'0')
}

fn root_kind(path: &str) -> Result<(&'static str, Vec<String>), String> {
    if path.starts_with(r"\\") {
        let comps: Vec<String> = path
            .trim_start_matches('\\')
            .split('\\')
            .filter(|p| !p.is_empty())
            .map(ToString::to_string)
            .collect();
        if comps.len() < 2 {
            return Err("UNC path needs a server and share".to_string());
        }
        return Ok(("unc", comps));
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let mut comps = vec![path[..2].to_string()];
        comps.extend(
            path[2..]
                .trim_start_matches('\\')
                .split('\\')
                .filter(|p| !p.is_empty())
                .map(ToString::to_string),
        );
        return Ok(("drive", comps));
    }
    Err("path must be absolute (drive letter or UNC)".to_string())
}

fn validate_component(component: &str) -> Result<(), String> {
    if component.is_empty() || component == "." {
        return Ok(());
    }
    if component == ".." {
        return Err("path contains '..'".to_string());
    }
    if component.len() == 2
        && component.as_bytes()[0].is_ascii_alphabetic()
        && component.as_bytes()[1] == b':'
    {
        return Ok(());
    }
    if component.contains(':') {
        return Err("path contains an alternate data stream (:)".to_string());
    }
    if component.ends_with('.') || component.ends_with(' ') {
        return Err("path component has a trailing dot or space".to_string());
    }
    if component
        .chars()
        .any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return Err("path component contains an invalid Windows character".to_string());
    }
    if is_reserved_windows_name(component) {
        return Err(format!(
            "path component {component} is a reserved Windows name"
        ));
    }
    Ok(())
}

fn is_absolute_windows(path: &str) -> bool {
    path.starts_with(r"\\") || (path.len() >= 2 && path.as_bytes()[1] == b':')
}

/// Confines a Windows/UNC path to a workspace root. Component-wise, case-insensitive.
pub fn validate_windows_path(root: &str, candidate: &str) -> Result<PathBuf, String> {
    let root = normalize_windows_path(root);
    let raw = normalize_windows_path(candidate);
    let (kind_of_root, root_comps) = root_kind(&root)?;
    for c in &root_comps {
        validate_component(c)?;
    }
    let (kind_of_raw, mut raw_comps) = if raw.is_empty() {
        (kind_of_root, Vec::new())
    } else if is_absolute_windows(&raw) {
        root_kind(&raw)?
    } else {
        (
            kind_of_root,
            raw.split('\\')
                .filter(|p| !p.is_empty())
                .map(ToString::to_string)
                .collect(),
        )
    };
    if kind_of_raw != kind_of_root {
        return Err("path and workspace root use different path kinds (drive vs UNC)".to_string());
    }
    for c in &raw_comps {
        validate_component(c)?;
    }
    if is_absolute_windows(&raw) {
        if raw_comps.len() < root_comps.len() {
            return Err("path is outside the workspace root".to_string());
        }
        for (a, b) in root_comps.iter().zip(raw_comps.iter()) {
            if !a.eq_ignore_ascii_case(b) {
                return Err("path is outside the workspace root".to_string());
            }
        }
        Ok(PathBuf::from(raw))
    } else {
        let mut joined = root_comps.clone();
        joined.append(&mut raw_comps);
        let prefix = if kind_of_root == "unc" { r"\\" } else { "" };
        Ok(PathBuf::from(format!("{prefix}{}", joined.join("\\"))))
    }
}

/// Convenience wrapper taking Paths.
pub fn confine_windows_path(root: &Path, candidate: &Path) -> Result<PathBuf, String> {
    validate_windows_path(&root.to_string_lossy(), &candidate.to_string_lossy())
}

#[cfg(target_os = "windows")]
pub fn service_manager() -> &'static str {
    "sc.exe"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ServiceConfig {
        ServiceConfig::new(
            PathBuf::from(r"C:\Program Files\mini_harness\worker.exe"),
            PathBuf::from(r"C:\ProgramData\mini_harness"),
        )
    }

    #[test]
    fn service_script_uses_sc_exe_failure_restart_and_restricted_account() {
        let script = build_service_install_script(&cfg());
        assert!(script.contains("sc.exe create"));
        assert!(script.contains("start= auto"));
        assert!(script.contains("NT AUTHORITY\\LocalService"));
        assert!(script.contains("restart/5000"));
        assert!(script.contains("icacls"));
        assert!(!script.contains("LocalSystem"));

        let mut manual = cfg();
        manual.auto_start = false;
        let script = build_service_install_script(&manual);
        assert!(script.contains("start= demand"));
        assert!(!script.contains("sc.exe start"));

        let uninstall = build_service_uninstall_script(DEFAULT_SERVICE_NAME);
        assert!(uninstall.contains("sc.exe stop"));
        assert!(uninstall.contains("sc.exe delete"));
    }

    #[test]
    fn powershell_builder_has_the_required_flags_and_encoded_variant() {
        let argv = powershell_argv("Get-Service MiniHarnessWorker");
        assert_eq!(argv[0], "powershell.exe");
        assert_eq!(&argv[1..4], ["-NoProfile", "-NonInteractive", "-Command"]);
        assert_eq!(argv[4], "Get-Service MiniHarnessWorker");

        let encoded = powershell_encoded_script("Write-Output ok");
        let bytes = crate::fleet::proto::b64_decode(&encoded).unwrap();
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), "Write-Output ok");
    }

    #[test]
    fn path_guard_confines_and_rejects_windows_traps() {
        let root = r"C:\Work\Project";
        assert_eq!(
            validate_windows_path(root, r"C:\Work\Project\sub\a.txt").unwrap(),
            PathBuf::from(r"C:\Work\Project\sub\a.txt")
        );
        assert_eq!(
            validate_windows_path(root, "sub/a.txt").unwrap(),
            PathBuf::from(r"C:\Work\Project\sub\a.txt")
        );
        assert_eq!(
            validate_windows_path(root, r"\\?\C:\Work\Project\a.txt").unwrap(),
            PathBuf::from(r"C:\Work\Project\a.txt")
        );

        // Case-insensitive prefix, component-wise (workspace vs workspace2).
        assert!(validate_windows_path(root, r"c:\work\PROJECT\a.txt").is_ok());
        assert!(validate_windows_path(root, r"C:\Work\Project2\a.txt").is_err());
        assert!(validate_windows_path(root, r"C:\Work\Project\..\secret").is_err());
        assert!(validate_windows_path(root, r"C:\Work\Project\a.txt:stream").is_err());
        assert!(validate_windows_path(root, r"C:\Work\Project\CON.txt").is_err());
        assert!(validate_windows_path(root, r"C:\Work\Project\LPT1").is_err());
        assert!(validate_windows_path(root, r"C:\Work\Project\bad.").is_err());
        assert!(validate_windows_path(root, r"C:\Work\Project\bad ").is_err());
        assert!(validate_windows_path(root, r"D:\Other\a.txt").is_err());
        assert!(validate_windows_path(root, r"\\server\share\a.txt").is_err());
    }

    #[test]
    fn unc_roots_only_accept_unc_children() {
        let root = r"\\fileserver\share\project";
        assert!(validate_windows_path(root, r"\\fileserver\share\project\a.txt").is_ok());
        assert!(validate_windows_path(root, r"\\fileserver\share\project2\a.txt").is_err());
        assert!(validate_windows_path(root, r"\\other\share\a.txt").is_err());
        assert!(validate_windows_path(root, r"C:\local\a.txt").is_err());
        assert!(validate_windows_path(root, r"sub\a.txt").is_ok());
    }
}
