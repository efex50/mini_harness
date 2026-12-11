#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Lifecycle ledger and safe garbage collection for `agy` ACP sessions stored under
//! managed account homes (`<data>/accounts/<account>/antigravity-cli/brain/<session_id>`).

pub mod gc;
pub mod ledger;

pub use gc::{
    GcAction, GcReason, GcReport, LegacyEntry, execute_gc, measure_session_sizes, plan_gc,
    safe_trash, safe_trash_path, scan_legacy_account_brain, sweep_trash,
};
pub use ledger::{AgyLedger, LedgerEntry};

use std::ffi::OsStr;
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

/// Retention tier of an `agy` session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionClass {
    Ephemeral,
    Oneshot,
    Persistent,
}

/// Logical purpose for which an `agy` session was opened.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPurpose {
    Advise,
    Subagent,
    Media,
    Compact,
    DesignPanel,
    Oneshot,
    Main,
    Manager(String),
    Ui(String),
}

impl SessionPurpose {
    /// Returns the retention class for this session purpose.
    pub fn class(&self) -> SessionClass {
        match self {
            Self::Advise | Self::Subagent | Self::Media | Self::Compact | Self::DesignPanel => {
                SessionClass::Ephemeral
            }
            Self::Oneshot => SessionClass::Oneshot,
            Self::Main | Self::Manager(_) | Self::Ui(_) => SessionClass::Persistent,
        }
    }

    /// Returns the canonical string label recorded in the ledger.
    pub fn label(&self) -> String {
        match self {
            Self::Advise => "advise".to_string(),
            Self::Subagent => "subagent".to_string(),
            Self::Media => "media".to_string(),
            Self::Compact => "compact".to_string(),
            Self::DesignPanel => "design_panel".to_string(),
            Self::Oneshot => "oneshot".to_string(),
            Self::Main => "main".to_string(),
            Self::Manager(id) if id.is_empty() => "manager".to_string(),
            Self::Manager(id) => format!("manager:{id}"),
            Self::Ui(id) if id.is_empty() => "ui".to_string(),
            Self::Ui(id) => format!("ui:{id}"),
        }
    }
}

/// Returns `true` when a serialized ledger purpose label refers to an interactive UI session.
pub fn is_ui_purpose(label: &str) -> bool {
    label == "ui" || label.starts_with("ui:")
}

/// Retention thresholds and safety limits governing `agy` session garbage collection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RetentionConfig {
    pub ephemeral_ttl_secs: u64,
    pub ephemeral_failed_ttl_secs: u64,
    pub ephemeral_max_count: usize,
    pub oneshot_ttl_secs: u64,
    pub ui_ttl_secs: u64,
    pub grace_secs: u64,
    pub disk_quota_bytes: u64,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            ephemeral_ttl_secs: 24 * 3600,
            ephemeral_failed_ttl_secs: 7 * 24 * 3600,
            ephemeral_max_count: 200,
            oneshot_ttl_secs: 7 * 24 * 3600,
            ui_ttl_secs: 30 * 24 * 3600,
            grace_secs: 600,
            disk_quota_bytes: 1024 * 1024 * 1024,
        }
    }
}

/// Validates an `agy` session identifier: 1..=64 ASCII characters strictly from `[0-9a-fA-F-]`,
/// starting with a hex digit (rejects `..`, `/`, spaces, empty strings, and leading dashes).
pub fn valid_agy_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    bytes.len() <= 64
        && first.is_ascii_hexdigit()
        && bytes.iter().all(|b| b.is_ascii_hexdigit() || *b == b'-')
}

tokio::task_local! {
    static OPENING_SESSION_PURPOSE: Option<SessionPurpose>;
}

/// Scopes a [`SessionPurpose`] for `agy` sessions opened within `fut`.
pub async fn with_session_purpose<F: Future>(purpose: Option<SessionPurpose>, fut: F) -> F::Output {
    OPENING_SESSION_PURPOSE.scope(purpose, fut).await
}

/// Returns the [`SessionPurpose`] scoped for the currently opening session, if any.
pub fn current_session_purpose() -> Option<SessionPurpose> {
    OPENING_SESSION_PURPOSE
        .try_with(Clone::clone)
        .ok()
        .flatten()
}

/// Default directory for `agy` session metadata (`<data>/agy_sessions`).
pub fn default_agy_sessions_dir() -> anyhow::Result<PathBuf> {
    let data =
        harness_core::paths::data_dir().context("cannot locate data directory (HOME is unset)")?;
    Ok(data.join("agy_sessions"))
}

/// Default path to the `agy` session ledger (`<data>/agy_sessions/ledger.jsonl`).
pub fn default_ledger_path() -> anyhow::Result<PathBuf> {
    Ok(default_agy_sessions_dir()?.join("ledger.jsonl"))
}

/// Seconds since the Unix epoch.
pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(unix)]
pub(crate) fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
pub(crate) fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub(crate) fn check_private_mode(path: &Path, meta: &fs::Metadata) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        bail!(
            "`{}` is accessible to other users (mode {mode:o}); restrict it to the owner",
            path.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn check_private_mode(_path: &Path, _meta: &fs::Metadata) -> anyhow::Result<()> {
    Ok(())
}

/// Creates a directory (and any missing parents) restricted to owner (`0700` on Unix).
pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)?;
    set_mode(path, 0o700)
}

/// Verifies `path` is a real directory (not a symlink) accessible only by its owner.
pub(crate) fn check_private_dir(path: &Path) -> anyhow::Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("cannot inspect `{}`", path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        bail!("`{}` must be a directory and not a symlink", path.display());
    }
    check_private_mode(path, &meta)
}

/// Returns `true` if `path` is inside the user's personal `$HOME/.gemini` directory
/// (comparing both raw and canonicalized forms).
pub(crate) fn is_personal_gemini_path(path: &Path) -> bool {
    let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) else {
        return false;
    };
    let personal = PathBuf::from(home).join(".gemini");
    if path.starts_with(&personal) {
        return true;
    }
    if let Ok(canon_personal) = fs::canonicalize(&personal)
        && path.starts_with(&canon_personal)
    {
        return true;
    }
    false
}

/// Returns `true` if `path` contains a `.gemini` path component, catching simulated or
/// redirected personal `~/.gemini/antigravity-cli` directories regardless of `$HOME`.
pub(crate) fn looks_like_personal_gemini(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(name) if name == OsStr::new(".gemini")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_purpose_class_and_label() {
        assert_eq!(SessionPurpose::Advise.class(), SessionClass::Ephemeral);
        assert_eq!(SessionPurpose::Advise.label(), "advise");
        assert_eq!(SessionPurpose::Subagent.class(), SessionClass::Ephemeral);
        assert_eq!(SessionPurpose::Subagent.label(), "subagent");
        assert_eq!(SessionPurpose::Media.class(), SessionClass::Ephemeral);
        assert_eq!(SessionPurpose::Media.label(), "media");
        assert_eq!(SessionPurpose::Compact.class(), SessionClass::Ephemeral);
        assert_eq!(SessionPurpose::Compact.label(), "compact");
        assert_eq!(SessionPurpose::DesignPanel.class(), SessionClass::Ephemeral);
        assert_eq!(SessionPurpose::DesignPanel.label(), "design_panel");

        assert_eq!(SessionPurpose::Oneshot.class(), SessionClass::Oneshot);
        assert_eq!(SessionPurpose::Oneshot.label(), "oneshot");

        assert_eq!(SessionPurpose::Main.class(), SessionClass::Persistent);
        assert_eq!(SessionPurpose::Main.label(), "main");
        assert_eq!(
            SessionPurpose::Manager("proj-1".into()).class(),
            SessionClass::Persistent
        );
        assert_eq!(
            SessionPurpose::Manager("proj-1".into()).label(),
            "manager:proj-1"
        );
        assert_eq!(SessionPurpose::Manager(String::new()).label(), "manager");
        assert_eq!(
            SessionPurpose::Ui("abcd".into()).class(),
            SessionClass::Persistent
        );
        assert_eq!(SessionPurpose::Ui("abcd".into()).label(), "ui:abcd");
        assert_eq!(SessionPurpose::Ui(String::new()).label(), "ui");
        assert!(is_ui_purpose("ui"));
        assert!(is_ui_purpose("ui:abcd"));
        assert!(!is_ui_purpose("main"));
        assert!(!is_ui_purpose("manager:ui"));
    }

    #[test]
    fn retention_config_defaults() {
        let cfg = RetentionConfig::default();
        assert_eq!(cfg.ephemeral_ttl_secs, 24 * 3600);
        assert_eq!(cfg.ephemeral_failed_ttl_secs, 7 * 24 * 3600);
        assert_eq!(cfg.ephemeral_max_count, 200);
        assert_eq!(cfg.oneshot_ttl_secs, 7 * 24 * 3600);
        assert_eq!(cfg.ui_ttl_secs, 30 * 24 * 3600);
        assert_eq!(cfg.grace_secs, 600);
        assert_eq!(cfg.disk_quota_bytes, 1024 * 1024 * 1024);
    }

    #[test]
    fn valid_agy_session_id_rules() {
        assert!(valid_agy_session_id("d463dafe-0e61-4914-8a27-a3c86a97055b"));
        assert!(valid_agy_session_id("0123456789abcdefABCDEF-"));
        assert!(valid_agy_session_id(&"a".repeat(64)));

        assert!(!valid_agy_session_id(""));
        assert!(!valid_agy_session_id(&"a".repeat(65)));
        assert!(!valid_agy_session_id("../evil"));
        assert!(!valid_agy_session_id("dead/beef"));
        assert!(!valid_agy_session_id("dead beef"));
        assert!(!valid_agy_session_id("-deadbeef"));
        assert!(!valid_agy_session_id("UPPERCASE-ID"));
        assert!(!valid_agy_session_id("dead.beef"));
    }

    #[tokio::test]
    async fn session_purpose_task_local_scoping() {
        assert!(current_session_purpose().is_none());
        with_session_purpose(Some(SessionPurpose::Advise), async {
            assert_eq!(current_session_purpose(), Some(SessionPurpose::Advise));
            with_session_purpose(None, async {
                assert!(current_session_purpose().is_none());
            })
            .await;
            assert_eq!(current_session_purpose(), Some(SessionPurpose::Advise));
        })
        .await;
        assert!(current_session_purpose().is_none());
    }
}
