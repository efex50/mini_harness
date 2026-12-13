//! Launch plans that run an agent CLI under an account's home, and account login checks.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};
use serde::Serialize;
use tokio::io::AsyncReadExt;

use super::{Account, AccountBackend, AccountStore, validate_name};
use crate::settings::{
    AccountIsolationMode, ConfigTarget, account_isolation_from, default_settings_path,
    isolation_prefix,
};

const MAX_DETAIL_BYTES: usize = 8 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// Inherited provider credentials and endpoints scrubbed from every named account launch.
pub const NAMED_ENV_REMOVE: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "OPENAI_BASE_URL",
    "OPENAI_API_BASE",
    "OPENAI_ORG_ID",
    "OPENAI_ORGANIZATION",
    "OPENAI_PROJECT",
    "OPENAI_PROJECT_ID",
    "OPENAI_ACCESS_TOKEN",
    "CODEX_ACCESS_TOKEN",
    "CODEX_AUTH_TOKEN",
    "AZURE_OPENAI_API_KEY",
    "AZURE_OPENAI_ENDPOINT",
];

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
    let mode = if cfg!(test) {
        AccountIsolationMode::Dotfiles
    } else {
        let path = default_settings_path();
        tokio::task::spawn_blocking(move || account_isolation_from(&path))
            .await
            .context("failed to read account isolation mode")??
    };
    let needs_bwrap = mode == AccountIsolationMode::Strict
        || matches!(account.map(|a| a.backend), Some(AccountBackend::Agy));
    let bwrap = if needs_bwrap {
        harness_core::tools::shell::bwrap_caps().await.available
    } else {
        false
    };
    let user_home = std::env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    build_plan(
        store,
        account,
        user_home.as_deref(),
        program,
        args,
        bwrap,
        mode,
    )
}

/// Plan for an interactive login into `account`.
pub async fn login_plan(store: &AccountStore, account: &Account) -> anyhow::Result<LaunchPlan> {
    let (program, args) = match account.backend {
        AccountBackend::Claude => ("claude", vec!["auth".to_string(), "login".to_string()]),
        AccountBackend::Agy => ("agy", Vec::new()),
        AccountBackend::Chatgpt => (
            "codex",
            vec!["login".to_string(), "--device-auth".to_string()],
        ),
    };
    launch_plan(store, Some(account), program.to_string(), args).await
}

/// Runs a login-independent status command under `account` and reports whether it is logged in.
pub async fn check(store: &AccountStore, account: &Account) -> anyhow::Result<CheckReport> {
    let (program, args) = match account.backend {
        AccountBackend::Claude => ("claude", vec!["auth".to_string(), "status".to_string()]),
        AccountBackend::Agy => ("agy", vec!["usage".to_string()]),
        AccountBackend::Chatgpt => {
            let plan = launch_plan(
                store,
                Some(account),
                "codex".to_string(),
                vec!["login".to_string(), "status".to_string()],
            )
            .await?;
            let (success, stdout) = run_isolated_stdout_only(&plan).await?;
            return Ok(chatgpt_status(success, &stdout));
        }
    };
    let plan = launch_plan(store, Some(account), program.to_string(), args).await?;
    let (success, detail) = run_isolated(&plan).await?;
    let logged_out = account.backend == AccountBackend::Claude && reports_logged_out(&detail);
    Ok(CheckReport {
        logged_in: success && !logged_out,
        detail,
    })
}

/// Parses `codex login status` exit status and stdout into a fixed-detail [`CheckReport`].
pub(super) fn chatgpt_status(success: bool, stdout: &str) -> CheckReport {
    let trimmed = stdout.trim();
    if success && trimmed == "Logged in using ChatGPT" {
        return CheckReport {
            logged_in: true,
            detail: "Logged in using ChatGPT".to_string(),
        };
    }
    let detail = if trimmed == "Not logged in" {
        "not logged in"
    } else if !success {
        "codex login status failed"
    } else if trimmed.starts_with("Logged in using ") {
        "not logged in using ChatGPT"
    } else {
        "unexpected codex login status"
    };
    CheckReport {
        logged_in: false,
        detail: detail.to_string(),
    }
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
    mode: AccountIsolationMode,
) -> anyhow::Result<LaunchPlan> {
    let (target, home, has_accounts, env_set, env_remove) = match account {
        None => {
            let has_accounts = match mode {
                AccountIsolationMode::Dotfiles => false,
                AccountIsolationMode::Strict => !store.list()?.is_empty(),
            };
            (
                ConfigTarget::Host,
                None,
                has_accounts,
                Vec::new(),
                Vec::new(),
            )
        }
        Some(account) => {
            validate_name(&account.name)?;
            let home = store.home(&account.name);
            super::check_private_dir(&home)?;
            let name_env = ("MH_ACCOUNT".to_string(), account.name.clone());
            let (target, env_set) = match account.backend {
                AccountBackend::Claude => {
                    let home_str = path_str(&home)?;
                    (
                        ConfigTarget::Claude,
                        vec![("CLAUDE_CONFIG_DIR".to_string(), home_str), name_env],
                    )
                }
                AccountBackend::Agy => (ConfigTarget::Gemini, vec![name_env]),
                AccountBackend::Chatgpt => {
                    let codex_home = home.join("codex");
                    super::check_private_dir(&codex_home)?;
                    let codex_str = path_str(&codex_home)?;
                    (
                        ConfigTarget::Codex,
                        vec![("CODEX_HOME".to_string(), codex_str), name_env],
                    )
                }
            };
            (target, Some(home), true, env_set, NAMED_ENV_REMOVE.to_vec())
        }
    };

    let prefix = isolation_prefix(
        mode,
        target,
        store.root(),
        home.as_deref(),
        user_home,
        has_accounts,
        bwrap,
    )?;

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

fn path_str(path: &Path) -> anyhow::Result<String> {
    path.to_str()
        .map(str::to_string)
        .with_context(|| format!("path `{}` is not valid UTF-8", path.display()))
}

fn build_tokio_command(plan: &LaunchPlan) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(&plan.program);
    cmd.args(&plan.args).stdin(Stdio::null()).kill_on_drop(true);
    for key in &plan.env_remove {
        cmd.env_remove(key);
    }
    for (key, value) in &plan.env_set {
        cmd.env(key, value);
    }
    cmd
}

async fn run_isolated_stdout_only(plan: &LaunchPlan) -> anyhow::Result<(bool, String)> {
    let mut cmd = build_tokio_command(plan);
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to run `{}`", plan.label_program))?;
    let mut stdout = child.stdout.take().context("missing stdout pipe")?;
    let run = tokio::time::timeout(COMMAND_TIMEOUT, async {
        let mut buf = Vec::new();
        (&mut stdout)
            .take((MAX_DETAIL_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .await
            .with_context(|| format!("failed to read `{}` output", plan.label_program))?;
        if buf.len() > MAX_DETAIL_BYTES {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Ok::<_, anyhow::Error>((false, String::new()));
        }
        drop(stdout);
        let status = child
            .wait()
            .await
            .with_context(|| format!("failed to wait on `{}`", plan.label_program))?;
        Ok((status.success(), String::from_utf8_lossy(&buf).into_owned()))
    })
    .await;
    match run {
        Ok(res) => res,
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            bail!("`{}` timed out", plan.label_program);
        }
    }
}

/// Runs a plan with a timeout and returns its raw, size-capped stdout for machine parsing.
///
/// The text is NOT redacted (redaction would corrupt structured output such as JSON), so callers
/// must only parse it and pass any human-facing part through `redact_secrets` before showing it.
pub(super) async fn run_isolated_stdout_raw(plan: &LaunchPlan) -> anyhow::Result<(bool, String)> {
    const MAX_RAW_BYTES: usize = 256 * 1024;
    let mut cmd = build_tokio_command(plan);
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
    let mut cmd = build_tokio_command(plan);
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
