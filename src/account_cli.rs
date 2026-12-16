use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use mini_harness::accounts::{self, Account, AccountBackend, AccountStore};

/// How often `agy` is checked for exit or for a completed login.
const AGY_LOGIN_POLL: Duration = Duration::from_millis(1500);
/// How long an `agy` login may take before it is abandoned.
const AGY_LOGIN_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(clap::Subcommand, Debug)]
pub enum AccountCommand {
    /// Register a new isolated account and run its interactive login
    Add {
        name: String,
        #[arg(long, value_enum)]
        backend: AccountBackend,
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Skip interactive login (register disabled)
        #[arg(long, default_value_t = false)]
        no_login: bool,
    },
    /// List registered accounts
    List {
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Check login/health status for one or all accounts
    Check {
        name: Option<String>,
    },
    /// Show provider quotas (5h / 7d) per account
    Usage {
        name: Option<String>,
        #[arg(long, default_value_t = false)]
        json: bool,
        /// Also show local token/cost totals and the routing weight table
        #[arg(long, short = 'v', default_value_t = false)]
        verbose: bool,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    /// Replace tags on an account
    Tag {
        name: String,
        tags: Vec<String>,
    },
    /// Set failover priority (lower runs first; default 100)
    Priority {
        name: String,
        #[arg(allow_negative_numbers = false)]
        priority: i32,
    },
    Remove {
        name: String,
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
    /// Launch the account's native interactive CLI (`claude` TUI, `agy` REPL, or `codex`) with no sandbox restrictions
    Cli {
        /// Account name (e.g. `efe-gemini`, `efe`)
        name: String,
        /// Optional arguments passed through to `claude`, `agy`, or `codex` (after `--`)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

pub async fn run(cmd: AccountCommand) -> Result<()> {
    match cmd {
        AccountCommand::Add {
            name,
            backend,
            tags,
            no_login,
        } => {
            refuse_if_subagent()?;
            add(&name, backend, &tags, no_login).await
        }
        AccountCommand::List { json } => list(json),
        AccountCommand::Check { name } => check_cmd(name.as_deref()).await,
        AccountCommand::Usage {
            name,
            json,
            verbose,
        } => usage_cmd(name.as_deref(), json, verbose).await,
        AccountCommand::Enable { name } => {
            refuse_if_subagent()?;
            open_store()?.set_enabled(&name, true)?;
            println!("enabled '{name}'");
            Ok(())
        }
        AccountCommand::Disable { name } => {
            refuse_if_subagent()?;
            open_store()?.set_enabled(&name, false)?;
            println!("disabled '{name}'");
            Ok(())
        }
        AccountCommand::Tag { name, tags } => {
            refuse_if_subagent()?;
            let set: BTreeSet<String> = tags.iter().cloned().collect();
            open_store()?.set_tags(&name, set)?;
            println!("tags for '{name}' set to: {}", tags.join(", "));
            Ok(())
        }
        AccountCommand::Priority { name, priority } => {
            refuse_if_subagent()?;
            open_store()?.set_priority(&name, priority)?;
            println!("priority of '{name}' set to {priority}");
            Ok(())
        }
        AccountCommand::Remove { name, yes } => {
            refuse_if_subagent()?;
            if !yes {
                bail!("refusing to remove '{name}' without --yes");
            }
            open_store()?.remove(&name)?;
            println!("removed '{name}'");
            Ok(())
        }
        AccountCommand::Cli { name, args } => cli_cmd(&name, &args),
    }
}

/// Mutations and interactive launches are human-only: refuse when running inside a subagent.
fn refuse_if_subagent() -> Result<()> {
    let depth = std::env::var("MINI_HARNESS_SUBAGENT_DEPTH")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    refuse_if_subagent_depth(depth)
}

fn refuse_if_subagent_depth(depth: u32) -> Result<()> {
    if depth > 0 {
        bail!("account mutations are human-only; refusing inside a subagent");
    }
    Ok(())
}

fn command_with_inherited_stdio(
    program: &str,
    args: &[String],
    env_remove: &[&str],
    env_set: &[(String, String)],
) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    for key in env_remove {
        cmd.env_remove(key);
    }
    for (key, val) in env_set {
        cmd.env(key, val);
    }
    cmd
}

fn open_store() -> Result<AccountStore> {
    AccountStore::open_default()
}

fn target_accounts(store: &AccountStore, name: Option<&str>) -> Result<Vec<Account>> {
    match name {
        Some(n) => {
            let acc = store
                .get(n)?
                .ok_or_else(|| anyhow::anyhow!("unknown account '{n}'"))?;
            Ok(vec![acc])
        }
        None => store.list(),
    }
}

async fn add(name: &str, backend: AccountBackend, tags: &[String], no_login: bool) -> Result<()> {
    let store = open_store()?;
    let tag_set: BTreeSet<String> = tags.iter().cloned().collect();
    let poll_repl =
        accounts::family_for(backend).spec().login_mode == accounts::LoginMode::InteractiveReplPoll;
    let account = store.add(name, backend, tag_set)?;

    if no_login {
        println!("registered '{name}' (disabled; login skipped with --no-login)");
        return Ok(());
    }

    let plan = accounts::login_plan(&store, &account).await?;
    let mut cmd =
        command_with_inherited_stdio(&plan.program, &plan.args, &plan.env_remove, &plan.env_set);
    if poll_repl {
        // `agy` stays in an interactive REPL after sign-in, so waiting on its exit would hang.
        match cmd.spawn() {
            Ok(mut child) => wait_for_agy_login(&store, &account, &mut child, name).await,
            Err(err) => eprintln!("warning: could not start login for '{name}': {err}"),
        }
    } else {
        // `claude auth login` and `codex login --device-auth` exit on their own once the login
        // completes.
        match cmd.status() {
            Ok(status) if status.success() => {}
            Ok(status) => {
                eprintln!("warning: login for '{name}' exited with {status}; checking anyway")
            }
            Err(err) => eprintln!("warning: could not start login for '{name}': {err}"),
        }
    }

    let report = accounts::check(&store, &account).await?;
    if report.logged_in {
        store.set_enabled(name, true)?;
        println!("'{name}' is logged in and enabled");
    } else {
        println!(
            "'{name}' is registered but not logged in ({}); it remains disabled",
            report.detail
        );
    }
    Ok(())
}

/// Polls a running `agy` login until the process exits, the account reports logged in, or the
/// timeout passes. A REPL that is still running after a successful check is killed here.
async fn wait_for_agy_login(
    store: &AccountStore,
    account: &Account,
    child: &mut Child,
    name: &str,
) {
    let deadline = Instant::now() + AGY_LOGIN_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(err) => {
                eprintln!("warning: could not poll login for '{name}': {err}");
                stop_child(child);
                return;
            }
        }
        if accounts::check(store, account)
            .await
            .is_ok_and(|r| r.logged_in)
        {
            stop_child(child);
            return;
        }
        if Instant::now() >= deadline {
            eprintln!("warning: login for '{name}' timed out after 10 minutes");
            stop_child(child);
            return;
        }
        tokio::time::sleep(AGY_LOGIN_POLL).await;
    }
}

fn stop_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn list(json_out: bool) -> Result<()> {
    let store = open_store()?;
    let mut summaries = store.summaries()?;
    // Same order as Failover selection: priority ASC, then name.
    summaries.sort_by(|a, b| (a.priority, &a.name).cmp(&(b.priority, &b.name)));
    if json_out {
        println!("{}", serde_json::to_string_pretty(&summaries)?);
        return Ok(());
    }
    if summaries.is_empty() {
        println!("No accounts registered.");
        return Ok(());
    }
    for r in &summaries {
        let tags: Vec<&str> = r.tags.iter().map(String::as_str).collect();
        let cooldown = r
            .cooldown_until
            .map(|ts| format!(" cooldown_until={ts}"))
            .unwrap_or_default();
        println!(
            "{}\tpriority={}\t{}\t{}\t[{}]{}",
            r.name,
            r.priority,
            if r.enabled { "enabled" } else { "disabled" },
            r.backend.label(),
            tags.join(","),
            cooldown
        );
    }
    Ok(())
}

async fn check_cmd(name: Option<&str>) -> Result<()> {
    let store = open_store()?;
    for acc in target_accounts(&store, name)? {
        match accounts::check(&store, &acc).await {
            Ok(c) => println!(
                "{}: {} — {}",
                acc.name,
                if c.logged_in {
                    "logged in"
                } else {
                    "not logged in"
                },
                c.detail
            ),
            Err(err) => println!("{}: error: {err:#}", acc.name),
        }
    }
    Ok(())
}

async fn usage_cmd(name: Option<&str>, json_out: bool, verbose: bool) -> Result<()> {
    let store = open_store()?;
    let rows = accounts::usage_report(&store, name).await?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("No accounts registered.");
        return Ok(());
    }
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    print!(
        "{}",
        accounts::format_account_usage_text(&rows, now_unix, verbose)
    );
    if verbose {
        print_cache_robin_weights(&store, &rows, now_unix);
        print_role_candidates_summary(&store);
    }
    Ok(())
}

/// Prints the weighted `cache_robin` routing table per account family when that strategy is
/// active. For `agy`, prints separate tables for the independent `gemini` and `claude/gpt`
/// quota groups so displayed 5h/7d percentages and exhausted/cooling states match actual routing.
/// Display only: reads the registry, state and cached quota, never credentials; errors are ignored.
fn print_cache_robin_weights(store: &AccountStore, rows: &[accounts::AccountUsage], now_unix: u64) {
    let settings = mini_harness::settings::load_settings();
    if settings.account_strategy != accounts::AccountStrategy::CacheRobin {
        return;
    }
    let tuning = accounts::CacheRobinTuning::from_settings(&settings.cache_robin);
    let mut families: Vec<AccountBackend> = Vec::new();
    for row in rows {
        if !families.contains(&row.backend) {
            families.push(row.backend);
        }
    }
    for family in families {
        let quota_groups = accounts::family_for(family).spec().quota_groups;
        let groups: Vec<(&str, Option<&str>)> = if quota_groups.is_empty() {
            vec![(family.label(), None)]
        } else {
            quota_groups
                .iter()
                .map(|g| (g.display_title, Some(g.sample_model)))
                .collect()
        };
        for (title, model_hint) in groups {
            if let Ok(weights) =
                accounts::explain_cache_robin(store, family, model_hint, now_unix, tuning)
                && !weights.is_empty()
            {
                println!();
                print!(
                    "{}",
                    accounts::format_cache_robin_weights_titled(title, &weights, &tuning)
                );
            }
        }
    }
}

/// Prints the effective role candidate lists (`coder`, `designer`, `fast`, `research`), their
/// source (`main_agent json` / `settings.json` / `default`), per-candidate status, and active pick.
fn print_role_candidates_summary(store: &AccountStore) {
    let settings = if cfg!(test) {
        mini_harness::settings::HarnessSettings::default()
    } else {
        mini_harness::settings::load_settings()
    };
    let loaded = if cfg!(test) {
        mini_harness::settings::load_role_candidates_from(None, &settings)
    } else {
        mini_harness::settings::load_effective_role_candidates(&settings)
    };
    let report = mini_harness::tools::roles::format_role_candidates_report_with_eval(
        &settings,
        &loaded,
        |backend, model, acct| {
            mini_harness::tools::roles::candidate_eval_in_store(
                Some(store),
                &settings,
                backend,
                model,
                acct,
            )
        },
    );
    println!();
    print!("{report}");
}

/// Launch specification for an unrestricted interactive account CLI (`claude`, `agy`, or `codex`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct CliLaunchPlan {
    program: String,
    args: Vec<String>,
    env_set: Vec<(String, String)>,
    env_remove: Vec<&'static str>,
}

/// Builds an unrestricted interactive CLI launch plan for `backend`.
///
/// Keeps real `$HOME`, `$PWD`, network, and system tools accessible while isolating only the
/// provider's auth/config directory.
fn build_cli_launch_plan(
    backend: AccountBackend,
    account_dir: &Path,
    user_home: &Path,
    extra_args: &[String],
) -> Result<CliLaunchPlan> {
    if account_dir.as_os_str().is_empty() {
        bail!("account directory path cannot be empty");
    }
    let spec = accounts::family_for(backend).spec();
    match spec.isolation {
        accounts::ConfigMountKind::EnvDir { env_var, .. } => {
            let cfg_dir = spec.isolation.config_dir(account_dir);
            let cfg_dir_str = path_str(&cfg_dir)?;
            Ok(CliLaunchPlan {
                program: spec.cli_program.to_string(),
                args: extra_args.to_vec(),
                env_set: vec![(env_var.to_string(), cfg_dir_str)],
                env_remove: accounts::all_named_env_remove().to_vec(),
            })
        }
        accounts::ConfigMountKind::BindOverHostDotdir { host_dotdir } => {
            if user_home.as_os_str().is_empty() {
                bail!("HOME must be set for {} accounts", spec.id);
            }
            let account_dir_str = path_str(account_dir)?;
            let host_target = path_str(&user_home.join(host_dotdir))?;
            let mut args = vec![
                "--dev-bind".to_string(),
                "/".to_string(),
                "/".to_string(),
                "--bind".to_string(),
                account_dir_str,
                host_target,
                "--".to_string(),
                spec.cli_program.to_string(),
            ];
            args.extend(extra_args.iter().cloned());
            Ok(CliLaunchPlan {
                program: "bwrap".to_string(),
                args,
                env_set: Vec::new(),
                env_remove: accounts::all_named_env_remove().to_vec(),
            })
        }
    }
}

fn cli_cmd(name: &str, args: &[String]) -> Result<()> {
    refuse_if_subagent()?;
    let store = open_store()?;
    let user_home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    let path_env = std::env::var_os("PATH");
    cli_cmd_with(
        &store,
        user_home.as_deref(),
        path_env.as_deref(),
        name,
        args,
    )
}

fn cli_cmd_with(
    store: &AccountStore,
    user_home: Option<&Path>,
    path_env: Option<&OsStr>,
    name: &str,
    args: &[String],
) -> Result<()> {
    let account = store
        .get(name)?
        .with_context(|| format!("unknown account '{name}'"))?;
    accounts::validate_name(&account.name)?;
    let account_dir = store.home(&account.name);
    check_private_dir(&account_dir)?;
    let spec = accounts::family_for(account.backend).spec();
    if let accounts::ConfigMountKind::EnvDir {
        home_subdir: Some(sub),
        ..
    } = spec.isolation
    {
        check_private_dir(&account_dir.join(sub))?;
    }

    let user_home_path = user_home.unwrap_or_else(|| Path::new(""));
    let plan = build_cli_launch_plan(account.backend, &account_dir, user_home_path, args)?;
    if let accounts::ConfigMountKind::BindOverHostDotdir { host_dotdir } = spec.isolation
        && !has_binary_in_path("bwrap", path_env)
    {
        bail!(
            "`bwrap` (bubblewrap) was not found in PATH; `bwrap` is required to bind `~/{host_dotdir}` for named `{}` accounts",
            spec.id
        );
    }

    let cmd =
        command_with_inherited_stdio(&plan.program, &plan.args, &plan.env_remove, &plan.env_set);
    run_inherited_command(cmd, &plan.program, account.backend)
}

fn run_inherited_command(mut cmd: Command, program: &str, backend: AccountBackend) -> Result<()> {
    let status = match cmd.status() {
        Ok(status) => status,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let spec = accounts::family_for(backend).spec();
            if let accounts::ConfigMountKind::BindOverHostDotdir { host_dotdir } = spec.isolation
                && program == "bwrap"
            {
                bail!(
                    "`bwrap` (bubblewrap) was not found in PATH; `bwrap` is required to bind `~/{host_dotdir}` for named `{}` accounts",
                    spec.id
                );
            }
            bail!("`{program}` was not found in PATH; install it or ensure it is on PATH");
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to launch `{program}`"));
        }
    };
    if !status.success() {
        match status.code() {
            Some(code) => bail!("`{program}` exited with status {code}"),
            None => bail!("`{program}` terminated by signal"),
        }
    }
    Ok(())
}

fn path_str(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_string)
        .with_context(|| format!("path `{}` is not valid UTF-8", path.display()))
}

/// Fails unless `path` is a real directory accessible only by its owner.
fn check_private_dir(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("cannot inspect `{}`", path.display()))?;
    if !meta.file_type().is_dir() {
        bail!("`{}` must be a directory and not a symlink", path.display());
    }
    check_mode(path, &meta)
}

#[cfg(unix)]
fn check_mode(path: &Path, meta: &fs::Metadata) -> Result<()> {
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
fn check_mode(_: &Path, _: &fs::Metadata) -> Result<()> {
    Ok(())
}

fn has_binary_in_path(binary: &str, path_env: Option<&OsStr>) -> bool {
    let Some(path_val) = path_env else {
        return false;
    };
    std::env::split_paths(path_val).any(|dir| is_executable_file(&dir.join(binary)))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use tempfile::TempDir;

    #[derive(Parser)]
    struct TestAccountCli {
        #[command(subcommand)]
        action: AccountCommand,
    }

    fn temp_store() -> (TempDir, AccountStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AccountStore::open(dir.path().join("accounts"));
        (dir, store)
    }

    #[test]
    fn claude_cli_launch_plan_is_unrestricted_and_scrubs_auth_envs() {
        let account_dir = Path::new("/home/efe/.local/share/mini_harness/accounts/efe");
        let user_home = Path::new("/home/efe");
        let extra = vec![
            "--resume".to_string(),
            "sess-123".to_string(),
            "-p".to_string(),
            "hello world".to_string(),
        ];

        let plan = build_cli_launch_plan(AccountBackend::Claude, account_dir, user_home, &extra)
            .expect("claude launch plan");

        assert_eq!(plan.program, "claude");
        assert_eq!(plan.args, extra);
        assert!(!plan.args.iter().any(|a| a == "bwrap" || a == "--tmpfs"));
        assert!(!plan.args.iter().any(|a| a.starts_with("--unshare-")));
        assert_eq!(
            plan.env_set,
            vec![(
                "CLAUDE_CONFIG_DIR".to_string(),
                account_dir.to_string_lossy().into_owned(),
            )]
        );
        assert!(plan.env_remove.contains(&"ANTHROPIC_API_KEY"));
        assert!(plan.env_remove.contains(&"ANTHROPIC_AUTH_TOKEN"));
        assert!(plan.env_remove.contains(&"CLAUDE_CODE_OAUTH_TOKEN"));
    }

    #[test]
    fn agy_cli_launch_plan_binds_gemini_without_sandbox_restrictions() {
        let account_dir = Path::new("/home/efe/.local/share/mini_harness/accounts/efe-gemini");
        let user_home = Path::new("/home/efe");
        let extra = vec!["--model".to_string(), "gemini-2.5-pro".to_string()];

        let plan = build_cli_launch_plan(AccountBackend::Agy, account_dir, user_home, &extra)
            .expect("agy launch plan");

        assert_eq!(plan.program, "bwrap");
        assert_eq!(
            plan.args,
            vec![
                "--dev-bind",
                "/",
                "/",
                "--bind",
                "/home/efe/.local/share/mini_harness/accounts/efe-gemini",
                "/home/efe/.gemini",
                "--",
                "agy",
                "--model",
                "gemini-2.5-pro",
            ]
        );
        assert!(!plan.args.iter().any(|a| a == "--tmpfs"));
        assert!(!plan.args.iter().any(|a| a.starts_with("--unshare-")));
        assert!(plan.env_set.is_empty());
        assert!(plan.env_remove.contains(&"GEMINI_API_KEY"));
        assert!(plan.env_remove.contains(&"GOOGLE_API_KEY"));
        assert!(plan.env_remove.contains(&"GOOGLE_APPLICATION_CREDENTIALS"));
        assert!(plan.env_remove.contains(&"GOOGLE_CLOUD_PROJECT"));
    }

    #[test]
    fn cli_launch_plan_handles_empty_paths_and_claude_without_home() {
        let account_dir = Path::new("/tmp/accounts/efe");
        let empty = Path::new("");

        assert!(
            build_cli_launch_plan(AccountBackend::Claude, empty, Path::new("/h"), &[]).is_err()
        );
        assert!(build_cli_launch_plan(AccountBackend::Agy, account_dir, empty, &[]).is_err());

        let claude_no_home = build_cli_launch_plan(AccountBackend::Claude, account_dir, empty, &[])
            .expect("claude does not depend on HOME");
        assert_eq!(claude_no_home.program, "claude");
    }

    #[cfg(unix)]
    #[test]
    fn cli_launch_plan_rejects_non_utf8_paths() {
        use std::os::unix::ffi::OsStrExt;

        let bad = Path::new(OsStr::from_bytes(b"/tmp/\xff/acc"));
        let good = Path::new("/tmp/acc");
        let home = Path::new("/home/efe");
        assert!(build_cli_launch_plan(AccountBackend::Claude, bad, home, &[]).is_err());
        assert!(build_cli_launch_plan(AccountBackend::Agy, good, bad, &[]).is_err());
    }

    #[test]
    fn command_with_inherited_stdio_applies_env_scrubs_and_overrides() {
        let plan = build_cli_launch_plan(
            AccountBackend::Claude,
            Path::new("/tmp/accounts/work"),
            Path::new("/home/efe"),
            &["--continue".to_string()],
        )
        .expect("plan");

        let cmd = command_with_inherited_stdio(
            &plan.program,
            &plan.args,
            &plan.env_remove,
            &plan.env_set,
        );
        assert_eq!(cmd.get_program(), "claude");
        let argv: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(argv, vec![OsStr::new("--continue")]);
        let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
        assert!(envs.contains(&(
            OsStr::new("CLAUDE_CONFIG_DIR"),
            Some(OsStr::new("/tmp/accounts/work")),
        )));
        assert!(envs.contains(&(OsStr::new("ANTHROPIC_API_KEY"), None)));
        assert!(envs.contains(&(OsStr::new("ANTHROPIC_AUTH_TOKEN"), None)));
        assert!(envs.contains(&(OsStr::new("CLAUDE_CODE_OAUTH_TOKEN"), None)));
    }

    #[test]
    fn account_cli_subcommand_parses_trailing_args_with_and_without_separator() {
        let bare = TestAccountCli::try_parse_from(["account", "cli", "efe"]).expect("parse bare");
        assert!(matches!(
            bare.action,
            AccountCommand::Cli { name, args } if name == "efe" && args.is_empty()
        ));

        let with_sep = TestAccountCli::try_parse_from([
            "account",
            "cli",
            "efe-gemini",
            "--",
            "--help",
            "-p",
            "hello",
        ])
        .expect("parse with --");
        assert!(matches!(
            with_sep.action,
            AccountCommand::Cli { name, args }
                if name == "efe-gemini" && args == vec!["--help", "-p", "hello"]
        ));

        let without_sep = TestAccountCli::try_parse_from([
            "account",
            "cli",
            "efe",
            "--resume",
            "abc",
            "--verbose",
        ])
        .expect("parse without --");
        assert!(matches!(
            without_sep.action,
            AccountCommand::Cli { name, args }
                if name == "efe" && args == vec!["--resume", "abc", "--verbose"]
        ));
    }

    #[test]
    fn cli_cmd_with_validates_account_home_and_bwrap_presence() {
        let (_dir, store) = temp_store();
        let home_dir = tempfile::tempdir().expect("home");

        let unknown = cli_cmd_with(&store, Some(home_dir.path()), None, "missing", &[])
            .expect_err("unknown account must fail");
        assert!(unknown.to_string().contains("unknown account 'missing'"));

        store
            .add("efe-gemini", AccountBackend::Agy, BTreeSet::new())
            .expect("add agy");

        let no_home = cli_cmd_with(&store, None, Some(OsStr::new("/bin")), "efe-gemini", &[])
            .expect_err("agy requires HOME");
        assert!(no_home.to_string().contains("HOME"));

        let no_bwrap = cli_cmd_with(
            &store,
            Some(home_dir.path()),
            Some(OsStr::new("")),
            "efe-gemini",
            &[],
        )
        .expect_err("missing bwrap must fail clearly");
        let msg = no_bwrap.to_string();
        assert!(msg.contains("bwrap"), "unexpected error: {msg}");
        assert!(msg.contains("~/.gemini"), "unexpected error: {msg}");

        #[cfg(unix)]
        {
            let bin_dir = tempfile::tempdir().expect("bin");
            let fake_bwrap = bin_dir.path().join("bwrap");
            fs::write(&fake_bwrap, "#!/bin/sh\n").expect("write non-exec");
            let non_exec = cli_cmd_with(
                &store,
                Some(home_dir.path()),
                Some(bin_dir.path().as_os_str()),
                "efe-gemini",
                &[],
            )
            .expect_err("non-executable bwrap must not satisfy PATH check");
            assert!(non_exec.to_string().contains("bwrap"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn check_private_dir_and_has_binary_in_path_enforce_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().expect("dir");
        let ok_dir = dir.path().join("ok");
        fs::create_dir(&ok_dir).expect("mkdir");
        fs::set_permissions(&ok_dir, fs::Permissions::from_mode(0o700)).expect("chmod 700");
        check_private_dir(&ok_dir).expect("0700 dir passes");

        let wide_dir = dir.path().join("wide");
        fs::create_dir(&wide_dir).expect("mkdir");
        fs::set_permissions(&wide_dir, fs::Permissions::from_mode(0o755)).expect("chmod 755");
        let err = check_private_dir(&wide_dir).expect_err("0755 dir rejected");
        assert!(err.to_string().contains("accessible to other users"));

        let link_path = dir.path().join("link");
        symlink(&ok_dir, &link_path).expect("symlink");
        let link_err = check_private_dir(&link_path).expect_err("symlink rejected");
        assert!(link_err.to_string().contains("symlink"));

        let bin_file = dir.path().join("mytool");
        fs::write(&bin_file, "#!/bin/sh\n").expect("write");
        assert!(!has_binary_in_path("mytool", Some(dir.path().as_os_str())));
        fs::set_permissions(&bin_file, fs::Permissions::from_mode(0o755)).expect("chmod +x");
        assert!(has_binary_in_path("mytool", Some(dir.path().as_os_str())));
        assert!(!has_binary_in_path("mytool", None));
    }

    #[test]
    fn refuse_if_subagent_depth_rejects_nonzero_depth() {
        refuse_if_subagent_depth(0).expect("depth 0 allowed");
        assert!(refuse_if_subagent_depth(1).is_err());
        assert!(refuse_if_subagent_depth(2).is_err());
    }

    #[test]
    fn run_inherited_command_reports_missing_binary_and_exit_status() {
        let missing_dir = tempfile::tempdir().expect("dir");
        let missing_prog = missing_dir.path().join("missing-bin");
        let missing_cmd = Command::new(&missing_prog);
        let agy_err = run_inherited_command(missing_cmd, "bwrap", AccountBackend::Agy)
            .expect_err("missing bwrap");
        assert!(agy_err.to_string().contains("bwrap"));
        assert!(agy_err.to_string().contains("~/.gemini"));

        let missing_claude = Command::new(&missing_prog);
        let claude_err = run_inherited_command(missing_claude, "claude", AccountBackend::Claude)
            .expect_err("missing claude");
        assert!(claude_err.to_string().contains("claude"));

        #[cfg(unix)]
        if Path::new("/bin/sh").is_file() {
            let mut ok_cmd = Command::new("/bin/sh");
            ok_cmd.args(["-c", "exit 0"]);
            run_inherited_command(ok_cmd, "sh", AccountBackend::Claude).expect("exit 0");

            let mut fail_cmd = Command::new("/bin/sh");
            fail_cmd.args(["-c", "exit 7"]);
            let err = run_inherited_command(fail_cmd, "sh", AccountBackend::Claude)
                .expect_err("exit 7 must fail");
            assert!(err.to_string().contains("exited with status 7"));
        }
    }

    #[test]
    fn chatgpt_cli_launch_plan_sets_codex_home_and_scrubs_openai_envs() {
        let account_dir = Path::new("/home/efe/.local/share/mini_harness/accounts/oai");
        let extra = vec!["--model".to_string(), "gpt-5".to_string()];

        let plan =
            build_cli_launch_plan(AccountBackend::Chatgpt, account_dir, Path::new(""), &extra)
                .expect("chatgpt launch plan");

        assert_eq!(plan.program, "codex");
        assert_eq!(plan.args, extra);
        assert_eq!(
            plan.env_set,
            vec![(
                "CODEX_HOME".to_string(),
                account_dir.join("codex").to_string_lossy().into_owned(),
            )]
        );
        assert!(plan.env_remove.contains(&"OPENAI_API_KEY"));
        assert!(plan.env_remove.contains(&"CODEX_API_KEY"));
        assert!(plan.env_remove.contains(&"AZURE_OPENAI_API_KEY"));

        let parsed =
            TestAccountCli::try_parse_from(["account", "add", "oai", "--backend", "chatgpt"])
                .expect("parse chatgpt backend");
        assert!(matches!(
            parsed.action,
            AccountCommand::Add {
                name,
                backend: AccountBackend::Chatgpt,
                ..
            } if name == "oai"
        ));
    }

    #[test]
    fn cli_cmd_with_requires_private_codex_subdir_for_chatgpt() {
        let (_dir, store) = temp_store();
        let home_dir = tempfile::tempdir().expect("home");
        store
            .add("oai", AccountBackend::Chatgpt, BTreeSet::new())
            .expect("add chatgpt");
        fs::remove_dir(store.home("oai").join("codex")).expect("remove codex subdir");
        let err = cli_cmd_with(&store, Some(home_dir.path()), None, "oai", &[])
            .expect_err("missing codex subdir must fail");
        assert!(err.to_string().contains("codex"), "{err}");
    }

    #[test]
    fn all_mutating_and_cli_subcommands_refuse_subagent_depth() {
        refuse_if_subagent_depth(0).expect("depth 0 allowed");
        assert!(refuse_if_subagent_depth(1).is_err());
        assert!(refuse_if_subagent_depth(2).is_err());

        const PROBE_ENV: &str = "MINI_HARNESS_ACCOUNT_CLI_SUBAGENT_PROBE";
        if std::env::var_os(PROBE_ENV).as_deref() == Some(OsStr::new("1")) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("tokio runtime");
            let commands = vec![
                (
                    "add",
                    AccountCommand::Add {
                        name: "probe".to_string(),
                        backend: AccountBackend::Claude,
                        tags: Vec::new(),
                        no_login: true,
                    },
                ),
                (
                    "enable",
                    AccountCommand::Enable {
                        name: "probe".to_string(),
                    },
                ),
                (
                    "disable",
                    AccountCommand::Disable {
                        name: "probe".to_string(),
                    },
                ),
                (
                    "tag",
                    AccountCommand::Tag {
                        name: "probe".to_string(),
                        tags: vec!["t".to_string()],
                    },
                ),
                (
                    "priority",
                    AccountCommand::Priority {
                        name: "probe".to_string(),
                        priority: 10,
                    },
                ),
                (
                    "remove",
                    AccountCommand::Remove {
                        name: "probe".to_string(),
                        yes: true,
                    },
                ),
                (
                    "cli",
                    AccountCommand::Cli {
                        name: "probe".to_string(),
                        args: Vec::new(),
                    },
                ),
            ];
            for (label, cmd) in commands {
                let err = match rt.block_on(run(cmd)) {
                    Ok(()) => panic!("{label} must refuse inside a subagent"),
                    Err(err) => err,
                };
                let msg = err.to_string();
                assert!(
                    msg.contains("human-only") && msg.contains("subagent"),
                    "{label} returned unexpected error: {msg}"
                );
            }
            return;
        }

        let probe_dir = tempfile::tempdir().expect("probe dir");
        let exe = std::env::current_exe().expect("current_exe");
        let output = Command::new(exe)
            .args([
                "--exact",
                "account_cli::tests::all_mutating_and_cli_subcommands_refuse_subagent_depth",
            ])
            .env(PROBE_ENV, "1")
            .env("MINI_HARNESS_SUBAGENT_DEPTH", "1")
            .env(
                "MINI_HARNESS_ACCOUNTS_DIR",
                probe_dir.path().join("accounts"),
            )
            .env("MINI_HARNESS_CONFIG_DIR", probe_dir.path().join("config"))
            .env("HOME", probe_dir.path().join("home"))
            .env("XDG_DATA_HOME", probe_dir.path().join("xdg-data"))
            .env("XDG_CONFIG_HOME", probe_dir.path().join("xdg-config"))
            .env("PATH", "")
            .output()
            .expect("spawn subagent depth probe");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "subagent depth probe failed: status={}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        assert!(
            !probe_dir.path().join("accounts").exists(),
            "probe must not create or touch the accounts directory"
        );
    }

    #[test]
    fn cli_launch_plan_scrubs_full_named_env_and_checks_private_subdir() {
        assert_eq!(accounts::NAMED_ENV_REMOVE.len(), 20);

        let account_dir = Path::new("/tmp/accounts/oai");
        let extra = vec!["--model".to_string(), "gpt-5".to_string()];
        let chatgpt =
            build_cli_launch_plan(AccountBackend::Chatgpt, account_dir, Path::new(""), &extra)
                .expect("chatgpt launch plan");
        assert_eq!(chatgpt.program, "codex");
        assert_eq!(chatgpt.args, extra);
        assert_eq!(
            chatgpt.env_set,
            vec![(
                "CODEX_HOME".to_string(),
                account_dir.join("codex").to_string_lossy().into_owned(),
            )]
        );
        assert_eq!(chatgpt.env_remove.len(), 20);
        assert_eq!(chatgpt.env_remove.as_slice(), accounts::NAMED_ENV_REMOVE);

        // D2-safe checks: assert required provider-specific keys without locking narrow lengths
        // so Slice 4a can widen Claude/Agy `env_remove` to the full `NAMED_ENV_REMOVE`.
        let claude = build_cli_launch_plan(
            AccountBackend::Claude,
            Path::new("/tmp/accounts/claude"),
            Path::new("/home/efe"),
            &[],
        )
        .expect("claude launch plan");
        for key in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ] {
            assert!(
                claude.env_remove.contains(&key),
                "claude missing env_remove key {key}"
            );
        }

        let agy = build_cli_launch_plan(
            AccountBackend::Agy,
            Path::new("/tmp/accounts/agy"),
            Path::new("/home/efe"),
            &[],
        )
        .expect("agy launch plan");
        assert_eq!(agy.program, "bwrap");
        for key in [
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_CLOUD_PROJECT",
        ] {
            assert!(
                agy.env_remove.contains(&key),
                "agy missing env_remove key {key}"
            );
        }

        // `build_cli_launch_plan` is pure path/arg construction; `cli_cmd_with` enforces
        // `check_private_dir` on `<home>/codex`.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let (_dir, store) = temp_store();
            let home_dir = tempfile::tempdir().expect("home");
            store
                .add("oai", AccountBackend::Chatgpt, BTreeSet::new())
                .expect("add chatgpt");
            let codex_dir = store.home("oai").join("codex");
            fs::set_permissions(&codex_dir, fs::Permissions::from_mode(0o755))
                .expect("chmod 0755 codex subdir");
            let err = cli_cmd_with(&store, Some(home_dir.path()), None, "oai", &[])
                .expect_err("world-readable codex subdir must fail");
            let msg = err.to_string();
            assert!(
                msg.contains("accessible to other users") && msg.contains("codex"),
                "unexpected error: {msg}"
            );
        }
    }

    #[test]
    fn claude_and_agy_cli_launch_plans_scrub_full_named_env_remove() {
        let claude = build_cli_launch_plan(
            AccountBackend::Claude,
            Path::new("/tmp/accounts/claude"),
            Path::new("/home/efe"),
            &[],
        )
        .expect("claude launch plan");
        assert_eq!(claude.env_remove.len(), 20);
        assert_eq!(claude.env_remove.as_slice(), accounts::NAMED_ENV_REMOVE);

        let agy = build_cli_launch_plan(
            AccountBackend::Agy,
            Path::new("/tmp/accounts/agy"),
            Path::new("/home/efe"),
            &[],
        )
        .expect("agy launch plan");
        assert_eq!(agy.env_remove.len(), 20);
        assert_eq!(agy.env_remove.as_slice(), accounts::NAMED_ENV_REMOVE);
    }
}
