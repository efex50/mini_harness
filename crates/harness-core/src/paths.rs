//! Location of harness data directories (accounts, telegram state) and checks for paths inside them.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Overrides the accounts directory when set to a non-empty value.
pub const ACCOUNTS_DIR_ENV: &str = "MINI_HARNESS_ACCOUNTS_DIR";

/// Overrides the config directory when set to a non-empty value.
pub const CONFIG_DIR_ENV: &str = "MINI_HARNESS_CONFIG_DIR";

/// Overrides the Main Agent role candidates JSON file path when set to a non-empty value.
pub const ROLE_CANDIDATES_PATH_ENV: &str = "MINI_HARNESS_ROLE_CANDIDATES_PATH";

/// Filename for the human-owned Main Agent role candidate list.
pub const ROLE_CANDIDATES_FILE: &str = "role_candidates.json";

/// Overrides the host-owned secret file policy JSON path when set to a non-empty value.
pub const SECRET_POLICY_PATH_ENV: &str = "MINI_HARNESS_SECRET_POLICY_PATH";

/// Filename for the host-owned secret file policy override file (`<config_dir>/secret_policy.json`).
pub const SECRET_POLICY_FILE: &str = "secret_policy.json";

/// Serializes unit tests in this crate that temporarily mutate process-wide environment variables.
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Resolves an application directory using the first nonblank input.
///
/// The override is used directly. The XDG directory gets a `mini_harness` suffix,
/// and the home directory gets `home_subpath` followed by `mini_harness`.
/// Relative inputs and the original bytes of nonblank inputs are preserved.
/// If no directory is available, returns the relative path `.mini_harness`.
pub fn resolve_app_dir(
    override_dir: Option<&OsStr>,
    xdg_dir: Option<&OsStr>,
    home: Option<&OsStr>,
    home_subpath: &[&str],
) -> PathBuf {
    if let Some(dir) = non_empty_os_str(override_dir) {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = non_empty_os_str(xdg_dir) {
        return PathBuf::from(xdg).join("mini_harness");
    }
    if let Some(home_dir) = non_empty_os_str(home) {
        let mut path = PathBuf::from(home_dir);
        for segment in home_subpath {
            path.push(segment);
        }
        return path.join("mini_harness");
    }
    PathBuf::from(".mini_harness")
}

fn non_empty_os_str(val: Option<&OsStr>) -> Option<&OsStr> {
    val.filter(|s| !s.to_string_lossy().trim().is_empty())
}

/// Base harness data directory, or `None` when no location can be determined.
///
/// Resolution order: `$XDG_DATA_HOME/mini_harness` when `XDG_DATA_HOME` is an absolute path, then
/// `$HOME/.local/share/mini_harness` when `HOME` is non-empty. Empty values (and relative
/// `XDG_DATA_HOME`) are ignored. Never falls back to a temporary directory.
pub fn data_dir() -> Option<PathBuf> {
    resolve_data_dir(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
}

/// Directory holding account credentials, or `None` when no location can be determined.
///
/// Resolution order: `$MINI_HARNESS_ACCOUNTS_DIR` when non-empty, then
/// `$XDG_DATA_HOME/mini_harness/accounts` when `XDG_DATA_HOME` is an absolute path, then
/// `$HOME/.local/share/mini_harness/accounts` when `HOME` is non-empty. Empty values (and
/// relative `XDG_DATA_HOME`) are ignored. Never falls back to a temporary directory.
pub fn accounts_dir() -> Option<PathBuf> {
    resolve(
        std::env::var_os(ACCOUNTS_DIR_ENV),
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("HOME"),
    )
}

/// Base harness config directory, or `None` when no location can be determined.
///
/// Resolution order: `$MINI_HARNESS_CONFIG_DIR` when non-empty, then
/// `$XDG_CONFIG_HOME/mini_harness` when `XDG_CONFIG_HOME` is an absolute path, then
/// `$HOME/.config/mini_harness` when `HOME` is non-empty. Never falls back to a temporary dir.
pub fn config_dir() -> Option<PathBuf> {
    resolve_config_dir(
        std::env::var_os(CONFIG_DIR_ENV),
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

/// Primary Main Agent role candidate list path:
/// `$MINI_HARNESS_ROLE_CANDIDATES_PATH`, else `<config_dir>/server/main_agent/role_candidates.json`.
pub fn main_agent_role_candidates_path() -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os(ROLE_CANDIDATES_PATH_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        return Some(override_path);
    }
    config_dir().map(|d| {
        d.join("server")
            .join("main_agent")
            .join(ROLE_CANDIDATES_FILE)
    })
}

/// Alternate Main Agent role candidate list path used by default `serve` layouts without a
/// `server/` subdirectory: `<config_dir>/main_agent/role_candidates.json`.
pub fn fallback_main_agent_role_candidates_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("main_agent").join(ROLE_CANDIDATES_FILE))
}

/// True when `path` points to a human-owned Main Agent `role_candidates.json` file.
///
/// Matches the configured primary/fallback paths (and their canonicalized equivalents), the
/// equivalent `<data_dir>` locations, and any `<...>/main_agent/role_candidates.json` path so
/// custom `--token-store` layouts are also write-protected against LLM/subagent mutations.
pub fn is_role_candidates_path(path: &Path) -> bool {
    if matches_file_or_canonical(path, main_agent_role_candidates_path())
        || matches_file_or_canonical(path, fallback_main_agent_role_candidates_path())
        || matches_file_or_canonical(
            path,
            data_dir().map(|d| {
                d.join("server")
                    .join("main_agent")
                    .join(ROLE_CANDIDATES_FILE)
            }),
        )
        || matches_file_or_canonical(
            path,
            data_dir().map(|d| d.join("main_agent").join(ROLE_CANDIDATES_FILE)),
        )
    {
        return true;
    }
    path.file_name().and_then(|n| n.to_str()) == Some(ROLE_CANDIDATES_FILE)
        && path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some("main_agent")
}

/// Host-owned secret policy JSON path:
/// `$MINI_HARNESS_SECRET_POLICY_PATH`, else `<config_dir>/secret_policy.json`.
pub fn host_secret_policy_path() -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os(SECRET_POLICY_PATH_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        return Some(override_path);
    }
    config_dir().map(|d| d.join(SECRET_POLICY_FILE))
}

/// True when `path` points to the host-owned `secret_policy.json` file.
pub fn is_host_secret_policy_path(path: &Path) -> bool {
    matches_file_or_canonical(path, host_secret_policy_path())
}

/// Directory holding Telegram state (including `acl.json`), or `None` when no data directory
/// can be determined.
pub fn telegram_dir() -> Option<PathBuf> {
    data_dir().map(|d| d.join("telegram"))
}

/// True when `path` is the accounts directory or lies inside it. Both the configured and the
/// canonicalized accounts directory are compared, so a symlinked `$HOME` still matches.
pub fn is_account_path(path: &Path) -> bool {
    is_within_dir_or_canonical(path, accounts_dir())
}

/// True when `path` is the telegram state directory or lies inside it. Both the configured and
/// the canonicalized telegram directory are compared, so a symlinked `$HOME` still matches.
pub fn is_telegram_path(path: &Path) -> bool {
    is_within_dir_or_canonical(path, telegram_dir())
}

fn is_within_dir_or_canonical(path: &Path, dir: Option<PathBuf>) -> bool {
    let Some(dir) = dir else {
        return false;
    };
    is_within(path, &dir)
        || canonicalize_lenient(&dir).is_some_and(|canonical| is_within(path, &canonical))
}

fn matches_file_or_canonical(path: &Path, target: Option<PathBuf>) -> bool {
    let Some(target) = target else {
        return false;
    };
    path == target || canonicalize_lenient(&target).is_some_and(|canonical| path == canonical)
}

fn resolve_config_dir(
    override_dir: Option<OsString>,
    xdg_config_home: Option<OsString>,
    home: Option<OsString>,
) -> Option<PathBuf> {
    let non_empty = |v: Option<OsString>| v.filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = non_empty(override_dir) {
        return Some(dir);
    }
    if let Some(xdg) = non_empty(xdg_config_home).filter(|p| p.is_absolute()) {
        return Some(xdg.join("mini_harness"));
    }
    let home = non_empty(home)?;
    Some(home.join(".config/mini_harness"))
}

fn resolve_data_dir(xdg_data_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let non_empty = |v: Option<OsString>| v.filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(xdg) = non_empty(xdg_data_home).filter(|p| p.is_absolute()) {
        return Some(xdg.join("mini_harness"));
    }
    let home = non_empty(home)?;
    Some(home.join(".local/share/mini_harness"))
}

fn resolve(
    override_dir: Option<OsString>,
    xdg_data_home: Option<OsString>,
    home: Option<OsString>,
) -> Option<PathBuf> {
    if let Some(dir) = override_dir.filter(|v| !v.is_empty()).map(PathBuf::from) {
        return Some(dir);
    }
    resolve_data_dir(xdg_data_home, home).map(|d| d.join("accounts"))
}

/// Component-wise containment, so `accounts-other` is not inside `accounts`.
fn is_within(path: &Path, accounts: &Path) -> bool {
    path.starts_with(accounts)
}

/// Canonicalizes `dir` even when it does not exist yet: the deepest existing ancestor is
/// canonicalized and the missing tail is re-appended.
fn canonicalize_lenient(dir: &Path) -> Option<PathBuf> {
    let mut tail = Vec::new();
    let mut cur = dir;
    loop {
        if let Ok(mut canonical) = std::fs::canonicalize(cur) {
            canonical.extend(tail.iter().rev());
            return Some(canonical);
        }
        tail.push(cur.file_name()?);
        cur = cur.parent()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(s: &str) -> Option<OsString> {
        Some(OsString::from(s))
    }

    #[test]
    fn resolve_app_dir_accepts_relative_xdg_and_ignores_blank_inputs() {
        let blank = Some(OsStr::new(" \t"));
        let home = Some(OsStr::new("home"));
        let xdg = OsStr::new(" relative-xdg ");
        assert_eq!(
            resolve_app_dir(blank, Some(xdg), home, &[".local", "state"]),
            PathBuf::from(xdg).join("mini_harness")
        );
        assert_eq!(
            resolve_app_dir(blank, Some(OsStr::new("")), home, &[".local", "state"]),
            PathBuf::from("home/.local/state/mini_harness")
        );
        assert_eq!(
            resolve_app_dir(blank, blank, blank, &[".config"]),
            PathBuf::from(".mini_harness")
        );
        assert_eq!(
            resolve_app_dir(None, None, None, &[".config"]),
            PathBuf::from(".mini_harness")
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_app_dir_preserves_non_utf8_paths() {
        use std::os::unix::ffi::OsStrExt;

        let dir = OsStr::from_bytes(b" \xff ");
        let xdg = Some(OsStr::new("xdg"));
        assert_eq!(
            resolve_app_dir(Some(dir), xdg, None, &[".config"]),
            PathBuf::from(dir)
        );
        assert_eq!(
            resolve_app_dir(None, Some(dir), None, &[".config"]),
            PathBuf::from(dir).join("mini_harness")
        );
        assert_eq!(
            resolve_app_dir(None, None, Some(dir), &[".config"]),
            PathBuf::from(dir).join(".config/mini_harness")
        );
    }

    #[test]
    fn resolve_precedence_and_empty_handling() {
        let home_default = Some(PathBuf::from("/h/.local/share/mini_harness/accounts"));
        assert_eq!(
            resolve(os("/o"), os("/x"), os("/h")),
            Some(PathBuf::from("/o"))
        );
        assert_eq!(
            resolve(os(""), os("/x"), os("/h")),
            Some(PathBuf::from("/x/mini_harness/accounts"))
        );
        assert_eq!(resolve(None, os("rel"), os("/h")), home_default);
        assert_eq!(resolve(None, os(""), os("/h")), home_default);
        assert_eq!(resolve(os(""), None, os("/h")), home_default);
        assert_eq!(resolve(None, None, os("")), None);
        assert_eq!(resolve(None, None, None), None);
        assert_eq!(resolve(os(""), os(""), None), None);
        assert_eq!(
            resolve_data_dir(os("/x"), os("/h")),
            Some(PathBuf::from("/x/mini_harness"))
        );
        assert_eq!(
            resolve_data_dir(os("rel"), os("/h")),
            Some(PathBuf::from("/h/.local/share/mini_harness"))
        );
        assert_eq!(resolve_data_dir(None, None), None);
    }

    #[test]
    fn is_within_matches_dir_and_children_only() {
        let accounts = Path::new("/data/mini_harness/accounts");
        assert!(is_within(accounts, accounts));
        assert!(is_within(&accounts.join("alice/token.json"), accounts));
        assert!(!is_within(
            Path::new("/data/mini_harness/accounts-other/x"),
            accounts
        ));
        assert!(!is_within(Path::new("/data/mini_harness"), accounts));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_parent_matches_canonical_accounts_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let real = base.join("real_home");
        let real_accounts = real.join(".local/share/mini_harness/accounts");
        std::fs::create_dir_all(&real_accounts).unwrap();
        std::os::unix::fs::symlink(&real, base.join("home_link")).unwrap();

        // Existing accounts dir reached through a symlinked parent canonicalizes to the target.
        let via_link = base.join("home_link/.local/share/mini_harness/accounts");
        let canonical = canonicalize_lenient(&via_link).unwrap();
        assert_eq!(canonical, real_accounts);
        assert!(is_within(&real_accounts.join("alice.json"), &canonical));

        // Missing accounts dir under a symlinked parent keeps its missing tail.
        let missing = canonicalize_lenient(&base.join("home_link/new/accounts")).unwrap();
        assert_eq!(missing, real.join("new/accounts"));
    }

    #[test]
    fn resolve_config_dir_and_role_candidates_detection() {
        assert_eq!(
            resolve_config_dir(os("/cfg"), os("/x"), os("/h")),
            Some(PathBuf::from("/cfg"))
        );
        assert_eq!(
            resolve_config_dir(os(""), os("/x"), os("/h")),
            Some(PathBuf::from("/x/mini_harness"))
        );
        assert_eq!(
            resolve_config_dir(None, os("rel"), os("/h")),
            Some(PathBuf::from("/h/.config/mini_harness"))
        );
        assert_eq!(resolve_config_dir(None, None, None), None);

        assert!(is_role_candidates_path(Path::new(
            "/home/u/.config/mini_harness/server/main_agent/role_candidates.json"
        )));
        assert!(is_role_candidates_path(Path::new(
            "/srv/custom/main_agent/role_candidates.json"
        )));
        assert!(!is_role_candidates_path(Path::new(
            "/srv/custom/other/role_candidates.json"
        )));
        assert!(!is_role_candidates_path(Path::new(
            "/srv/custom/main_agent/notes.md"
        )));
    }
}
