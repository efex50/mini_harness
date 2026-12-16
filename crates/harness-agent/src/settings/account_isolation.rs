use std::path::Path;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

pub use crate::accounts::ConfigMountKind;

const BWRAP_BASE: [&str; 10] = [
    "--die-with-parent",
    "--unshare-pid",
    "--bind",
    "/",
    "/",
    "--dev-bind",
    "/dev",
    "/dev",
    "--proc",
    "/proc",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountIsolationMode {
    #[default]
    Dotfiles,
    Strict,
}

#[derive(Deserialize)]
struct AccountIsolationOnly {
    #[serde(default)]
    account_isolation: AccountIsolationMode,
}

/// Reads only the `account_isolation` key of the settings file at `path`.
/// Missing file or missing key -> Dotfiles. Malformed JSON / unknown value -> Err (fixed, safe message).
pub fn account_isolation_from(path: &Path) -> anyhow::Result<AccountIsolationMode> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AccountIsolationMode::Dotfiles);
        }
        Err(_) => bail!("failed to read settings file for account_isolation"),
    };
    let invalid = || anyhow::anyhow!("invalid settings.json or account_isolation mode");
    // Require a JSON object: serde would otherwise accept `[]` as an all-default struct.
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|_| invalid())?;
    if !value.is_object() {
        return Err(invalid());
    }
    let parsed: AccountIsolationOnly = serde_json::from_value(value).map_err(|_| invalid())?;
    Ok(parsed.account_isolation)
}

/// bwrap argv PREFIX (without the trailing "--" and program), or None when the program runs directly.
/// root = account store root, home = selected account home (None for Host / `target == None`), user_home = $HOME.
/// has_accounts = whether any account is registered (only used for strict Host).
/// bwrap = whether bubblewrap is available. Returns Err (fail closed) when a wrapped row needs bwrap
/// and it is unavailable, or a required path (home / user_home) is missing or not valid UTF-8.
pub fn isolation_prefix(
    mode: AccountIsolationMode,
    target: Option<ConfigMountKind>,
    root: &Path,
    home: Option<&Path>,
    user_home: Option<&Path>,
    has_accounts: bool,
    bwrap: bool,
) -> anyhow::Result<Option<Vec<String>>> {
    use AccountIsolationMode::{Dotfiles, Strict};

    let needs_wrap = match (mode, target) {
        (Dotfiles, None | Some(ConfigMountKind::EnvDir { .. })) => false,
        (Strict, None) => has_accounts,
        (Dotfiles, Some(ConfigMountKind::BindOverHostDotdir { .. }))
        | (
            Strict,
            Some(ConfigMountKind::EnvDir { .. } | ConfigMountKind::BindOverHostDotdir { .. }),
        ) => true,
    };
    if !needs_wrap {
        return Ok(None);
    }

    if !bwrap {
        bail!("bubblewrap (bwrap) is required for this account isolation mode");
    }

    let mut argv: Vec<String> = BWRAP_BASE.iter().map(|s| (*s).to_string()).collect();
    if mode == Strict {
        let root_str = path_str(root, "account root")?;
        argv.extend(["--tmpfs".to_string(), root_str]);
    }

    match target {
        None => {}
        Some(ConfigMountKind::BindOverHostDotdir { host_dotdir }) => {
            let hm = require_path_str(home, "account home")?;
            let dotdir = require_subdir_str(user_home, host_dotdir, "HOME")?;
            argv.extend(["--bind".to_string(), hm, dotdir]);
        }
        Some(ConfigMountKind::EnvDir {
            home_subdir,
            host_dotdir,
            ..
        }) => {
            let cfg = match home_subdir {
                Some(sub) => require_subdir_str(home, sub, "account home")?,
                None => require_path_str(home, "account home")?,
            };
            let dotdir = require_subdir_str(user_home, host_dotdir, "HOME")?;
            argv.extend(["--bind".to_string(), cfg.clone(), cfg]);
            argv.extend(["--tmpfs".to_string(), dotdir]);
        }
    }

    Ok(Some(argv))
}

fn path_str(path: &Path, label: &str) -> anyhow::Result<String> {
    if path.as_os_str().is_empty() {
        bail!("{label} path must not be empty");
    }
    path.to_str()
        .map(str::to_string)
        .with_context(|| format!("{label} path is not valid UTF-8"))
}

fn require_path_str(path: Option<&Path>, label: &str) -> anyhow::Result<String> {
    let p = path.with_context(|| format!("{label} is required for account isolation"))?;
    path_str(p, label)
}

fn require_subdir_str(base: Option<&Path>, child: &str, label: &str) -> anyhow::Result<String> {
    let base = base.with_context(|| format!("{label} is required for account isolation"))?;
    let _ = path_str(base, label)?;
    path_str(&base.join(child), label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{AccountBackend, family_for};
    use crate::settings::HarnessSettings;
    use tempfile::TempDir;

    const HOST: Option<ConfigMountKind> = None;

    fn claude_mount() -> Option<ConfigMountKind> {
        Some(family_for(AccountBackend::Claude).spec().isolation)
    }

    fn agy_mount() -> Option<ConfigMountKind> {
        Some(family_for(AccountBackend::Agy).spec().isolation)
    }

    fn chatgpt_mount() -> Option<ConfigMountKind> {
        Some(family_for(AccountBackend::Chatgpt).spec().isolation)
    }

    fn b0() -> Vec<String> {
        BWRAP_BASE.iter().map(|s| (*s).to_string()).collect()
    }

    fn with_b0(tail: &[&str]) -> Vec<String> {
        let mut out = b0();
        out.extend(tail.iter().map(|s| (*s).to_string()));
        out
    }

    #[test]
    fn settings_defaults_values_roundtrip_and_errors() {
        let dir = TempDir::new().unwrap();

        let missing = dir.path().join("missing.json");
        assert_eq!(
            account_isolation_from(&missing).unwrap(),
            AccountIsolationMode::Dotfiles
        );

        let empty_obj = dir.path().join("empty_obj.json");
        std::fs::write(&empty_obj, "{}").unwrap();
        assert_eq!(
            account_isolation_from(&empty_obj).unwrap(),
            AccountIsolationMode::Dotfiles
        );

        let missing_key = dir.path().join("missing_key.json");
        std::fs::write(
            &missing_key,
            r#"{"compact_model":"haiku","compact_timeout_secs":"ignored"}"#,
        )
        .unwrap();
        assert_eq!(
            account_isolation_from(&missing_key).unwrap(),
            AccountIsolationMode::Dotfiles
        );

        let dotfiles = dir.path().join("dotfiles.json");
        std::fs::write(&dotfiles, r#"{"account_isolation":"dotfiles"}"#).unwrap();
        assert_eq!(
            account_isolation_from(&dotfiles).unwrap(),
            AccountIsolationMode::Dotfiles
        );

        let strict = dir.path().join("strict.json");
        std::fs::write(
            &strict,
            r#"{"account_isolation":"strict","compact_timeout_secs":"ignored"}"#,
        )
        .unwrap();
        assert_eq!(
            account_isolation_from(&strict).unwrap(),
            AccountIsolationMode::Strict
        );

        assert_eq!(
            serde_json::to_string(&AccountIsolationMode::Dotfiles).unwrap(),
            r#""dotfiles""#
        );
        assert_eq!(
            serde_json::to_string(&AccountIsolationMode::Strict).unwrap(),
            r#""strict""#
        );
        let parsed: HarnessSettings =
            serde_json::from_str(r#"{"account_isolation":"strict"}"#).expect("deserialize strict");
        assert_eq!(parsed.account_isolation, AccountIsolationMode::Strict);
        let roundtrip: HarnessSettings =
            serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
        assert_eq!(roundtrip.account_isolation, AccountIsolationMode::Strict);
        assert_eq!(
            HarnessSettings::default().account_isolation,
            AccountIsolationMode::Dotfiles
        );

        for bad in [
            r#"{"account_isolation":"bogus-secret-value"}"#,
            r#"{"account_isolation":"Strict"}"#,
            r#"{"account_isolation":null}"#,
            r#"{"account_isolation":123}"#,
            r#"{"account_isolation":true}"#,
        ] {
            let p = dir.path().join("bad_val.json");
            std::fs::write(&p, bad).unwrap();
            let err = account_isolation_from(&p).unwrap_err().to_string();
            assert!(!err.contains("bogus-secret-value"), "{err}");
            assert!(!err.contains("Strict"), "{err}");
        }

        for malformed in ["", "{bad secret-token", "[]", r#""strict""#] {
            let p = dir.path().join("malformed.json");
            std::fs::write(&p, malformed).unwrap();
            let err = account_isolation_from(&p).unwrap_err().to_string();
            assert!(!err.contains("secret-token"), "{err}");
        }

        let dir_err = account_isolation_from(dir.path()).unwrap_err().to_string();
        assert!(!dir_err.contains(&dir.path().display().to_string()));
    }

    #[test]
    fn isolation_prefix_matrix_and_dotfiles_has_no_tmpfs() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("accounts");
        let home = root.join("acct1");
        let user_home = dir.path().join("user");

        let r = root.to_str().unwrap();
        let hm = home.to_str().unwrap();
        let codex = home.join("codex");
        let c = codex.to_str().unwrap();
        let u_claude_p = user_home.join(".claude");
        let u_claude = u_claude_p.to_str().unwrap();
        let u_gemini_p = user_home.join(".gemini");
        let u_gemini = u_gemini_p.to_str().unwrap();
        let u_codex_p = user_home.join(".codex");
        let u_codex = u_codex_p.to_str().unwrap();

        // Host (without and with accounts)
        for has_accounts in [false, true] {
            assert_eq!(
                isolation_prefix(
                    AccountIsolationMode::Dotfiles,
                    HOST,
                    &root,
                    None,
                    Some(&user_home),
                    has_accounts,
                    true,
                )
                .unwrap(),
                None
            );
        }
        assert_eq!(
            isolation_prefix(
                AccountIsolationMode::Strict,
                HOST,
                &root,
                None,
                None,
                false,
                true,
            )
            .unwrap(),
            None
        );
        assert_eq!(
            isolation_prefix(
                AccountIsolationMode::Strict,
                HOST,
                &root,
                None,
                None,
                true,
                true,
            )
            .unwrap(),
            Some(with_b0(&["--tmpfs", r]))
        );

        // Claude
        assert_eq!(
            isolation_prefix(
                AccountIsolationMode::Dotfiles,
                claude_mount(),
                &root,
                Some(&home),
                Some(&user_home),
                true,
                true,
            )
            .unwrap(),
            None
        );
        assert_eq!(
            isolation_prefix(
                AccountIsolationMode::Strict,
                claude_mount(),
                &root,
                Some(&home),
                Some(&user_home),
                true,
                true,
            )
            .unwrap(),
            Some(with_b0(&[
                "--tmpfs", r, "--bind", hm, hm, "--tmpfs", u_claude
            ]))
        );

        // Gemini
        assert_eq!(
            isolation_prefix(
                AccountIsolationMode::Dotfiles,
                agy_mount(),
                &root,
                Some(&home),
                Some(&user_home),
                true,
                true,
            )
            .unwrap(),
            Some(with_b0(&["--bind", hm, u_gemini]))
        );
        assert_eq!(
            isolation_prefix(
                AccountIsolationMode::Strict,
                agy_mount(),
                &root,
                Some(&home),
                Some(&user_home),
                true,
                true,
            )
            .unwrap(),
            Some(with_b0(&["--tmpfs", r, "--bind", hm, u_gemini]))
        );

        // Codex
        assert_eq!(
            isolation_prefix(
                AccountIsolationMode::Dotfiles,
                chatgpt_mount(),
                &root,
                Some(&home),
                Some(&user_home),
                true,
                true,
            )
            .unwrap(),
            None
        );
        assert_eq!(
            isolation_prefix(
                AccountIsolationMode::Strict,
                chatgpt_mount(),
                &root,
                Some(&home),
                Some(&user_home),
                true,
                true,
            )
            .unwrap(),
            Some(with_b0(&["--tmpfs", r, "--bind", c, c, "--tmpfs", u_codex]))
        );

        // Dotfiles never adds --tmpfs across any target.
        for target in [HOST, claude_mount(), agy_mount(), chatgpt_mount()] {
            for has_accounts in [false, true] {
                let prefix = isolation_prefix(
                    AccountIsolationMode::Dotfiles,
                    target,
                    &root,
                    Some(&home),
                    Some(&user_home),
                    has_accounts,
                    true,
                )
                .unwrap();
                if let Some(args) = prefix {
                    assert!(
                        !args.iter().any(|arg| arg == "--tmpfs"),
                        "unexpected --tmpfs for {target:?}: {args:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn required_mounts_fail_closed_and_direct_rows_skip_bwrap() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("accounts");
        let home = root.join("acct1");
        let user_home = dir.path().join("user");

        // Dotfiles Host/Claude/Codex and Strict Host without accounts need no bwrap.
        for target in [HOST, claude_mount(), chatgpt_mount()] {
            assert_eq!(
                isolation_prefix(
                    AccountIsolationMode::Dotfiles,
                    target,
                    &root,
                    Some(&home),
                    None,
                    true,
                    false,
                )
                .unwrap(),
                None
            );
        }
        assert_eq!(
            isolation_prefix(
                AccountIsolationMode::Strict,
                HOST,
                &root,
                None,
                None,
                false,
                false,
            )
            .unwrap(),
            None
        );

        // Wrapped rows fail closed without bwrap.
        assert!(
            isolation_prefix(
                AccountIsolationMode::Dotfiles,
                agy_mount(),
                &root,
                Some(&home),
                Some(&user_home),
                true,
                false,
            )
            .is_err()
        );
        for target in [HOST, claude_mount(), agy_mount(), chatgpt_mount()] {
            assert!(
                isolation_prefix(
                    AccountIsolationMode::Strict,
                    target,
                    &root,
                    Some(&home),
                    Some(&user_home),
                    true,
                    false,
                )
                .is_err()
            );
        }

        // Strict Claude (and other user-home-mounting rows) fail closed without user_home.
        assert!(
            isolation_prefix(
                AccountIsolationMode::Strict,
                claude_mount(),
                &root,
                Some(&home),
                None,
                true,
                true,
            )
            .is_err()
        );
        assert!(
            isolation_prefix(
                AccountIsolationMode::Dotfiles,
                agy_mount(),
                &root,
                Some(&home),
                None,
                true,
                true,
            )
            .is_err()
        );
        assert!(
            isolation_prefix(
                AccountIsolationMode::Strict,
                agy_mount(),
                &root,
                Some(&home),
                None,
                true,
                true,
            )
            .is_err()
        );
        assert!(
            isolation_prefix(
                AccountIsolationMode::Strict,
                chatgpt_mount(),
                &root,
                Some(&home),
                None,
                true,
                true,
            )
            .is_err()
        );

        // Missing home fails for non-Host wrapped rows.
        for (mode, target) in [
            (AccountIsolationMode::Strict, claude_mount()),
            (AccountIsolationMode::Dotfiles, agy_mount()),
            (AccountIsolationMode::Strict, agy_mount()),
            (AccountIsolationMode::Strict, chatgpt_mount()),
        ] {
            assert!(
                isolation_prefix(mode, target, &root, None, Some(&user_home), true, true,).is_err()
            );
        }

        // Empty paths are rejected where referenced; paths with spaces/tilde stay literal single args.
        assert!(
            isolation_prefix(
                AccountIsolationMode::Strict,
                HOST,
                Path::new(""),
                None,
                None,
                true,
                true,
            )
            .is_err()
        );
        assert!(
            isolation_prefix(
                AccountIsolationMode::Strict,
                claude_mount(),
                &root,
                Some(&home),
                Some(Path::new("")),
                true,
                true,
            )
            .is_err()
        );

        let literal_home = dir.path().join("~user dir");
        let literal_args = isolation_prefix(
            AccountIsolationMode::Dotfiles,
            agy_mount(),
            &root,
            Some(&home),
            Some(&literal_home),
            true,
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            literal_args.last().unwrap(),
            literal_home.join(".gemini").to_str().unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_fail_only_where_required() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = TempDir::new().unwrap();
        let valid_root = dir.path().join("accounts");
        let valid_home = valid_root.join("acct1");
        let valid_user = dir.path().join("user");
        let bad_path = Path::new(OsStr::from_bytes(b"/tmp/\xff"));

        // Direct rows ignore non-UTF-8 paths because no bwrap argv is built.
        assert_eq!(
            isolation_prefix(
                AccountIsolationMode::Dotfiles,
                claude_mount(),
                bad_path,
                Some(bad_path),
                Some(bad_path),
                true,
                false,
            )
            .unwrap(),
            None
        );

        assert!(
            isolation_prefix(
                AccountIsolationMode::Strict,
                HOST,
                bad_path,
                None,
                None,
                true,
                true,
            )
            .is_err()
        );
        assert!(
            isolation_prefix(
                AccountIsolationMode::Dotfiles,
                agy_mount(),
                &valid_root,
                Some(bad_path),
                Some(&valid_user),
                true,
                true,
            )
            .is_err()
        );
        assert!(
            isolation_prefix(
                AccountIsolationMode::Strict,
                chatgpt_mount(),
                &valid_root,
                Some(&valid_home),
                Some(bad_path),
                true,
                true,
            )
            .is_err()
        );
    }
}
