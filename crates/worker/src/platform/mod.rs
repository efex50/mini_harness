//! Cross-platform worker abstractions (R5/R6).
//!
//! Everything here is split into pure builders/parsers plus thin, explicit OS actions.
//! The builders run and are unit tested on every host (including Linux CI), so Windows
//! service scripts, PowerShell argv, Windows path guards, launchd plists and TCC parsers
//! stay verified without Windows or macOS runners.

use std::path::PathBuf;

pub mod linux;
pub mod macos;
pub mod windows;

/// Host family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsKind {
    Linux,
    Windows,
    Macos,
    Other,
}

/// Returns the host family at compile time.
pub fn current_os() -> OsKind {
    if cfg!(target_os = "linux") {
        OsKind::Linux
    } else if cfg!(target_os = "windows") {
        OsKind::Windows
    } else if cfg!(target_os = "macos") {
        OsKind::Macos
    } else {
        OsKind::Other
    }
}

/// Minimal OS identification used by inventory/health code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsInfo {
    pub name: String,
    pub version: String,
    pub arch: String,
}

/// Reads the Linux os-release pretty name; other platforms report compile-time values.
pub fn os_info() -> OsInfo {
    let name = {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_to_string("/etc/os-release")
                .ok()
                .and_then(|raw| {
                    raw.lines()
                        .find_map(|line| line.strip_prefix("PRETTY_NAME="))
                        .map(|v| v.trim_matches('"').to_string())
                })
                .unwrap_or_else(|| "Linux".to_string())
        }
        #[cfg(target_os = "macos")]
        {
            "macOS".to_string()
        }
        #[cfg(target_os = "windows")]
        {
            "Windows".to_string()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            std::env::consts::OS.to_string()
        }
    };
    OsInfo {
        name,
        version: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    }
}

/// State of a local permission (e.g. macOS Screen Recording).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionState {
    Granted,
    Denied,
    Unknown,
}

/// How a service starts with its supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceStart {
    Auto,
    Manual,
    Disabled,
}

/// Platform-neutral service description used by the install helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceConfig {
    pub name: String,
    pub display_name: String,
    pub binary: PathBuf,
    pub args: Vec<String>,
    pub state_dir: PathBuf,
    pub account: String,
    pub start: ServiceStart,
}

impl ServiceConfig {
    pub fn new(binary: PathBuf, state_dir: PathBuf) -> Self {
        Self {
            name: "MiniHarnessWorker".to_string(),
            display_name: "mini_harness fleet worker".to_string(),
            binary,
            args: vec!["--service".to_string()],
            state_dir,
            account: "NT AUTHORITY\\LocalService".to_string(),
            start: ServiceStart::Auto,
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux as native;
#[cfg(target_os = "macos")]
pub use macos as native;
#[cfg(target_os = "windows")]
pub use windows as native;
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
pub mod native {
    //! No supervisor integration on this host.
    pub fn service_manager() -> &'static str {
        "none"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_os_matches_the_compiler_target() {
        let os = current_os();
        if cfg!(target_os = "linux") {
            assert_eq!(os, OsKind::Linux);
        } else if cfg!(target_os = "windows") {
            assert_eq!(os, OsKind::Windows);
        } else if cfg!(target_os = "macos") {
            assert_eq!(os, OsKind::Macos);
        }
        assert!(!os_info().arch.is_empty());
    }
}
