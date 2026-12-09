//! Location of the harness account store (credentials) and checks for paths inside it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Overrides the accounts directory when set to a non-empty value.
pub const ACCOUNTS_DIR_ENV: &str = "MINI_HARNESS_ACCOUNTS_DIR";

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

/// True when `path` is the accounts directory or lies inside it. Both the configured and the
/// canonicalized accounts directory are compared, so a symlinked `$HOME` still matches.
pub fn is_account_path(path: &Path) -> bool {
    let Some(accounts) = accounts_dir() else {
        return false;
    };
    is_within(path, &accounts)
        || canonicalize_lenient(&accounts).is_some_and(|canonical| is_within(path, &canonical))
}

fn resolve(
    override_dir: Option<OsString>,
    xdg_data_home: Option<OsString>,
    home: Option<OsString>,
) -> Option<PathBuf> {
    let non_empty = |v: Option<OsString>| v.filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = non_empty(override_dir) {
        return Some(dir);
    }
    if let Some(xdg) = non_empty(xdg_data_home).filter(|p| p.is_absolute()) {
        return Some(xdg.join("mini_harness").join("accounts"));
    }
    let home = non_empty(home)?;
    Some(home.join(".local/share/mini_harness/accounts"))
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
}
