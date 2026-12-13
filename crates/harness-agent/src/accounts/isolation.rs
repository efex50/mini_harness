//! Launch plans that run an agent CLI under an account's home, and account login checks.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};
use serde::Serialize;

use super::{Account, AccountBackend, AccountStore, validate_name};

const MAX_DETAIL_BYTES: usize = 8 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// Program and arguments to spawn for one account, plus the environment changes to apply.
#[derive(Debug, Clone)]
pub struct LaunchPlan {
    pub program: String,
    pub args: Vec<String>,
    /// The program and arguments as the user asked for them, for messages.
    pub label_program: String,
    pub label_args: Vec<String>,
    pub env_set: Vec<(String, String)>,
    pub env_remove: Vec<&'static str>,
}

/// Result of a login-status probe.
#[derive(Debug, Clone, Serialize)]
pub struct CheckReport {
    pub logged_in: bool,
    pub detail: String,
}

/// Plan for running `program` under `account`, or unchanged when `account` is `None`.
pub async fn launch_plan(
    store: &AccountStore,
    account: Option<&Account>,
    program: String,
    args: Vec<String>,
) -> anyhow::Result<LaunchPlan> {
    let bwrap = harness_core::tools::shell::bwrap_caps().await.available;
    let user_home = std::env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    build_plan(store, account, user_home.as_deref(), program, args, bwrap)
}

/// Plan for an interactive login into `account`.
pub async fn login_plan(store: &AccountStore, account: &Account) -> anyhow::Result<LaunchPlan> {
    let (program, args) = match account.backend {
        AccountBackend::Claude => ("claude", vec!["auth".to_string(), "login".to_string()]),
        AccountBackend::Agy => ("agy", Vec::new()),
    };
    launch_plan(store, Some(account), program.to_string(), args).await
}

/// Runs a login-independent status command under `account` and reports whether it is logged in.
pub async fn check(store: &AccountStore, account: &Account) -> anyhow::Result<CheckReport> {
    let (program, args) = match account.backend {
        AccountBackend::Claude => ("claude", vec!["auth".to_string(), "status".to_string()]),
        AccountBackend::Agy => ("agy", vec!["usage".to_string()]),
    };
    let plan = launch_plan(store, Some(account), program.to_string(), args).await?;
    let (success, detail) = run_isolated(&plan).await?;
    let logged_out = account.backend == AccountBackend::Claude && reports_logged_out(&detail);
    Ok(CheckReport {
        logged_in: success && !logged_out,
        detail,
    })
}

pub(super) fn reports_logged_out(output: &str) -> bool {
    let compact: String = output.chars().filter(|c| !c.is_whitespace()).collect();
    compact.contains("\"loggedIn\":false")
}

/// Builds the plan. `bwrap` says whether bubblewrap is available for sandboxing.
pub(super) fn build_plan(
    store: &AccountStore,
    account: Option<&Account>,
    user_home: Option<&Path>,
    program: String,
    args: Vec<String>,
    bwrap: bool,
) -> anyhow::Result<LaunchPlan> {
    let root = path_str(store.root())?;
    let (prefix, env_set, env_remove) = match account {
        None => {
            let prefix = if bwrap && !store.list()?.is_empty() {
                let mut argv = bwrap_base();
                argv.extend(["--tmpfs".to_string(), root]);
                Some(argv)
            } else {
                None
            };
            (prefix, Vec::new(), Vec::new())
        }
        Some(account) => {
            validate_name(&account.name)?;
            let home = store.home(&account.name);
            super::check_private_dir(&home)?;
            let home_str = path_str(&home)?;
            let name_env = ("MH_ACCOUNT".to_string(), account.name.clone());
            match account.backend {
                AccountBackend::Claude => {
                    let env_set = vec![
                        ("CLAUDE_CONFIG_DIR".to_string(), home_str.clone()),
                        name_env,
                    ];
                    let env_remove = vec![
                        "ANTHROPIC_API_KEY",
                        "ANTHROPIC_AUTH_TOKEN",
                        "CLAUDE_CODE_OAUTH_TOKEN",
                    ];
                    let prefix = if bwrap {
                        let mut argv = bwrap_base();
                        argv.extend(["--tmpfs".to_string(), root]);
                        argv.extend(["--bind".to_string(), home_str.clone(), home_str]);
                        if let Some(user_home) = user_home {
                            let claude_dir = path_str(&user_home.join(".claude"))?;
                            argv.extend(["--tmpfs".to_string(), claude_dir]);
                        }
                        Some(argv)
                    } else {
                        None
                    };
                    (prefix, env_set, env_remove)
                }
                AccountBackend::Agy => {
                    if !bwrap {
                        bail!(
                            "agy accounts require bubblewrap (bwrap) to isolate their login; install bwrap or run without an account"
                        );
                    }
                    let user_home = user_home.context("HOME must be set for agy accounts")?;
                    let gemini_dir = path_str(&user_home.join(".gemini"))?;
                    let mut argv = bwrap_base();
                    argv.extend(["--tmpfs".to_string(), root]);
                    argv.extend(["--bind".to_string(), home_str, gemini_dir]);
                    let env_remove = vec![
                        "GEMINI_API_KEY",
                        "GOOGLE_API_KEY",
                        "GOOGLE_APPLICATION_CREDENTIALS",
                        "GOOGLE_CLOUD_PROJECT",
                    ];
                    (Some(argv), vec![name_env], env_remove)
                }
            }
        }
    };

    let (wrapped_program, wrapped_args) = match prefix {
        Some(mut argv) => {
            argv.push("--".to_string());
            argv.push(program.clone());
            argv.extend(args.iter().cloned());
            ("bwrap".to_string(), argv)
        }
        None => (program.clone(), args.clone()),
    };
    Ok(LaunchPlan {
        program: wrapped_program,
        args: wrapped_args,
        label_program: program,
        label_args: args,
        env_set,
        env_remove,
    })
}

fn bwrap_base() -> Vec<String> {
    Vec::from(
        [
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
        ]
        .map(String::from),
    )
}

fn path_str(path: &Path) -> anyhow::Result<String> {
    path.to_str()
        .map(str::to_string)
        .with_context(|| format!("path `{}` is not valid UTF-8", path.display()))
}

/// Runs a plan with a timeout and returns its raw, size-capped stdout for machine parsing.
///
/// The text is NOT redacted (redaction would corrupt structured output such as JSON), so callers
/// must only parse it and pass any human-facing part through `redact_secrets` before showing it.
pub(super) async fn run_isolated_stdout_raw(plan: &LaunchPlan) -> anyhow::Result<(bool, String)> {
    const MAX_RAW_BYTES: usize = 256 * 1024;
    let mut cmd = tokio::process::Command::new(&plan.program);
    cmd.args(&plan.args).stdin(Stdio::null()).kill_on_drop(true);
    for key in &plan.env_remove {
        cmd.env_remove(key);
    }
    for (key, value) in &plan.env_set {
        cmd.env(key, value);
    }
    let output = tokio::time::timeout(COMMAND_TIMEOUT, cmd.output())
        .await
        .with_context(|| format!("`{}` timed out", plan.label_program))?
        .with_context(|| format!("failed to run `{}`", plan.label_program))?;
    if output.stdout.len() > MAX_RAW_BYTES {
        bail!(
            "`{}` output exceeds {MAX_RAW_BYTES} bytes",
            plan.label_program
        );
    }
    Ok((
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    ))
}

/// Runs a plan with a timeout. Returns the exit success and the redacted, size-capped output.
pub(super) async fn run_isolated(plan: &LaunchPlan) -> anyhow::Result<(bool, String)> {
    let mut cmd = tokio::process::Command::new(&plan.program);
    cmd.args(&plan.args).stdin(Stdio::null()).kill_on_drop(true);
    for key in &plan.env_remove {
        cmd.env_remove(key);
    }
    for (key, value) in &plan.env_set {
        cmd.env(key, value);
    }
    let output = tokio::time::timeout(COMMAND_TIMEOUT, cmd.output())
        .await
        .with_context(|| format!("`{}` timed out", plan.label_program))?
        .with_context(|| format!("failed to run `{}`", plan.label_program))?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let mut detail = harness_core::fleet::redact::redact_secrets(&combined);
    if detail.len() > MAX_DETAIL_BYTES {
        let mut end = MAX_DETAIL_BYTES;
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        detail.truncate(end);
    }
    Ok((output.status.success(), detail))
}
