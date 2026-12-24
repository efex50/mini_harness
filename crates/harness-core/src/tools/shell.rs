use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};

use super::shell_chain::{self, ChainOp, ChainSegment, ChainStep};
use super::{ScopeAccess, WorkspaceGuard};
use crate::fleet::redact::redact_secrets;
use crate::net_policy::{GitPolicy, NetMode, PodmanPolicy};
use crate::sync::lock_or_recover;

const MIN_SHELL_OUTPUT_CAP: usize = 1_024;
const MAX_SHELL_OUTPUT_CAP: usize = 131_072;
const DEFAULT_TERMINAL_OUTPUT_CAP: usize = 1024 * 1024;

static RTK_ENABLED: OnceLock<AtomicBool> = OnceLock::new();

fn rtk_flag() -> &'static AtomicBool {
    RTK_ENABLED.get_or_init(|| {
        let enabled = std::env::var("MINI_HARNESS_RTK")
            .map(|value| {
                !matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "" | "0" | "false" | "off" | "no"
                )
            })
            .unwrap_or(false);
        AtomicBool::new(enabled)
    })
}

/// Whether shell commands should be wrapped with `rtk` for output condensing.
pub fn rtk_enabled() -> bool {
    rtk_flag().load(Ordering::Relaxed)
}

/// Enables or disables rtk wrapping for subsequent shell tool calls.
pub fn set_rtk_enabled(enabled: bool) {
    rtk_flag().store(enabled, Ordering::Relaxed);
}

/// Resolves the rtk executable: `MINI_HARNESS_RTK_BIN` first, then `rtk` on PATH.
pub fn resolve_rtk_binary() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("MINI_HARNESS_RTK_BIN") {
        let path = PathBuf::from(raw);
        return path.is_file().then_some(path);
    }
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join("rtk"))
        .find(|candidate| candidate.is_file())
}

fn shell_quote_path(path: &str) -> String {
    if !path.is_empty()
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+'))
    {
        path.to_string()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

fn command_contains_shell_syntax(command: &str) -> bool {
    command.chars().any(|c| {
        matches!(
            c,
            '|' | '&'
                | ';'
                | '<'
                | '>'
                | '('
                | ')'
                | '{'
                | '}'
                | '['
                | ']'
                | '*'
                | '?'
                | '$'
                | '`'
                | '\\'
                | '\n'
                | '\r'
                | '#'
                | '!'
        )
    })
}

fn is_shell_builtin_command(command: &str) -> bool {
    const BUILTINS: &[&str] = &[
        "cd", "export", "unset", "set", "source", ".", "alias", "unalias", "eval", "exec", "exit",
        "return", "umask", "read", "wait", "trap", "type", "command", "builtin", "pushd", "popd",
        "dirs", "history", "jobs", "fg", "bg", "kill", "shift", "test", "[", "[[", "times",
        "ulimit", "hash", "help", "let", "local", "declare", "typeset", "readonly", "shopt",
        "enable", "disown", "suspend", "logout", "fc", "select", "printf", "echo", "pwd", "true",
        "false", ":", "break", "continue", "time",
    ];
    let Some(first) = command.split_whitespace().next() else {
        return true;
    };
    first.contains('=') || BUILTINS.iter().any(|builtin| *builtin == first)
}

/// Wraps a simple shell command with `rtk` so its output can be condensed. Commands that
/// are already rtk-wrapped, use shell syntax/builtins, or have no rtk binary are returned
/// unchanged. `rtk bypass <cmd>` strips the prefix and runs `<cmd>` directly.
pub fn maybe_wrap_with_rtk(command: &str, rtk_bin: Option<&Path>) -> String {
    let trimmed = command.trim_start();
    if let Some(rest) = trimmed.strip_prefix("rtk bypass ") {
        return rest.trim_start().to_string();
    }
    if trimmed.is_empty() || trimmed == "rtk" || trimmed.starts_with("rtk ") {
        return command.to_string();
    }
    let Some(bin) = rtk_bin else {
        return command.to_string();
    };
    if command_contains_shell_syntax(command) || is_shell_builtin_command(command) {
        return command.to_string();
    }
    format!("{} {}", shell_quote_path(&bin.to_string_lossy()), command)
}

fn guarded_shell_command(
    guard: &WorkspaceGuard,
    command: &str,
    fs_args: Option<&[OsString]>,
) -> String {
    let rtk_bin = (!guard.confined() && rtk_enabled())
        .then(resolve_rtk_binary)
        .flatten()
        .and_then(|path| rtk_binary_in_view(&path, fs_args));
    maybe_wrap_with_rtk(command, rtk_bin.as_deref())
}

fn rtk_binary_in_view(path: &Path, fs_args: Option<&[OsString]>) -> Option<PathBuf> {
    let binary = std::fs::canonicalize(path).ok()?;
    fs_args
        .is_none_or(|args| sandbox_exposes_path(&binary, args))
        .then_some(binary)
}

/// The last mount covering the path determines whether the host file is visible there.
fn sandbox_exposes_path(path: &Path, mut args: &[OsString]) -> bool {
    let mut visible = false;
    while let [flag, rest @ ..] = args {
        match (flag.to_str(), rest) {
            (Some("--bind" | "--ro-bind" | "--ro-bind-try"), [source, target, tail @ ..]) => {
                if let Ok(relative) = path.strip_prefix(target) {
                    visible = Path::new(source).join(relative) == path;
                }
                args = tail;
            }
            (Some("--tmpfs" | "--dev" | "--proc"), [target, tail @ ..]) => {
                if path.starts_with(target) {
                    visible = false;
                }
                args = tail;
            }
            _ => args = rest,
        }
    }
    visible
}

#[derive(Debug, Clone, Copy, Default)]
pub struct BwrapCaps {
    pub available: bool,
    pub unshare_net: bool,
}

#[cfg(target_os = "linux")]
static BWRAP_CAPS: std::sync::OnceLock<BwrapCaps> = std::sync::OnceLock::new();

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShellArgs {
    /// Shell command string to execute via `sh -c`.
    pub command: String,
    /// Working directory relative to the workspace root (default '.').
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Timeout in milliseconds (100..=300000, default 30000).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 100, max = 300000))]
    pub timeout_ms: Option<u64>,
    /// Maximum captured output bytes per stream (stdout and stderr each capped up to max_output; default 20480).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1024, max = 262144))]
    pub max_output: Option<usize>,
    /// Confine the command via bwrap (read-only /usr, /bin, /sbin, /lib, /lib64, /etc/ssl, /etc/ca-certificates, /etc/resolv.conf, /etc/hosts, /etc/alternatives; /dev, /proc, /tmp; workspace read-write with .git/hooks and .git/config protected read-only; --unshare-net network isolation when supported; /home and /etc/passwd omitted). Defaults to true when workspace confinement is enabled; passing sandbox=false is rejected unless started with --allow-outside-workspace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<bool>,
}

/// CLI form of `shell`: the words are joined with single spaces.
#[derive(Debug, Clone, clap::Args)]
pub struct ShellCliArgs {
    #[arg(value_name = "COMMAND", required = true, num_args = 1..)]
    pub command: Vec<String>,
    #[arg(long)]
    pub timeout_secs: Option<u64>,
}

impl ShellCliArgs {
    pub fn into_args(self) -> ShellArgs {
        ShellArgs {
            command: self.command.join(" "),
            cwd: None,
            timeout_ms: self.timeout_secs.map(|secs| secs.saturating_mul(1000)),
            max_output: None,
            sandbox: None,
        }
    }
}

pub async fn run_shell(guard: &WorkspaceGuard, args: ShellArgs) -> anyhow::Result<String> {
    if args.command.trim().is_empty() {
        bail!("command cannot be empty");
    }
    if !guard.allow_outside() && args.sandbox == Some(false) {
        bail!(
            "sandbox=false is not allowed while workspace confinement is enabled (start mini_harness with --allow-outside-workspace to allow unsandboxed shell commands)"
        );
    }

    let raw_cwd = args.cwd.as_deref().unwrap_or(".");
    let cwd = guard.resolve_existing_with(raw_cwd, false)?;
    if !cwd.is_dir() {
        bail!("cwd is not a directory: {}", guard.display_rel(&cwd));
    }

    let (net_mode, net_left) = guard.scope().current_net();
    let timeout_ms = cap_to_net_ttl(
        args.timeout_ms.unwrap_or(30_000).clamp(100, 300_000),
        net_left,
    );
    let max_output = args
        .max_output
        .unwrap_or_else(|| super::tool_output_limits().shell_max_bytes)
        .clamp(MIN_SHELL_OUTPUT_CAP, MAX_SHELL_OUTPUT_CAP);

    // Only a chain with a host step leaves the single-sandbox path below.
    if let Some(chain) = plan_host_chain(guard, &args.command) {
        let limits = ChainLimits {
            timeout_ms,
            max_output,
            sandbox: args.sandbox,
            net: net_mode,
        };
        return run_chain(guard, cwd, chain, limits).await;
    }

    let started = Instant::now();
    let (mut cmd, sandbox_desc) =
        build_shell_command(guard, &cwd, &args.command, args.sandbox, net_mode).await?;

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| shell_spawn_error(&cwd, &err))?;

    let stdout = child.stdout.take().context("missing piped stdout")?;
    let stderr = child.stderr.take().context("missing piped stderr")?;

    let stdout_buf = Arc::new(StdMutex::new(HeadTailBuffer::new(max_output)));
    let stderr_buf = Arc::new(StdMutex::new(HeadTailBuffer::new(max_output)));

    let mut stdout_task = tokio::spawn(drain_head_tail_stream(stdout, Arc::clone(&stdout_buf)));
    let mut stderr_task = tokio::spawn(drain_head_tail_stream(stderr, Arc::clone(&stderr_buf)));

    let wait_res = tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait()).await;

    match wait_res {
        Ok(res) => {
            let status = res.context("failed waiting for shell command")?;
            let _ = tokio::join!(stdout_task, stderr_task);
            let elapsed_ms = started.elapsed().as_millis();

            let (stdout_str, stdout_truncated) =
                lock_or_recover(&stdout_buf, "shell.stdout").render();
            let (stderr_str, stderr_truncated) =
                lock_or_recover(&stderr_buf, "shell.stderr").render();

            let exit_desc = exit_status_summary(&status);
            let mut out =
                format!("exit: {exit_desc} | duration: {elapsed_ms} ms | sandbox={sandbox_desc}");
            let truncated_cap = (stdout_truncated || stderr_truncated).then_some(max_output);
            append_stream_sections(&mut out, &stdout_str, &stderr_str, truncated_cap);
            Ok(out)
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            if tokio::time::timeout(Duration::from_millis(300), async {
                let _ = tokio::join!(&mut stdout_task, &mut stderr_task);
            })
            .await
            .is_err()
            {
                stdout_task.abort();
                stderr_task.abort();
            }

            let elapsed_ms = started.elapsed().as_millis();
            let (stdout_str, stdout_truncated) =
                lock_or_recover(&stdout_buf, "shell.stdout").render();
            let (stderr_str, stderr_truncated) =
                lock_or_recover(&stderr_buf, "shell.stderr").render();

            let mut msg = format!(
                "command timed out after {timeout_ms} ms ({elapsed_ms} ms) | sandbox={sandbox_desc}"
            );
            let truncated_cap = (stdout_truncated || stderr_truncated).then_some(max_output);
            append_stream_sections(&mut msg, &stdout_str, &stderr_str, truncated_cap);
            bail!("{}", redact_secrets(&msg));
        }
    }
}

type PlannedChain = Vec<(ChainSegment, ChainStep)>;

/// `Some` only when a human-set policy routes at least one segment of `command` to the host.
fn plan_host_chain(guard: &WorkspaceGuard, command: &str) -> Option<PlannedChain> {
    let git = guard.scope().git_policy() == GitPolicy::On;
    let podman = guard.scope().podman_policy() == PodmanPolicy::On;
    if !git && !podman {
        return None;
    }
    let (segments, steps): (Vec<_>, Vec<_>) = shell_chain::parse_chain(command)?
        .into_iter()
        .map(|segment| {
            let step = shell_chain::classify_segment(&segment.raw, git, podman);
            (segment, step)
        })
        .unzip();
    shell_chain::has_host_step(&steps).then(|| segments.into_iter().zip(steps).collect())
}

#[derive(Clone, Copy)]
struct ChainLimits {
    timeout_ms: u64,
    max_output: usize,
    sandbox: Option<bool>,
    net: NetMode,
}

type SharedBuffer = Arc<StdMutex<HeadTailBuffer>>;

fn push_line(buffer: &SharedBuffer, line: &str) {
    lock_or_recover(buffer, "shell.chain").push(format!("{line}\n").as_bytes());
}

/// Runs one process into the chain's shared buffers. `None` means the deadline passed.
async fn run_chain_process(
    mut cmd: Command,
    cwd: &Path,
    deadline: Instant,
    stdout_buf: &SharedBuffer,
    stderr_buf: &SharedBuffer,
) -> anyhow::Result<Option<ExitStatus>> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| shell_spawn_error(cwd, &err))?;
    let stdout = child.stdout.take().context("missing piped stdout")?;
    let stderr = child.stderr.take().context("missing piped stderr")?;
    let mut out_task = tokio::spawn(drain_head_tail_stream(stdout, Arc::clone(stdout_buf)));
    let mut err_task = tokio::spawn(drain_head_tail_stream(stderr, Arc::clone(stderr_buf)));

    let left = deadline.saturating_duration_since(Instant::now());
    let status = match tokio::time::timeout(left, child.wait()).await {
        Ok(res) => Some(res.context("failed waiting for shell command")?),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            None
        }
    };
    // A lingering grandchild (such as an ssh control master) must not hold the chain open.
    if tokio::time::timeout(Duration::from_millis(500), async {
        let _ = tokio::join!(&mut out_task, &mut err_task);
    })
    .await
    .is_err()
    {
        out_task.abort();
        err_task.abort();
    }
    Ok(status)
}

fn host_command(prog: &str, cwd: &Path) -> Command {
    let mut cmd = Command::new(prog);
    cmd.current_dir(cwd).kill_on_drop(true).stdin(Stdio::null());
    shell_chain::harden_host_env(&mut cmd);
    cmd
}

/// Stdout of a read-only git query, or `None` when git reports failure.
async fn git_query(
    cwd: &Path,
    args: &[&str],
    deadline: Instant,
) -> anyhow::Result<Option<Vec<u8>>> {
    let left = deadline.saturating_duration_since(Instant::now());
    let output = tokio::time::timeout(left, host_command("git", cwd).args(args).output())
        .await
        .context("timed out while inspecting the repository")?
        .context("failed to run git")?;
    Ok(output.status.success().then_some(output.stdout))
}

/// A linked worktree's gitdir points back at its checkout; a forged `.git` file cannot make an
/// unrelated repository do that.
fn is_linked_worktree_of(git_dir: &Path, cwd: &Path) -> bool {
    let Ok(back) = std::fs::read_to_string(git_dir.join("gitdir")) else {
        return false;
    };
    std::fs::canonicalize(back.trim())
        .ok()
        .and_then(|dot_git| dot_git.parent().map(|top| cwd.starts_with(top)))
        .unwrap_or(false)
}

/// Host git obeys repository config, which sandboxed code may have written. Refuses repositories
/// outside the guard's scope or with local keys that are not known to be inert.
async fn vet_repository(
    guard: &WorkspaceGuard,
    cwd: &Path,
    deadline: Instant,
) -> anyhow::Result<()> {
    let Some(raw) = git_query(cwd, &["rev-parse", "--absolute-git-dir"], deadline).await? else {
        return Ok(()); // not a repository: nothing to obey
    };
    let git_dir = std::fs::canonicalize(String::from_utf8_lossy(&raw).trim())
        .context("cannot resolve the git directory")?;
    if guard
        .resolve_existing_with(&git_dir.to_string_lossy(), false)
        .is_err()
        && !is_linked_worktree_of(&git_dir, cwd)
    {
        bail!("host git refused: the repository is outside the workspace scope");
    }
    let list = [
        "config",
        "--includes",
        "--show-scope",
        "--name-only",
        "--list",
        "-z",
    ];
    let Some(raw) = git_query(cwd, &list, deadline).await? else {
        bail!("host git refused: cannot read the repository config");
    };
    let text = String::from_utf8_lossy(&raw);
    let mut fields = text.split('\0');
    while let (Some(scope), Some(key)) = (fields.next(), fields.next()) {
        if matches!(scope, "local" | "worktree") && !shell_chain::is_inert_config_key(key) {
            bail!("host git refused: repository config key `{key}` is not allowed");
        }
    }
    Ok(())
}

async fn prepare_host_step(
    guard: &WorkspaceGuard,
    cwd: &Path,
    prog: &str,
    args: &[String],
    net: NetMode,
    deadline: Instant,
) -> anyhow::Result<Command> {
    let args = if prog == "podman" {
        shell_chain::confine_podman_args(args, &guard.scope().podman_limits(), net)?
    } else {
        vet_repository(guard, cwd, deadline).await?;
        args.to_vec()
    };
    let mut cmd = host_command(prog, cwd);
    cmd.args(args);
    Ok(cmd)
}

fn change_dir(guard: &WorkspaceGuard, cwd: &Path, target: &str) -> anyhow::Result<PathBuf> {
    if target.is_empty() || target.starts_with(['~', '-']) {
        bail!("cd: unsupported target: {target:?}");
    }
    let joined = cwd.join(target);
    let resolved = guard.resolve_existing_with(&joined.to_string_lossy(), false)?;
    if !resolved.is_dir() {
        bail!("cd: not a directory: {target}");
    }
    Ok(resolved)
}

/// Runs a chain with host steps, keeping `;`, `&&`, `||` and `cd` semantics. Host steps are
/// spawned directly (never through a shell); everything else stays in the sandbox.
async fn run_chain(
    guard: &WorkspaceGuard,
    mut cwd: PathBuf,
    chain: PlannedChain,
    limits: ChainLimits,
) -> anyhow::Result<String> {
    const SANDBOX_DESC: &str = "mixed (host git/podman steps)";
    let started = Instant::now();
    let deadline = started + Duration::from_millis(limits.timeout_ms);
    let stdout_buf = Arc::new(StdMutex::new(HeadTailBuffer::new(limits.max_output)));
    let stderr_buf = Arc::new(StdMutex::new(HeadTailBuffer::new(limits.max_output)));
    let mut last_exit = 0;
    let mut timed_out = false;

    for (segment, step) in chain {
        let skip = match segment.op {
            ChainOp::And => last_exit != 0,
            ChainOp::Or => last_exit == 0,
            ChainOp::Start | ChainOp::Seq => false,
        };
        if skip {
            continue;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        let prepared = match step {
            ChainStep::Cd(target) => match change_dir(guard, &cwd, &target) {
                Ok(next) => {
                    cwd = next;
                    last_exit = 0;
                    continue;
                }
                Err(err) => Err(err),
            },
            ChainStep::HostExec { prog, args } => {
                prepare_host_step(guard, &cwd, &prog, &args, limits.net, deadline).await
            }
            ChainStep::Sandbox(raw) => {
                build_shell_command(guard, &cwd, &raw, limits.sandbox, limits.net)
                    .await
                    .map(|(cmd, _)| cmd)
            }
        };
        let cmd = match prepared {
            Ok(cmd) => cmd,
            Err(err) => {
                push_line(&stderr_buf, &format!("{err:#}"));
                last_exit = 1;
                continue;
            }
        };
        match run_chain_process(cmd, &cwd, deadline, &stdout_buf, &stderr_buf).await {
            Ok(Some(status)) => last_exit = status.code().unwrap_or(128),
            Ok(None) => {
                timed_out = true;
                break;
            }
            Err(err) => {
                push_line(&stderr_buf, &format!("{err:#}"));
                last_exit = 127;
            }
        }
    }

    let elapsed_ms = started.elapsed().as_millis();
    let (stdout_str, stdout_truncated) = lock_or_recover(&stdout_buf, "shell.stdout").render();
    let (stderr_str, stderr_truncated) = lock_or_recover(&stderr_buf, "shell.stderr").render();
    let mut out = if timed_out {
        format!(
            "command timed out after {} ms ({elapsed_ms} ms) | sandbox={SANDBOX_DESC}",
            limits.timeout_ms
        )
    } else {
        format!("exit: code {last_exit} | duration: {elapsed_ms} ms | sandbox={SANDBOX_DESC}")
    };
    let truncated_cap = (stdout_truncated || stderr_truncated).then_some(limits.max_output);
    append_stream_sections(&mut out, &stdout_str, &stderr_str, truncated_cap);
    let out = redact_secrets(&out);
    if timed_out {
        bail!("{out}");
    }
    Ok(out)
}

fn shell_spawn_error(cwd: &Path, err: &std::io::Error) -> anyhow::Error {
    anyhow::anyhow!(redact_secrets(&format!(
        "failed to spawn shell command in {}: {err}",
        cwd.display()
    )))
}

/// Which pipe a streamed shell chunk came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellStream {
    Stdout,
    Stderr,
}

impl ShellStream {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// A chunk of streamed shell output, or a gap marker when the consumer fell behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellChunk {
    Data(ShellStream, Vec<u8>),
    /// `bytes` of output were not forwarded (consumer too slow or `max_bytes` exceeded).
    Gap(u64),
}

/// Final status of [`run_shell_streaming`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamedExit {
    /// Process exit code (`None` when killed by a signal, timed out or cancelled).
    pub exit_code: Option<i32>,
    /// `code N`, `signal N`, `timeout` or `cancelled`.
    pub summary: String,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
    pub sandbox: &'static str,
    pub total_bytes: u64,
    pub dropped_bytes: u64,
}

/// Runs `args.command` exactly like [`run_shell`] (same workspace guard and sandbox policy)
/// but forwards output incrementally to `sink` in chunks of at most `chunk_bytes`.
///
/// The sink is never awaited: when it is full (or `max_bytes` have already been forwarded) the
/// chunk is dropped and accounted, and a [`ShellChunk::Gap`] is emitted before the next chunk
/// that fits. Setting `cancel` to `true` kills the process.
pub async fn run_shell_streaming(
    guard: &WorkspaceGuard,
    args: ShellArgs,
    sink: tokio::sync::mpsc::Sender<ShellChunk>,
    mut cancel: watch::Receiver<bool>,
    chunk_bytes: usize,
    max_bytes: u64,
) -> anyhow::Result<StreamedExit> {
    if args.command.trim().is_empty() {
        bail!("command cannot be empty");
    }
    if !guard.allow_outside() && args.sandbox == Some(false) {
        bail!(
            "sandbox=false is not allowed while workspace confinement is enabled (start mini_harness with --allow-outside-workspace to allow unsandboxed shell commands)"
        );
    }
    let raw_cwd = args.cwd.as_deref().unwrap_or(".");
    let cwd = guard.resolve_existing_with(raw_cwd, false)?;
    if !cwd.is_dir() {
        bail!("cwd is not a directory: {}", guard.display_rel(&cwd));
    }
    let (net_mode, net_left) = guard.scope().current_net();
    let timeout_ms = cap_to_net_ttl(
        args.timeout_ms.unwrap_or(30_000).clamp(100, 3_600_000),
        net_left,
    );
    let chunk_bytes = chunk_bytes.clamp(512, 1024 * 1024);
    let started = Instant::now();
    let (mut cmd, sandbox_desc) =
        build_shell_command(guard, &cwd, &args.command, args.sandbox, net_mode).await?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| shell_spawn_error(&cwd, &err))?;
    let stdout = child.stdout.take().context("missing piped stdout")?;
    let stderr = child.stderr.take().context("missing piped stderr")?;

    let acct = Arc::new(StreamAccounting {
        sink,
        max_bytes,
        forwarded: AtomicU64::new(0),
        total: AtomicU64::new(0),
        pending_gap: AtomicU64::new(0),
        dropped: AtomicU64::new(0),
    });
    let mut out_task = tokio::spawn(pump_stream(
        stdout,
        ShellStream::Stdout,
        Arc::clone(&acct),
        chunk_bytes,
    ));
    let mut err_task = tokio::spawn(pump_stream(
        stderr,
        ShellStream::Stderr,
        Arc::clone(&acct),
        chunk_bytes,
    ));

    enum End {
        Exited(ExitStatus),
        Timeout,
        Cancelled,
    }
    let end = if *cancel.borrow() {
        End::Cancelled
    } else {
        tokio::select! {
            res = child.wait() => End::Exited(res.context("failed waiting for shell command")?),
            _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => End::Timeout,
            _ = async {
                loop {
                    if cancel.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                    if *cancel.borrow() {
                        break;
                    }
                }
            } => End::Cancelled,
        }
    };
    if !matches!(end, End::Exited(_)) {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    if tokio::time::timeout(Duration::from_millis(500), async {
        let _ = tokio::join!(&mut out_task, &mut err_task);
    })
    .await
    .is_err()
    {
        out_task.abort();
        err_task.abort();
    }
    acct.flush_gap();

    let (exit_code, summary, timed_out, cancelled) = match end {
        End::Exited(status) => (status.code(), exit_status_summary(&status), false, false),
        End::Timeout => (None, "timeout".to_string(), true, false),
        End::Cancelled => (None, "cancelled".to_string(), false, true),
    };
    Ok(StreamedExit {
        exit_code,
        summary,
        timed_out,
        cancelled,
        duration_ms: started.elapsed().as_millis() as u64,
        sandbox: sandbox_desc,
        total_bytes: acct.total.load(Ordering::Relaxed),
        dropped_bytes: acct.dropped.load(Ordering::Relaxed),
    })
}

struct StreamAccounting {
    sink: tokio::sync::mpsc::Sender<ShellChunk>,
    max_bytes: u64,
    forwarded: AtomicU64,
    total: AtomicU64,
    /// Dropped bytes not yet reported with a `Gap` chunk.
    pending_gap: AtomicU64,
    dropped: AtomicU64,
}

impl StreamAccounting {
    fn drop_bytes(&self, n: u64) {
        self.pending_gap.fetch_add(n, Ordering::Relaxed);
        self.dropped.fetch_add(n, Ordering::Relaxed);
    }

    /// Tries to report pending dropped bytes; returns false when the sink is still full.
    fn flush_gap(&self) -> bool {
        let gap = self.pending_gap.swap(0, Ordering::Relaxed);
        if gap == 0 {
            return true;
        }
        if self.sink.try_send(ShellChunk::Gap(gap)).is_err() {
            self.pending_gap.fetch_add(gap, Ordering::Relaxed);
            return false;
        }
        true
    }

    fn offer(&self, stream: ShellStream, data: &[u8]) {
        let n = data.len() as u64;
        self.total.fetch_add(n, Ordering::Relaxed);
        if self.forwarded.load(Ordering::Relaxed).saturating_add(n) > self.max_bytes {
            self.drop_bytes(n);
            return;
        }
        if !self.flush_gap() {
            self.drop_bytes(n);
            return;
        }
        match self.sink.try_send(ShellChunk::Data(stream, data.to_vec())) {
            Ok(()) => {
                self.forwarded.fetch_add(n, Ordering::Relaxed);
            }
            Err(_) => self.drop_bytes(n),
        }
    }
}

async fn pump_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    stream: ShellStream,
    acct: Arc<StreamAccounting>,
    chunk_bytes: usize,
) {
    let mut buf = vec![0u8; chunk_bytes];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => acct.offer(stream, &buf[..n]),
        }
    }
}

fn append_stream_sections(
    out: &mut String,
    stdout_str: &str,
    stderr_str: &str,
    truncated_cap: Option<usize>,
) {
    if let Some(max_output) = truncated_cap {
        out.push_str(&format!(" | output truncated (max_output={max_output}B)"));
    }
    if !stdout_str.is_empty() {
        out.push_str("\n--- stdout ---\n");
        out.push_str(stdout_str.trim_end_matches('\n'));
    }
    if !stderr_str.is_empty() {
        out.push_str("\n--- stderr ---\n");
        out.push_str(stderr_str.trim_end_matches('\n'));
    }
    if let Some(max_output) = truncated_cap {
        out.push_str(&format!(
            "\n[note: output was truncated (max_output={max_output}B) — omitted lines/bytes above; pass a larger max_output to see more]"
        ));
    }
}

/// Resolve the git directories a linked worktree needs inside a sandbox: its private gitdir and
/// the main repository's `.git`.
///
/// The workspace's `.git` file is agent-writable, so its `gitdir:` line proves nothing. The
/// directories are returned only for a worktree the main repository itself registered:
/// `<common>/worktrees/<name>` whose own `gitdir` file points back at this workspace. Anything
/// inside the workspace is already visible and is never returned, because binding it again would
/// lift the read-only protections below it.
pub fn resolve_worktree_git_dirs(workspace_root: &Path) -> Vec<PathBuf> {
    registered_worktree(workspace_root)
        .map(|(gitdir, common)| vec![gitdir, common])
        .unwrap_or_default()
}

fn registered_worktree(workspace_root: &Path) -> Option<(PathBuf, PathBuf)> {
    let root = std::fs::canonicalize(workspace_root).ok()?;
    let dot_git = root.join(".git");
    if !std::fs::symlink_metadata(&dot_git).ok()?.is_file() {
        return None;
    }
    let contents = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = canonical_git_path(&root, contents.trim().strip_prefix("gitdir:")?)?;
    let common = canonical_git_path(
        &gitdir,
        &std::fs::read_to_string(gitdir.join("commondir")).ok()?,
    )?;
    let back = canonical_git_path(
        &gitdir,
        &std::fs::read_to_string(gitdir.join("gitdir")).ok()?,
    )?;
    let registered = back == dot_git
        && gitdir.parent()? == common.join("worktrees")
        && common.join("HEAD").is_file()
        && common.join("objects").is_dir();
    let overlaps = common.starts_with(&root) || root.starts_with(&common);
    (registered && !overlaps).then_some((gitdir, common))
}

fn canonical_git_path(base: &Path, raw: &str) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    std::fs::canonicalize(base.join(raw)).ok()
}

fn worktree_git_bind_args(workspace_root: &Path) -> Vec<OsString> {
    let mut args = Vec::new();
    for dir in resolve_worktree_git_dirs(workspace_root) {
        args.push(OsString::from("--bind"));
        args.push(dir.clone().into_os_string());
        args.push(dir.clone().into_os_string());
        // A hook or config written here would run with the next git command on the host.
        args.extend(git_exec_path_bind_args(&dir, ["hooks", "config"]));
    }
    args
}

/// Read-only binds for the existing `rels` below `base`. A symlink is skipped: its target may lie
/// anywhere on the host and must not be mounted into the sandbox.
fn git_exec_path_bind_args(base: &Path, rels: [&str; 2]) -> Vec<OsString> {
    let mut args = Vec::new();
    for rel in rels {
        if exists_without_symlinks(base, Path::new(rel)) {
            let path = base.join(rel).into_os_string();
            args.extend([OsString::from("--ro-bind"), path.clone(), path]);
        }
    }
    args
}

/// Whether `base/rel` exists and no component below `base` is a symlink.
fn exists_without_symlinks(base: &Path, rel: &Path) -> bool {
    let mut path = base.to_path_buf();
    rel.components().all(|part| {
        path.push(part);
        std::fs::symlink_metadata(&path).is_ok_and(|m| !m.file_type().is_symlink())
    })
}

const PROTECTED_SKILL_DIRS: &[&str] = &[".mini_harness/skills", ".mini_harness/manager/skills"];

fn empty_ro_mount_source() -> Option<PathBuf> {
    let dir = private_temp_dir(format!("mini-harness-empty-ro-{}", std::process::id()))?;
    std::fs::read_dir(&dir)
        .ok()
        .is_some_and(|mut it| it.next().is_none())
        .then_some(dir)
}

/// A 0700 directory of this user in the host temp dir, created if needed.
fn private_temp_dir(name: String) -> Option<PathBuf> {
    let dir = std::env::temp_dir().join(name);
    let create = {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)
    };
    match create {
        Ok(()) => Some(dir),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(&dir).ok()?;
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return None;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                // SAFETY: geteuid is always safe to call.
                if meta.uid() != unsafe { libc::geteuid() } {
                    return None;
                }
            }
            Some(dir)
        }
        Err(_) => None,
    }
}

pub(super) fn ancestors_are_dirs_or_absent(root: &Path, rel: &Path) -> bool {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => return false,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => return false,
        }
    }
    true
}

/// Bind-mount args that keep `.mini_harness/{,manager/}skills` read-only inside bwrap,
/// including when absent so a sandboxed process cannot create them post-mount.
fn protected_skill_bind_args(workspace_root: &Path, protect_absent: bool) -> Vec<OsString> {
    let mut args = Vec::new();
    let mut empty_src: Option<Option<PathBuf>> = None;
    for rel in PROTECTED_SKILL_DIRS {
        let protected = workspace_root.join(rel);
        if exists_without_symlinks(workspace_root, Path::new(rel)) {
            args.push(OsString::from("--ro-bind"));
            args.push(protected.as_os_str().to_owned());
            args.push(protected.into_os_string());
        } else if protect_absent && ancestors_are_dirs_or_absent(workspace_root, Path::new(rel)) {
            let src = empty_src
                .get_or_insert_with(empty_ro_mount_source)
                .clone()
                .or_else(|| {
                    let dev_null = PathBuf::from("/dev/null");
                    dev_null.exists().then_some(dev_null)
                });
            if let Some(src) = src {
                args.push(OsString::from("--ro-bind"));
                args.push(src.into_os_string());
                args.push(protected.into_os_string());
            }
        }
    }
    args
}

fn rust_toolchain_bind_args() -> Vec<OsString> {
    let mut args = Vec::new();
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return args;
    };
    for name in [".cargo", ".rustup"] {
        let dir = home.join(name);
        if dir.is_dir() {
            args.push(OsString::from("--ro-bind"));
            args.push(dir.clone().into_os_string());
            args.push(dir.into_os_string());
        }
    }
    args
}

/// Environment variables pointing rustup/cargo at the read-only bound host toolchain directories
/// when `HOME` is redirected inside bwrap.
fn rust_toolchain_env_for_home(home: Option<&Path>) -> Vec<(&'static str, PathBuf)> {
    let Some(home) = home else {
        return Vec::new();
    };
    let mut vars = Vec::new();
    for (var, name) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        let dir = home.join(name);
        if dir.is_dir() {
            vars.push((var, dir));
        }
    }
    vars
}

/// Ephemeral XDG directories inside bwrap's `/tmp` tmpfs so sandboxed tools never drop
/// `.cache/`, `.local/`, or `.config/` junk into the workspace root.
const SANDBOX_XDG_ENV: [(&str, &str); 4] = [
    ("XDG_CACHE_HOME", "/tmp/xdg-cache"),
    ("XDG_CONFIG_HOME", "/tmp/xdg-config"),
    ("XDG_DATA_HOME", "/tmp/xdg-data"),
    ("XDG_STATE_HOME", "/tmp/xdg-state"),
];

fn apply_sandbox_toolchain_and_xdg_env(c: &mut Command, host_home: Option<&Path>) {
    for (var, dir) in rust_toolchain_env_for_home(host_home) {
        c.env(var, dir);
    }
    for (var, val) in SANDBOX_XDG_ENV {
        c.env(var, val);
    }
}

/// The env-only fallback cannot express path grants, so confined shells need bwrap for them.
fn require_bwrap_for_grants(confine: bool, bwrap: bool, grants: bool) -> anyhow::Result<()> {
    if confine && grants && !bwrap {
        bail!(
            "shell refused: active scope grants require bubblewrap (bwrap), which is not available"
        );
    }
    Ok(())
}

fn scope_bind_args(binds: &[(PathBuf, ScopeAccess)]) -> Vec<OsString> {
    let mut args = Vec::new();
    let mut push = |flag: &str, path: &Path| {
        args.push(OsString::from(flag));
        args.push(path.as_os_str().to_owned());
        args.push(path.as_os_str().to_owned());
    };
    for (path, access) in binds {
        match access {
            ScopeAccess::Read => push("--ro-bind", path),
            ScopeAccess::Write => push("--bind", path),
        }
    }
    // Git hooks and config stay read-only inside writable grants too.
    for (path, access) in binds {
        if *access != ScopeAccess::Write {
            continue;
        }
        let git_dir = if path.file_name().is_some_and(|n| n == ".git") {
            path.clone()
        } else {
            path.join(".git")
        };
        for name in ["hooks", "config"] {
            let protected = git_dir.join(name);
            if protected.exists() {
                push("--ro-bind", &protected);
            }
        }
    }
    args
}

async fn build_shell_command(
    guard: &WorkspaceGuard,
    cwd: &Path,
    command: &str,
    sandbox: Option<bool>,
    net: NetMode,
) -> anyhow::Result<(Command, &'static str)> {
    build_sandboxed_command(guard, cwd, ShellProgram::Command(command), sandbox, net).await
}

/// A command running on a time-boxed net grant must not outlive it.
fn cap_to_net_ttl(timeout_ms: u64, left: Option<Duration>) -> u64 {
    left.map_or(timeout_ms, |left| {
        timeout_ms.min(u64::try_from(left.as_millis()).unwrap_or(u64::MAX))
    })
}

/// `pasta` gives the sandbox its own user-mode network. All port forwarding is disabled in both
/// directions and the gateway is not mapped, so host loopback stays unreachable.
const PASTA_ARGS: &[&str] = &[
    "--config-net",
    "--no-map-gw",
    "-t",
    "none",
    "-u",
    "none",
    "-T",
    "none",
    "-U",
    "none",
    // Name servers come from the bound resolv.conf; without this pasta warns on every command.
    "--dns",
    "none",
    "--quiet",
    "--",
];

fn find_in_path(path_var: Option<&OsStr>, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path_var?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Locates `pasta`, failing closed: there is no fallback to the host network namespace.
/// `slirp4netns` attaches to an existing namespace instead of wrapping a command, which this
/// launcher does not implement, so it is reported rather than used.
fn resolve_pasta(path_var: Option<&OsStr>) -> anyhow::Result<PathBuf> {
    if let Some(pasta) = find_in_path(path_var, "pasta") {
        return Ok(pasta);
    }
    if find_in_path(path_var, "slirp4netns").is_some() {
        bail!(
            "network unavailable: only slirp4netns was found and it is not supported yet; install passt (pasta)"
        );
    }
    bail!("network unavailable: pasta (package `passt`) is not installed");
}

/// Program and leading arguments that precede the bwrap filesystem arguments.
fn sandbox_launcher(
    net: NetMode,
    unshare_net: bool,
    path_var: Option<&OsStr>,
) -> anyhow::Result<(OsString, Vec<OsString>)> {
    match net {
        NetMode::None => {
            let prefix = unshare_net.then(|| OsString::from("--unshare-net"));
            Ok((OsString::from("bwrap"), prefix.into_iter().collect()))
        }
        NetMode::UserNet => {
            let pasta = resolve_pasta(path_var)?;
            let mut prefix: Vec<OsString> = PASTA_ARGS.iter().map(OsString::from).collect();
            // pasta's namespace may run us as uid 0, where bwrap would otherwise keep
            // capabilities and the sandbox could remount its read-only binds.
            prefix.extend(["bwrap", "--cap-drop", "ALL"].map(OsString::from));
            Ok((pasta.into_os_string(), prefix))
        }
    }
}

/// systemd-resolved's stub file names only `127.0.0.53`, which does not exist in the sandbox's own
/// network namespace. Its sibling lists the real upstream servers.
fn resolv_conf_source(etc: &Path) -> PathBuf {
    std::fs::canonicalize(etc)
        .ok()
        .filter(|target| target.file_name().is_some_and(|n| n == "stub-resolv.conf"))
        .map(|target| target.with_file_name("resolv.conf"))
        .filter(|upstream| upstream.is_file())
        .unwrap_or_else(|| etc.to_path_buf())
}

/// Public system data that common tools need (TLS trust store on RPM-based hosts, library cache,
/// fonts, time zone). Never credentials or private keys.
const PUBLIC_ETC_PATHS: &[&str] = &[
    "/etc/pki/tls/certs",
    "/etc/pki/tls/openssl.cnf",
    "/etc/pki/ca-trust",
    "/etc/crypto-policies",
    "/etc/ld.so.cache",
    "/etc/fonts",
    "/etc/localtime",
];

/// Read-only system directories and the private `/dev`, `/proc` and `/tmp` of every sandbox.
fn system_bind_args() -> Vec<OsString> {
    let mut args = vec![
        OsString::from("--ro-bind-try"),
        resolv_conf_source(Path::new("/etc/resolv.conf")).into_os_string(),
        OsString::from("/etc/resolv.conf"),
    ];
    let fixed = [
        "--unshare-pid",
        "--die-with-parent",
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind-try",
        "/bin",
        "/bin",
        "--ro-bind-try",
        "/sbin",
        "/sbin",
        "--ro-bind-try",
        "/lib",
        "/lib",
        "--ro-bind-try",
        "/lib64",
        "/lib64",
        "--ro-bind-try",
        "/etc/ssl",
        "/etc/ssl",
        "--ro-bind-try",
        "/etc/ca-certificates",
        "/etc/ca-certificates",
        "--ro-bind-try",
        "/etc/hosts",
        "/etc/hosts",
        "--ro-bind-try",
        "/etc/alternatives",
        "/etc/alternatives",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
    ];
    args.extend(fixed.iter().map(OsString::from));
    for path in PUBLIC_ETC_PATHS {
        args.extend(["--ro-bind-try", path, path].map(OsString::from));
    }
    args
}

fn require_bwrap_for_confined(confined: bool, bwrap: bool) -> anyhow::Result<()> {
    if confined && !bwrap {
        bail!(
            "shell refused: a confined project requires bubblewrap (bwrap), which is not available"
        );
    }
    Ok(())
}

/// Snapshots are only needed until bwrap has mounted them; a mount outlives its unlinked source.
#[cfg(target_os = "linux")]
const SNAPSHOT_TTL: Duration = Duration::from_secs(60);
#[cfg(target_os = "linux")]
const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024;

#[cfg(target_os = "linux")]
/// A read-only copy of `bytes` in a private host directory, for use as a bind source.
fn snapshot_mount_source(root: &Path, bytes: &[u8]) -> anyhow::Result<PathBuf> {
    use std::io::Write;

    static SEQ: AtomicU64 = AtomicU64::new(0);
    // SAFETY: geteuid is always safe to call.
    let uid = unsafe { libc::geteuid() };
    let dir = private_temp_dir(format!("mini-harness-snap-{uid}"))
        .context("could not create the snapshot directory")?;
    let dir = host_only_source(root, &dir)?;
    for entry in std::fs::read_dir(&dir)?.flatten() {
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > SNAPSHOT_TTL));
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o400);
    loop {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{}-{seq}", std::process::id()));
        match options.open(&path) {
            Ok(mut file) => {
                file.write_all(bytes)?;
                return Ok(path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err).context("could not write a protection snapshot"),
        }
    }
}

/// Canonical form of a bind source, refused when the workspace (hence the agent) can reach it.
fn host_only_source(root: &Path, source: &Path) -> anyhow::Result<PathBuf> {
    let source = std::fs::canonicalize(source).context("resolve protection source")?;
    if source.starts_with(root) {
        bail!("shell refused: the temporary directory is inside the workspace");
    }
    Ok(source)
}

/// Opens the real directory `root/name` without following symlinks. `None` when it is absent or
/// anything else.
#[cfg(target_os = "linux")]
fn open_workspace_dir(
    root: &Path,
    name: &std::ffi::CStr,
) -> std::io::Result<Option<std::os::fd::OwnedFd>> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let root = std::ffi::CString::new(root.as_os_str().as_bytes())?;
    // SAFETY: `root` is a NUL-terminated string that outlives the call.
    let fd = unsafe { libc::open(root.as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` was just opened and nothing else owns it.
    let root = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: `root` is open and `name` is NUL-terminated.
    let fd = unsafe { libc::openat(root.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP) => Ok(None),
            _ => Err(err),
        };
    }
    // SAFETY: `fd` was just opened and nothing else owns it.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// The `S_IFMT` type of `dir/name` itself (a symlink is not followed), `None` when absent.
#[cfg(target_os = "linux")]
fn entry_type(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::CStr,
) -> std::io::Result<Option<libc::mode_t>> {
    use std::os::fd::AsRawFd;

    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `dir` is open, `name` is NUL-terminated and `stat` is a valid out-pointer.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ENOENT) => Ok(None),
            _ => Err(err),
        };
    }
    // SAFETY: fstatat succeeded, so `stat` is initialised.
    Ok(Some(unsafe { stat.assume_init() }.st_mode & libc::S_IFMT))
}

/// The contents of the regular file `dir/name`; `None` if unreadable or too large.
#[cfg(target_os = "linux")]
fn read_entry(dir: &std::os::fd::OwnedFd, name: &std::ffi::CStr) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};

    // O_NONBLOCK: a FIFO swapped in after the type check must not hang the launch.
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `dir` is open and `name` is NUL-terminated.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` was just opened and nothing else owns it.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_SNAPSHOT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_SNAPSHOT_BYTES).then_some(bytes)
}

/// Read-only mounts over git hooks, git config and the project secret policy, all from host-only
/// sources. A symlink or unexpected type gets no mount: nothing of its target is exposed, and
/// refusing instead would let one `ln -s` disable the project's shell for good.
#[cfg(target_os = "linux")]
fn confined_protection_args(root: &Path, empty: &Path) -> anyhow::Result<Vec<OsString>> {
    let inspect = || {
        format!(
            "shell refused: inspect protection paths in {}",
            root.display()
        )
    };
    let mut args = Vec::new();
    let mut ro_bind = |source: PathBuf, rel: &str| {
        args.push(OsString::from("--ro-bind"));
        args.push(source.into_os_string());
        args.push(root.join(rel).into_os_string());
    };
    let mut files = Vec::new();
    // A linked worktree's `.git` is a file: there is nothing below it to protect.
    if let Some(git) = open_workspace_dir(root, c".git").with_context(inspect)? {
        // Mounted even when absent, so hooks cannot be added to an existing repository.
        if matches!(
            entry_type(&git, c"hooks").with_context(inspect)?,
            None | Some(libc::S_IFDIR)
        ) {
            ro_bind(empty.to_path_buf(), ".git/hooks");
        }
        files.push((git, c"config", ".git/config"));
    }
    if let Some(dir) = open_workspace_dir(root, c".mini_harness").with_context(inspect)? {
        files.push((dir, c"secrets.json", super::secrets::PROJECT_SECRETS_REL));
    }
    for (dir, name, rel) in files {
        if entry_type(&dir, name).with_context(inspect)? != Some(libc::S_IFREG) {
            continue;
        }
        let source = match read_entry(&dir, name) {
            Some(bytes) => snapshot_mount_source(root, &bytes)?,
            // Still unwritable, just not readable.
            None => PathBuf::from("/dev/null"),
        };
        ro_bind(source, rel);
    }
    Ok(args)
}

/// Confined shells need bwrap, so there is nothing to mount elsewhere.
#[cfg(not(target_os = "linux"))]
fn confined_protection_args(_root: &Path, _empty: &Path) -> anyhow::Result<Vec<OsString>> {
    Ok(Vec::new())
}

/// Filesystem view of a confined sandbox. No bind *source* below the workspace root other than
/// the root itself: nothing the agent writes (a `.git` file, a symlink) can widen the view.
fn build_confined_bwrap_fs_args(
    root: &Path,
    masked_dirs: &[PathBuf],
    masked_files: &[PathBuf],
) -> anyhow::Result<Vec<OsString>> {
    let mut args = system_bind_args();
    args.push(OsString::from("--bind"));
    args.push(root.as_os_str().to_owned());
    args.push(root.as_os_str().to_owned());
    // Skills stay unwritable: an empty host directory is mounted over them.
    let empty = empty_ro_mount_source().context("could not protect workspace skill directories")?;
    let empty = host_only_source(root, &empty)?;
    for rel in PROTECTED_SKILL_DIRS {
        if !ancestors_are_dirs_or_absent(root, Path::new(rel)) {
            bail!(
                "shell refused: invalid workspace protection path {}",
                root.join(rel).display()
            );
        }
        args.push(OsString::from("--ro-bind"));
        args.push(empty.clone().into_os_string());
        args.push(root.join(rel).into_os_string());
    }
    args.extend(confined_protection_args(root, &empty)?);
    append_mask_args(&mut args, masked_dirs, masked_files);
    Ok(args)
}

/// Filesystem view of the sandbox. Takes no network input on purpose: both network modes must
/// see exactly the same files.
fn build_bwrap_fs_args(
    root: &Path,
    scope_binds: &[(PathBuf, ScopeAccess)],
    masked_dirs: &[PathBuf],
    masked_files: &[PathBuf],
) -> Vec<OsString> {
    let mut args = system_bind_args();
    args.extend(workspace_bind_args(root, true));
    args.extend(protected_skill_bind_args(root, true));
    args.extend(protected_secret_policy_bind_args(root));
    args.extend(worktree_git_bind_args(root));
    args.extend(rust_toolchain_bind_args());
    // After every other bind, so nothing re-exposes a protected path read-write.
    args.extend(scope_bind_args(scope_binds));
    append_mask_args(&mut args, masked_dirs, masked_files);
    args
}

/// Builds the workspace bind and protection arguments for a confined bwrap launch.
/// Append these after runtime mounts so the workspace masks take precedence.
pub fn confined_workspace_args(
    guard: &WorkspaceGuard,
    writable: bool,
) -> anyhow::Result<Vec<OsString>> {
    let root = guard.root();
    let canonical = std::fs::canonicalize(root)
        .with_context(|| format!("resolve workspace root {}", root.display()))?;
    if root.parent().is_none() || canonical.as_path() != root {
        bail!("invalid confined workspace root {}", root.display());
    }

    let mut masked_dirs = confined_data_dirs(root)?;
    let masks =
        super::secrets::collect_secret_masks_checked(root, guard.secret_policy(), &masked_dirs)?;
    masked_dirs.extend(masks.dirs);

    validate_workspace_protection_paths(root)?;
    let mut args = workspace_bind_args(root, writable);
    // A read-only workspace already prevents creation of absent skill paths.
    let skill_binds = protected_skill_bind_args(root, writable);
    if writable && skill_binds.len() != 3 * PROTECTED_SKILL_DIRS.len() {
        bail!("could not protect workspace skill directories");
    }
    args.extend(skill_binds);
    args.extend(protected_secret_policy_bind_args(root));

    let masked_dirs = super::secrets::prune_masked_dirs(masked_dirs);
    append_mask_args(&mut args, &masked_dirs, &masks.files);
    Ok(args)
}

fn workspace_bind_args(root: &Path, writable: bool) -> Vec<OsString> {
    let flag = if writable { "--bind" } else { "--ro-bind" };
    let mut args = vec![
        OsString::from(flag),
        root.as_os_str().to_owned(),
        root.as_os_str().to_owned(),
    ];
    args.extend(git_exec_path_bind_args(root, [".git/hooks", ".git/config"]));
    args
}

fn validate_workspace_protection_paths(root: &Path) -> anyhow::Result<()> {
    use std::io::ErrorKind;

    for rel in PROTECTED_SKILL_DIRS {
        if !ancestors_are_dirs_or_absent(root, Path::new(rel)) {
            bail!(
                "invalid workspace protection path {}",
                root.join(rel).display()
            );
        }
    }
    let policy_path = super::secrets::PROJECT_SECRETS_REL;
    for rel in [".git", ".git/hooks", ".git/config", policy_path] {
        let path = root.join(rel);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() || (meta.is_dir() && rel != policy_path) => {}
            Ok(_) => bail!("invalid workspace protection path {}", path.display()),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            // A linked worktree has a regular .git file.
            Err(err) if rel.starts_with(".git/") && err.kind() == ErrorKind::NotADirectory => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("inspect protection path {}", path.display()));
            }
        }
    }
    Ok(())
}

fn append_mask_args(args: &mut Vec<OsString>, masked_dirs: &[PathBuf], masked_files: &[PathBuf]) {
    for dir in masked_dirs {
        args.push(OsString::from("--tmpfs"));
        args.push(dir.as_os_str().to_owned());
    }
    for file in masked_files {
        args.push(OsString::from("--ro-bind"));
        args.push(OsString::from("/dev/null"));
        args.push(file.as_os_str().to_owned());
    }
}

fn protected_secret_policy_bind_args(root: &Path) -> Vec<OsString> {
    let mut args = Vec::new();
    let repo_policy = root.join(super::secrets::PROJECT_SECRETS_REL);
    if std::fs::symlink_metadata(&repo_policy)
        .is_ok_and(|m| m.file_type().is_file() && !m.file_type().is_symlink())
    {
        args.push(OsString::from("--ro-bind"));
        args.push(repo_policy.as_os_str().to_owned());
        args.push(repo_policy.into_os_string());
    }
    if let Some(host_policy) = crate::paths::host_secret_policy_path() {
        if let Ok(canon) = std::fs::canonicalize(&host_policy) {
            if canon.starts_with(root)
                && std::fs::symlink_metadata(&canon).is_ok_and(|m| m.file_type().is_file())
            {
                args.push(OsString::from("--ro-bind"));
                args.push(canon.as_os_str().to_owned());
                args.push(canon.into_os_string());
            }
        }
    }
    args
}

fn confined_data_dirs(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    use std::io::ErrorKind;

    let candidates = [
        crate::paths::accounts_dir(),
        crate::paths::telegram_dir(),
        crate::paths::config_dir(),
    ];
    let runtime_dirs = runtime_socket_dirs(std::env::var_os("XDG_RUNTIME_DIR"));
    let mut dirs = Vec::new();
    for path in candidates.into_iter().flatten().chain(runtime_dirs) {
        let canonical = match std::fs::canonicalize(&path) {
            Ok(path) => path,
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                continue;
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("resolve protected directory {}", path.display()));
            }
        };
        if root.starts_with(&canonical) {
            bail!(
                "workspace overlaps protected directory {}",
                canonical.display()
            );
        }
        if canonical.starts_with(root) {
            if !std::fs::symlink_metadata(&canonical)
                .with_context(|| format!("inspect protected directory {}", canonical.display()))?
                .is_dir()
            {
                bail!("invalid protected directory {}", canonical.display());
            }
            dirs.push(canonical);
        }
    }
    Ok(dirs)
}

fn masked_data_dirs(root: &Path) -> Vec<PathBuf> {
    masked_data_dirs_from(
        root,
        [crate::paths::accounts_dir(), crate::paths::telegram_dir()],
    )
}

fn masked_data_dirs_from(
    root: &Path,
    candidates: impl IntoIterator<Item = Option<PathBuf>>,
) -> Vec<PathBuf> {
    candidates
        .into_iter()
        .flatten()
        .filter_map(|d| std::fs::canonicalize(d).ok())
        .filter(|d| d.is_dir() && d.starts_with(root))
        .collect()
}

/// Per-user runtime directories holding harness sockets (such as the browser egress proxy):
/// under `$XDG_RUNTIME_DIR` and under the conventional `/run/user/<uid>`.
#[cfg(unix)]
fn runtime_socket_dirs(xdg_runtime_dir: Option<OsString>) -> Vec<PathBuf> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let mut dirs: Vec<PathBuf> = xdg_runtime_dir
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .into_iter()
        .chain([PathBuf::from(format!("/run/user/{uid}"))])
        .map(|base| base.join("mini_harness"))
        .collect();
    dirs.dedup();
    dirs
}

#[cfg(not(unix))]
fn runtime_socket_dirs(_xdg_runtime_dir: Option<OsString>) -> Vec<PathBuf> {
    Vec::new()
}

/// The `candidates` that the workspace or a scope bind would expose, ready to be covered by a
/// tmpfs. An exposed directory that does not exist yet is created, so that sockets placed there
/// while the shell is running stay hidden too.
fn masked_runtime_dirs_from(
    root: &Path,
    scope_binds: &[(PathBuf, ScopeAccess)],
    candidates: impl IntoIterator<Item = PathBuf>,
) -> Vec<PathBuf> {
    candidates
        .into_iter()
        .filter_map(|dir| {
            let base = std::fs::canonicalize(dir.parent()?).ok()?;
            let dir = base.join(dir.file_name()?);
            let exposed = dir.starts_with(root)
                || scope_binds
                    .iter()
                    .any(|(bind, _)| dir.starts_with(bind) || bind.starts_with(&dir));
            if !exposed {
                return None;
            }
            // Failure (usually: it already exists) is settled by the check below.
            let _ = std::fs::create_dir(&dir);
            std::fs::canonicalize(&dir).ok().filter(|d| d.is_dir())
        })
        .collect()
}

/// What [`build_sandboxed_command`] runs inside the (optional) sandbox.
#[derive(Clone, Copy)]
enum ShellProgram<'a> {
    /// `sh -c <command>` with a C locale (tool / exec semantics).
    Command(&'a str),
    /// An interactive login-less shell for a PTY (`bash`/`sh -i`, minimal clean environment).
    Interactive,
}

/// Interactive shell for a remote PTY session, under the same sandbox policy as the shell tool:
/// confined workers (no `--allow-outside-workspace`) run it inside bwrap and FAIL CLOSED when
/// bwrap is unavailable (`None`), since an env-only "sandbox" would expose the host fs.
/// The environment is cleared except for a minimal PATH/HOME/TERM/LANG.
pub async fn build_interactive_shell_command(
    guard: &WorkspaceGuard,
) -> Option<(Command, &'static str)> {
    let cwd = guard.root().to_path_buf();
    if !guard.allow_outside() && !bwrap_caps().await.available {
        return None;
    }
    // PTY sessions stay offline: nothing yet closes them when a net grant expires.
    build_sandboxed_command(guard, &cwd, ShellProgram::Interactive, None, NetMode::None)
        .await
        .ok()
}

fn interactive_shell_argv() -> Vec<&'static str> {
    if Path::new("/bin/bash").exists() || Path::new("/usr/bin/bash").exists() {
        vec!["bash", "--noprofile", "--norc", "-i"]
    } else {
        vec!["sh", "-i"]
    }
}

fn apply_interactive_env(c: &mut Command, home: &Path) {
    c.env_clear()
        .env(
            "PATH",
            "/usr/local/bin:/usr/bin:/bin:/usr/local/sbin:/usr/sbin:/sbin",
        )
        .env("HOME", home)
        .env("TERM", "xterm-256color")
        .env("LANG", "C.UTF-8")
        .env("PS1", "\\u@\\h:\\w\\$ ");
}

/// The whole environment of a confined shell, whatever the network mode.
fn apply_confined_env(c: &mut Command, home: &Path, term: &str) {
    c.env_clear()
        .env(
            "PATH",
            "/usr/local/bin:/usr/bin:/bin:/usr/local/sbin:/usr/sbin:/sbin",
        )
        .env("HOME", home)
        .env("LANG", "C.UTF-8")
        .env("TERM", term);
}

async fn build_sandboxed_command(
    guard: &WorkspaceGuard,
    cwd: &Path,
    program: ShellProgram<'_>,
    sandbox: Option<bool>,
    net: NetMode,
) -> anyhow::Result<(Command, &'static str)> {
    let confined = guard.confined();
    let confine = confined || !guard.allow_outside() || sandbox == Some(true);
    let caps = if confine {
        bwrap_caps().await
    } else {
        BwrapCaps::default()
    };
    require_bwrap_for_confined(confined, caps.available)?;
    require_bwrap_for_grants(confine, caps.available, guard.has_active_grants())?;
    if confine && net == NetMode::UserNet && !caps.available {
        bail!("network unavailable: a confined shell with network requires bubblewrap (bwrap)");
    }

    if confine && caps.available {
        let path_var = std::env::var_os("PATH");
        // Resolved before the scope binds so a missing helper does not burn grant uses.
        let (launcher, prefix) = sandbox_launcher(net, caps.unshare_net, path_var.as_deref())?;
        let mut c = Command::new(launcher);
        c.args(prefix);
        // Mask protected data directories (accounts, telegram) that exist inside the workspace
        // root, runtime socket directories, and workspace secret files/directories.
        let scope_binds = guard.scope().take_shell_binds(guard.root());
        let mut masked_dirs = masked_data_dirs(guard.root());
        masked_dirs.extend(masked_runtime_dirs_from(
            guard.root(),
            &scope_binds,
            runtime_socket_dirs(std::env::var_os("XDG_RUNTIME_DIR")),
        ));
        let secret_masks = super::secrets::collect_secret_masks(
            guard.root(),
            &scope_binds,
            guard.secret_policy(),
            &masked_dirs,
        );
        masked_dirs.extend(secret_masks.dirs);
        let fs_args = if confined {
            build_confined_bwrap_fs_args(guard.root(), &masked_dirs, &secret_masks.files)?
        } else {
            build_bwrap_fs_args(
                guard.root(),
                &scope_binds,
                &masked_dirs,
                &secret_masks.files,
            )
        };
        c.args(&fs_args);
        c.arg("--chdir").arg(cwd).arg("--").current_dir(cwd);
        let host_home = std::env::var_os("HOME").map(PathBuf::from);
        match program {
            ShellProgram::Command(command) if confined => {
                c.args(["sh", "-c"])
                    .arg(guarded_shell_command(guard, command, Some(&fs_args)));
                apply_confined_env(&mut c, guard.root(), "dumb");
            }
            ShellProgram::Interactive if confined => {
                c.args(interactive_shell_argv());
                apply_confined_env(&mut c, guard.root(), "xterm-256color");
            }
            ShellProgram::Command(command) => {
                if net == NetMode::UserNet {
                    // With a way out, host credentials in the environment could be sent away.
                    c.env_clear().env(
                        "PATH",
                        path_var
                            .as_deref()
                            .unwrap_or_else(|| OsStr::new("/usr/bin:/bin")),
                    );
                }
                c.args(["sh", "-c"])
                    .arg(guarded_shell_command(guard, command, Some(&fs_args)))
                    .env("HOME", guard.root())
                    .env("LC_ALL", "C")
                    .env("LANG", "C");
                apply_sandbox_toolchain_and_xdg_env(&mut c, host_home.as_deref());
            }
            ShellProgram::Interactive => {
                c.args(interactive_shell_argv());
                apply_interactive_env(&mut c, guard.root());
                apply_sandbox_toolchain_and_xdg_env(&mut c, host_home.as_deref());
            }
        }
        let label = if net == NetMode::UserNet {
            "bwrap (net=user)"
        } else if caps.unshare_net {
            "bwrap (net=off)"
        } else {
            "bwrap (net=shared)"
        };
        return Ok((c, label));
    }

    let command = match program {
        ShellProgram::Command(command) => guarded_shell_command(guard, command, None),
        ShellProgram::Interactive => {
            let argv = interactive_shell_argv();
            let mut c = Command::new(argv[0]);
            c.args(&argv[1..]).current_dir(cwd);
            apply_interactive_env(&mut c, guard.root());
            return Ok((c, if confine { "env-only" } else { "off" }));
        }
    };
    #[cfg(windows)]
    let mut c = {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(command);
        cmd
    };
    #[cfg(not(windows))]
    let mut c = {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd
    };

    c.current_dir(cwd).env("LC_ALL", "C").env("LANG", "C");

    if confine {
        c.env("HOME", guard.root());
        Ok((c, "env-only (HOME=workspace; host fs accessible)"))
    } else {
        Ok((c, "off"))
    }
}

#[cfg(target_os = "linux")]
fn probe_bwrap_with(extra_args: &[&str]) -> bool {
    let mut child = match std::process::Command::new("bwrap")
        .args(extra_args)
        .args([
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind",
            "/bin",
            "/bin",
            "--ro-bind-try",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--tmpfs",
            "/tmp",
            "--",
            "true",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return false,
        }
    }
}

#[cfg(target_os = "linux")]
fn probe_bwrap() -> BwrapCaps {
    let available = probe_bwrap_with(&[]);
    let unshare_net = available && probe_bwrap_with(&["--unshare-net"]);
    BwrapCaps {
        available,
        unshare_net,
    }
}

/// Probed (and cached) bwrap capabilities; all-false when not on Linux or bwrap is missing.
#[cfg(target_os = "linux")]
pub async fn bwrap_caps() -> BwrapCaps {
    if let Some(&cached) = BWRAP_CAPS.get() {
        return cached;
    }
    tokio::task::spawn_blocking(|| *BWRAP_CAPS.get_or_init(probe_bwrap))
        .await
        .unwrap_or_default()
}

/// Non-Linux stub: bwrap is never available, so no capabilities.
#[cfg(not(target_os = "linux"))]
pub async fn bwrap_caps() -> BwrapCaps {
    BwrapCaps::default()
}

struct HeadTailBuffer {
    budget: usize,
    head_cap: usize,
    tail_cap: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: usize,
    total_lines: usize,
    truncated: bool,
}

impl HeadTailBuffer {
    fn new(budget: usize) -> Self {
        let head_cap = (budget * 40) / 100;
        let tail_cap = budget.saturating_sub(head_cap);
        Self {
            budget,
            head_cap,
            tail_cap,
            head: Vec::new(),
            tail: VecDeque::new(),
            total_bytes: 0,
            total_lines: 0,
            truncated: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.total_bytes += chunk.len();
        self.total_lines += chunk.iter().filter(|&&b| b == b'\n').count();

        let mut rest = chunk;
        if self.head.len() < self.head_cap {
            let take = (self.head_cap - self.head.len()).min(rest.len());
            self.head.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
        }

        if rest.is_empty() {
            return;
        }

        if self.tail_cap == 0 {
            self.truncated = true;
            return;
        }

        if rest.len() >= self.tail_cap {
            if !self.tail.is_empty() || rest.len() > self.tail_cap {
                self.truncated = true;
            }
            self.tail.clear();
            let start = rest.len() - self.tail_cap;
            self.tail.extend(&rest[start..]);
            return;
        }

        let needed = self.tail.len() + rest.len();
        if needed > self.tail_cap {
            let drop_count = needed - self.tail_cap;
            self.tail.drain(..drop_count);
            self.truncated = true;
        }
        self.tail.extend(rest);
    }

    fn render(&self) -> (String, bool) {
        if !self.truncated {
            let mut combined = Vec::with_capacity(self.head.len() + self.tail.len());
            combined.extend_from_slice(&self.head);
            let (front, back) = self.tail.as_slices();
            combined.extend_from_slice(front);
            combined.extend_from_slice(back);
            return (String::from_utf8_lossy(&combined).into_owned(), false);
        }

        let (head_slice, head_cut_at_nl) = match self.head.iter().rposition(|&b| b == b'\n') {
            Some(pos) => (&self.head[..pos], true),
            None => (trim_trailing_incomplete_utf8(&self.head), false),
        };

        let mut tail_raw = Vec::with_capacity(self.tail.len());
        let (front, back) = self.tail.as_slices();
        tail_raw.extend_from_slice(front);
        tail_raw.extend_from_slice(back);

        let mut skip = 0;
        while skip < 3 && skip < tail_raw.len() && (tail_raw[skip] & 0b1100_0000) == 0b1000_0000 {
            skip += 1;
        }
        let tail_utf8 = &tail_raw[skip..];

        let tail_slice = match tail_utf8.iter().position(|&b| b == b'\n') {
            Some(pos) if pos + 1 < tail_utf8.len() => &tail_utf8[pos + 1..],
            _ => tail_utf8,
        };

        let shown_bytes = head_slice.len() + tail_slice.len();
        let omitted_bytes = self.total_bytes.saturating_sub(shown_bytes);

        let head_shown_lines =
            head_slice.iter().filter(|&&b| b == b'\n').count() + usize::from(head_cut_at_nl);
        let tail_shown_lines = tail_slice.iter().filter(|&&b| b == b'\n').count();
        let omitted_lines = self
            .total_lines
            .saturating_sub(head_shown_lines + tail_shown_lines);

        let head_str = String::from_utf8_lossy(head_slice);
        let tail_str = String::from_utf8_lossy(tail_slice);
        let lines_desc = if omitted_lines == 0 {
            "within 1 long line".to_string()
        } else {
            format!("{omitted_lines} lines")
        };
        let banner = format!(
            "\n... [TRUNCATED: omitted ~{omitted_bytes} bytes ({lines_desc}); showing head + tail within {}B limit — pass max_output to increase] ...\n",
            self.budget
        );

        let mut out = String::with_capacity(head_str.len() + banner.len() + tail_str.len());
        out.push_str(&head_str);
        out.push_str(&banner);
        out.push_str(&tail_str);
        (out, true)
    }
}

fn trim_trailing_incomplete_utf8(bytes: &[u8]) -> &[u8] {
    if bytes.is_empty() || bytes[bytes.len() - 1] < 0x80 {
        return bytes;
    }
    let min_pos = bytes.len().saturating_sub(4);
    for i in (min_pos..bytes.len()).rev() {
        let b = bytes[i];
        if (b & 0b1100_0000) != 0b1000_0000 {
            let expected = if b < 0x80 {
                return bytes;
            } else if b < 0xE0 {
                2
            } else if b < 0xF0 {
                3
            } else if b < 0xF8 {
                4
            } else {
                return bytes;
            };
            if bytes.len() - i < expected {
                return &bytes[..i];
            }
            return bytes;
        }
    }
    bytes
}

async fn drain_head_tail_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    buffer: Arc<StdMutex<HeadTailBuffer>>,
) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                lock_or_recover(&buffer, "shell.head_tail").push(&buf[..n]);
            }
        }
    }
}

fn exit_status_summary(status: &ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("code {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return format!("signal {sig}");
        }
    }
    "unknown".to_string()
}

fn to_terminal_exit_status(status: &ExitStatus) -> TerminalExitStatus {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(|s| s.to_string())
    };
    #[cfg(not(unix))]
    let signal = None;

    TerminalExitStatus {
        exit_code: status.code(),
        signal,
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalExitStatus {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalOutputData {
    pub output: String,
    pub truncated: bool,
    pub exit_status: Option<TerminalExitStatus>,
}

struct OutputBuffer {
    bytes: VecDeque<u8>,
    limit: usize,
    truncated: bool,
}

impl OutputBuffer {
    fn new(limit: usize) -> Self {
        Self {
            bytes: VecDeque::new(),
            limit,
            truncated: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if self.limit == 0 {
            if !chunk.is_empty() {
                self.truncated = true;
            }
            return;
        }
        if chunk.len() >= self.limit {
            self.bytes.clear();
            let start = chunk.len() - self.limit;
            self.bytes.extend(&chunk[start..]);
            self.truncated = true;
            return;
        }
        let needed = self.bytes.len() + chunk.len();
        if needed > self.limit {
            let drop_count = needed - self.limit;
            self.bytes.drain(..drop_count);
            self.truncated = true;
        }
        self.bytes.extend(chunk);
    }

    fn snapshot(&self) -> (String, bool) {
        let mut raw: Vec<u8> = Vec::with_capacity(self.bytes.len());
        let (front, back) = self.bytes.as_slices();
        raw.extend_from_slice(front);
        raw.extend_from_slice(back);

        let mut slice = raw.as_slice();
        if self.truncated {
            // Skip up to 3 leading UTF-8 continuation bytes left over after head-truncation.
            let mut skip = 0;
            while skip < 3 && skip < slice.len() && (slice[skip] & 0b1100_0000) == 0b1000_0000 {
                skip += 1;
            }
            slice = &slice[skip..];
        }

        (String::from_utf8_lossy(slice).into_owned(), self.truncated)
    }
}

struct TerminalEntry {
    buffer: Arc<StdMutex<OutputBuffer>>,
    exit_rx: watch::Receiver<Option<TerminalExitStatus>>,
    kill_notify: Arc<Notify>,
    task_handle: tokio::task::JoinHandle<()>,
}

pub struct TerminalManager {
    guard: WorkspaceGuard,
    next_id: AtomicU64,
    terminals: AsyncMutex<HashMap<String, Arc<TerminalEntry>>>,
}

impl TerminalManager {
    pub fn new(guard: WorkspaceGuard) -> Self {
        Self {
            guard,
            next_id: AtomicU64::new(1),
            terminals: AsyncMutex::new(HashMap::new()),
        }
    }

    pub async fn create(
        &self,
        command: String,
        args: Vec<String>,
        cwd: Option<String>,
        env: Vec<(String, String)>,
        output_byte_limit: Option<usize>,
    ) -> anyhow::Result<String> {
        if command.trim().is_empty() {
            bail!("terminal command cannot be empty");
        }
        // Terminals run on the host, outside bwrap.
        if self.guard.confined() {
            bail!("terminal refused: not available in a confined project");
        }

        let raw_cwd = cwd.as_deref().unwrap_or(".");
        let cwd_path = self.guard.resolve_existing(raw_cwd)?;
        if !cwd_path.is_dir() {
            bail!(
                "terminal cwd is not a directory: {}",
                self.guard.display_rel(&cwd_path)
            );
        }

        let mut cmd = Command::new(&command);
        cmd.args(&args)
            .current_dir(&cwd_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().map_err(|err| {
            anyhow::anyhow!(redact_secrets(&format!(
                "failed to spawn command '{command}': {err}"
            )))
        })?;

        let stdout = child.stdout.take().context("missing piped stdout")?;
        let stderr = child.stderr.take().context("missing piped stderr")?;

        let limit = output_byte_limit.unwrap_or(DEFAULT_TERMINAL_OUTPUT_CAP);
        let buffer = Arc::new(StdMutex::new(OutputBuffer::new(limit)));
        let (exit_tx, exit_rx) = watch::channel(None);
        let kill_notify = Arc::new(Notify::new());

        let stdout_task = tokio::spawn(stream_into_buffer(stdout, Arc::clone(&buffer)));
        let stderr_task = tokio::spawn(stream_into_buffer(stderr, Arc::clone(&buffer)));

        let kill_notify_bg = Arc::clone(&kill_notify);
        let task_handle = tokio::spawn(async move {
            let status_res = tokio::select! {
                res = child.wait() => res,
                _ = kill_notify_bg.notified() => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };

            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                let _ = tokio::join!(stdout_task, stderr_task);
            })
            .await;

            let exit_status = match status_res {
                Ok(status) => to_terminal_exit_status(&status),
                Err(_) => TerminalExitStatus {
                    exit_code: None,
                    signal: None,
                },
            };
            let _ = exit_tx.send(Some(exit_status));
        });

        let id_num = self.next_id.fetch_add(1, Ordering::Relaxed);
        let terminal_id = format!("term_{id_num}");

        let entry = Arc::new(TerminalEntry {
            buffer,
            exit_rx,
            kill_notify,
            task_handle,
        });

        self.terminals
            .lock()
            .await
            .insert(terminal_id.clone(), entry);

        Ok(terminal_id)
    }

    pub async fn output(&self, terminal_id: &str) -> anyhow::Result<TerminalOutputData> {
        let entry = self.get_entry(terminal_id).await?;
        let (output, truncated) = lock_or_recover(&entry.buffer, "shell.terminal").snapshot();
        let exit_status = entry.exit_rx.borrow().clone();
        Ok(TerminalOutputData {
            output,
            truncated,
            exit_status,
        })
    }

    pub async fn wait_for_exit(&self, terminal_id: &str) -> anyhow::Result<TerminalExitStatus> {
        let entry = self.get_entry(terminal_id).await?;
        let mut rx = entry.exit_rx.clone();
        loop {
            if let Some(status) = rx.borrow().clone() {
                return Ok(status);
            }
            if rx.changed().await.is_err() {
                bail!("terminal '{terminal_id}' task terminated unexpectedly");
            }
        }
    }

    pub async fn kill(&self, terminal_id: &str) -> anyhow::Result<()> {
        let entry = self.get_entry(terminal_id).await?;
        if entry.exit_rx.borrow().is_none() {
            entry.kill_notify.notify_one();
            let mut rx = entry.exit_rx.clone();
            while rx.borrow().is_none() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }
        Ok(())
    }

    pub async fn release(&self, terminal_id: &str) -> anyhow::Result<()> {
        let entry = {
            let mut map = self.terminals.lock().await;
            map.remove(terminal_id)
        }
        .with_context(|| format!("unknown terminal id: {terminal_id}"))?;

        if entry.exit_rx.borrow().is_none() {
            entry.kill_notify.notify_one();
            let mut rx = entry.exit_rx.clone();
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                while rx.borrow().is_none() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
        }
        entry.task_handle.abort();
        Ok(())
    }

    async fn get_entry(&self, terminal_id: &str) -> anyhow::Result<Arc<TerminalEntry>> {
        let map = self.terminals.lock().await;
        map.get(terminal_id)
            .cloned()
            .with_context(|| format!("unknown terminal id: {terminal_id}"))
    }
}

async fn stream_into_buffer<R: AsyncRead + Unpin>(
    mut reader: R,
    buffer: Arc<StdMutex<OutputBuffer>>,
) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                lock_or_recover(&buffer, "shell.terminal").push(&buf[..n]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(rx: &mut tokio::sync::mpsc::Receiver<ShellChunk>) -> (Vec<u8>, Vec<u8>, u64) {
        let (mut out, mut err, mut gap) = (Vec::new(), Vec::new(), 0);
        while let Ok(c) = rx.try_recv() {
            match c {
                ShellChunk::Data(ShellStream::Stdout, d) => out.extend(d),
                ShellChunk::Data(ShellStream::Stderr, d) => err.extend(d),
                ShellChunk::Gap(n) => gap += n,
            }
        }
        (out, err, gap)
    }

    #[tokio::test]
    async fn streaming_shell_forwards_chunks_and_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let (_ctx, crx) = watch::channel(false);
        let res = run_shell_streaming(
            &guard,
            ShellArgs {
                command: "echo hello; echo warn >&2; exit 3".into(),
                timeout_ms: Some(10_000),
                ..Default::default()
            },
            tx,
            crx,
            1024,
            1 << 20,
        )
        .await
        .unwrap();
        assert_eq!(res.exit_code, Some(3));
        assert_eq!(res.summary, "code 3");
        let (out, err, gap) = collect(&mut rx);
        assert_eq!(String::from_utf8_lossy(&out), "hello\n");
        assert_eq!(String::from_utf8_lossy(&err), "warn\n");
        assert_eq!(gap, 0);
        assert_eq!(res.dropped_bytes, 0);
    }

    #[tokio::test]
    async fn streaming_shell_caps_output_with_gap_and_supports_cancel_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        // Output cap: 8 KiB forwarded, rest reported as a gap.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
        let (_ctx, crx) = watch::channel(false);
        let res = run_shell_streaming(
            &guard,
            ShellArgs {
                command: "head -c 100000 /dev/zero".into(),
                timeout_ms: Some(10_000),
                ..Default::default()
            },
            tx,
            crx,
            4096,
            8192,
        )
        .await
        .unwrap();
        let (out, _, gap) = collect(&mut rx);
        assert!(out.len() <= 8192, "forwarded {}", out.len());
        assert_eq!(res.total_bytes, 100_000);
        assert_eq!(out.len() as u64 + gap, 100_000);
        assert_eq!(res.dropped_bytes, gap);

        // Timeout.
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let (_ctx, crx) = watch::channel(false);
        let res = run_shell_streaming(
            &guard,
            ShellArgs {
                command: "sleep 10".into(),
                timeout_ms: Some(200),
                ..Default::default()
            },
            tx,
            crx,
            1024,
            1024,
        )
        .await
        .unwrap();
        assert!(res.timed_out && res.exit_code.is_none());

        // Cancel.
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let (ctx, crx) = watch::channel(false);
        let started = Instant::now();
        let handle = tokio::spawn({
            let guard = guard.clone();
            async move {
                run_shell_streaming(
                    &guard,
                    ShellArgs {
                        command: "sleep 10".into(),
                        timeout_ms: Some(20_000),
                        ..Default::default()
                    },
                    tx,
                    crx,
                    1024,
                    1024,
                )
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        ctx.send(true).unwrap();
        let res = handle.await.unwrap().unwrap();
        assert!(res.cancelled);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn streaming_shell_rejects_cwd_outside_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let (_ctx, crx) = watch::channel(false);
        let err = run_shell_streaming(
            &guard,
            ShellArgs {
                command: "true".into(),
                cwd: Some("..".into()),
                ..Default::default()
            },
            tx,
            crx,
            1024,
            1024,
        )
        .await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn run_shell_captures_output_and_enforces_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let out = run_shell(
            &guard,
            ShellArgs {
                command: "echo hello && echo warn >&2".into(),
                cwd: None,
                timeout_ms: Some(5_000),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(out.contains("exit: code 0"));
        assert!(out.contains("sandbox="));
        assert!(out.contains("--- stdout ---\nhello"));
        assert!(out.contains("--- stderr ---\nwarn"));

        let timed_out = run_shell(
            &guard,
            ShellArgs {
                command: "sleep 5".into(),
                cwd: None,
                timeout_ms: Some(150),
                ..Default::default()
            },
        )
        .await;
        assert!(timed_out.is_err());
        assert!(timed_out.unwrap_err().to_string().contains("timed out"));
    }

    #[tokio::test]
    async fn run_shell_forces_c_locale_for_english_errors() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let out = run_shell(
            &guard,
            ShellArgs {
                command: "printf '%s:%s' \"$LC_ALL\" \"$LANG\"; ls __mini_harness_missing_xyz__"
                    .into(),
                cwd: None,
                timeout_ms: Some(5_000),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(out.contains("--- stdout ---\nC:C"));
        assert!(out.contains("No such file or directory"));
    }

    #[test]
    fn head_tail_buffer_preserves_head_tail_line_boundaries_and_banner() {
        let mut small = HeadTailBuffer::new(500);
        small.push(b"alpha\nbeta\ngamma\n");
        let (text, truncated) = small.render();
        assert!(!truncated);
        assert_eq!(text, "alpha\nbeta\ngamma\n");

        let mut buf = HeadTailBuffer::new(250);
        for i in 1..=100 {
            let line = format!("line {i:03}\n");
            buf.push(line.as_bytes());
        }
        let (rendered, truncated) = buf.render();
        assert!(truncated);
        assert!(rendered.starts_with("line 001\n"), "rendered:\n{rendered}");
        assert!(rendered.ends_with("line 100\n"), "rendered:\n{rendered}");
        assert!(
            rendered.contains("... [TRUNCATED: omitted ~"),
            "rendered:\n{rendered}"
        );
        assert!(
            rendered.contains("showing head + tail within 250B limit"),
            "rendered:\n{rendered}"
        );

        let (head_part, rest) = rendered
            .split_once("\n... [TRUNCATED:")
            .expect("missing banner start");
        for line in head_part.lines() {
            assert_eq!(line.len(), 8, "mid-line cut in head: {line:?}");
            assert!(line.starts_with("line "), "unexpected head line: {line:?}");
        }

        let (_, tail_part) = rest
            .split_once("pass max_output to increase] ...\n")
            .expect("missing banner end");
        for line in tail_part.lines() {
            assert_eq!(line.len(), 8, "mid-line cut in tail: {line:?}");
            assert!(line.starts_with("line "), "unexpected tail line: {line:?}");
        }
    }

    #[test]
    fn head_tail_buffer_single_long_line_wording() {
        let mut buf = HeadTailBuffer::new(1_024);
        let line = "a".repeat(5_000);
        buf.push(line.as_bytes());
        let (rendered, truncated) = buf.render();
        assert!(truncated);
        assert!(
            rendered.contains("(within 1 long line)"),
            "rendered:\n{rendered}"
        );
        assert!(!rendered.contains("(0 lines)"), "rendered:\n{rendered}");
    }

    #[tokio::test]
    async fn run_shell_truncates_large_output_with_head_tail_and_banner() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let out = run_shell(
            &guard,
            ShellArgs {
                command: "seq 1 5000".into(),
                cwd: None,
                timeout_ms: Some(5_000),
                max_output: Some(1_024),
                sandbox: None,
            },
        )
        .await
        .unwrap();

        assert!(out.contains("output truncated (max_output=1024B)"));
        assert!(out.contains("... [TRUNCATED: omitted ~"));
        assert!(out.contains("--- stdout ---\n1\n2\n"));
        assert!(out.contains("\n5000\n[note: output was truncated (max_output=1024B)"));
        assert!(out.ends_with(
            "[note: output was truncated (max_output=1024B) — omitted lines/bytes above; pass a larger max_output to see more]"
        ));
    }

    #[tokio::test]
    async fn run_shell_preserves_partial_output_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let err = run_shell(
            &guard,
            ShellArgs {
                command: "printf 'before_timeout_out\\n' && printf 'before_timeout_err\\n' >&2 && sleep 5".into(),
                cwd: None,
                timeout_ms: Some(200),
                ..Default::default()
            },
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(err.contains("timed out after 200 ms"), "err:\n{err}");
        assert!(err.contains("--- stdout ---"), "err:\n{err}");
        assert!(err.contains("before_timeout_out"), "err:\n{err}");
        assert!(err.contains("--- stderr ---"), "err:\n{err}");
        assert!(err.contains("before_timeout_err"), "err:\n{err}");
    }

    #[tokio::test]
    async fn run_shell_sandbox_home_and_off_header() {
        let dir = tempfile::tempdir().unwrap();
        let confined_guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let root_str = confined_guard.root().display().to_string();

        let confined = run_shell(
            &confined_guard,
            ShellArgs {
                command: "printf '%s' \"$HOME\"".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            confined.contains("sandbox=bwrap (net=off)")
                || confined.contains("sandbox=bwrap (net=shared)")
                || confined.contains("sandbox=env-only"),
            "confined:\n{confined}"
        );
        assert!(confined.contains(&root_str), "confined:\n{confined}");

        let rejected = run_shell(
            &confined_guard,
            ShellArgs {
                command: "true".into(),
                sandbox: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            rejected.contains("sandbox=false is not allowed"),
            "rejected:\n{rejected}"
        );

        let unconfined_guard = WorkspaceGuard::new(dir.path().to_path_buf(), true).unwrap();
        let unconfined = run_shell(
            &unconfined_guard,
            ShellArgs {
                command: "true".into(),
                sandbox: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            unconfined.contains("sandbox=off"),
            "unconfined:\n{unconfined}"
        );

        let unconfined_default = run_shell(
            &unconfined_guard,
            ShellArgs {
                command: "true".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            unconfined_default.contains("sandbox=off"),
            "unconfined_default:\n{unconfined_default}"
        );
    }

    #[tokio::test]
    async fn terminal_manager_lifecycle_and_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let mgr = TerminalManager::new(guard);

        let id = mgr
            .create(
                "sh".into(),
                vec!["-c".into(), "printf 'abcdefghij'".into()],
                None,
                vec![("MINI_HARNESS_TEST".into(), "1".into())],
                Some(4),
            )
            .await
            .unwrap();
        assert!(id.starts_with("term_"));

        let exit = mgr.wait_for_exit(&id).await.unwrap();
        assert_eq!(exit.exit_code, Some(0));

        let data = mgr.output(&id).await.unwrap();
        assert!(data.truncated);
        assert_eq!(data.output, "ghij");
        assert_eq!(data.exit_status.unwrap().exit_code, Some(0));

        mgr.release(&id).await.unwrap();
        assert!(mgr.output(&id).await.is_err());
    }

    #[tokio::test]
    async fn terminal_manager_kill_stops_running_process() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let mgr = TerminalManager::new(guard);

        let id = mgr
            .create(
                "sh".into(),
                vec!["-c".into(), "sleep 10".into()],
                None,
                vec![],
                None,
            )
            .await
            .unwrap();

        mgr.kill(&id).await.unwrap();
        let data = mgr.output(&id).await.unwrap();
        assert!(data.exit_status.is_some());

        mgr.release(&id).await.unwrap();
    }

    fn setup_worktree(root: &Path, base: &Path) -> (PathBuf, PathBuf) {
        let common = base.join("main/.git");
        let linked = common.join("worktrees/wt");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::create_dir_all(root).unwrap();
        std::fs::create_dir_all(common.join("objects")).unwrap();
        std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(linked.join("commondir"), "../..\n").unwrap();
        std::fs::write(root.join(".git"), format!("gitdir: {}\n", linked.display())).unwrap();
        let back = root.canonicalize().unwrap().join(".git");
        std::fs::write(linked.join("gitdir"), format!("{}\n", back.display())).unwrap();
        (
            std::fs::canonicalize(linked).unwrap(),
            std::fs::canonicalize(common).unwrap(),
        )
    }

    #[test]
    fn resolve_worktree_git_dirs_reads_gitdir_and_commondir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("worktree");
        let (linked, common) = setup_worktree(&root, dir.path());
        assert_eq!(resolve_worktree_git_dirs(&root), vec![linked, common]);
    }

    #[test]
    fn resolve_worktree_git_dirs_handles_relative_gitdir_and_plain_repos() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("trees/wt");
        let common = dir.path().join("main/.git");
        let linked = common.join("worktrees/wt2");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::create_dir_all(common.join("objects")).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(linked.join("commondir"), "../..\n").unwrap();
        std::fs::write(linked.join("gitdir"), "../../../../trees/wt/.git\n").unwrap();
        std::fs::write(root.join(".git"), "gitdir: ../../main/.git/worktrees/wt2\n").unwrap();

        assert_eq!(
            resolve_worktree_git_dirs(&root),
            vec![
                std::fs::canonicalize(linked).unwrap(),
                std::fs::canonicalize(common).unwrap()
            ]
        );

        let plain = dir.path().join("plain");
        std::fs::create_dir_all(plain.join(".git")).unwrap();
        assert!(resolve_worktree_git_dirs(&plain).is_empty());
    }

    #[test]
    fn unregistered_gitdirs_are_never_bound() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let point = |target: &Path| {
            std::fs::write(ws.join(".git"), format!("gitdir: {}\n", target.display())).unwrap();
        };

        // An arbitrary host directory.
        point(&base);
        assert!(resolve_worktree_git_dirs(&ws).is_empty());

        // A real worktree registration that belongs to another workspace.
        let other = base.join("other");
        let (linked, _) = setup_worktree(&other, &base);
        assert_eq!(resolve_worktree_git_dirs(&other).len(), 2);
        point(&linked);
        assert!(resolve_worktree_git_dirs(&ws).is_empty());

        // A forged repository inside the workspace whose commondir points outside, then at itself.
        let fake = ws.join("repo/worktrees/x");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::create_dir_all(ws.join("repo/objects")).unwrap();
        std::fs::write(ws.join("repo/HEAD"), "x").unwrap();
        std::fs::write(fake.join("gitdir"), ws.join(".git").display().to_string()).unwrap();
        point(&fake);
        for common in [base.join("main/.git"), ws.join("repo")] {
            std::fs::write(fake.join("commondir"), common.display().to_string()).unwrap();
            assert!(resolve_worktree_git_dirs(&ws).is_empty(), "{common:?}");
        }
    }

    #[test]
    fn protected_paths_that_are_symlinks_are_not_mounted() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (ws, secret) = (base.join("ws"), base.join("secret"));
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::create_dir_all(ws.join(".mini_harness")).unwrap();
        std::fs::create_dir_all(secret.join("skills")).unwrap();
        std::fs::write(secret.join("key"), "k").unwrap();
        symlink(&secret, ws.join(".git/hooks")).unwrap();
        symlink(secret.join("key"), ws.join(".git/config")).unwrap();
        symlink(&secret, ws.join(".mini_harness/skills")).unwrap();
        symlink(&secret, ws.join(".mini_harness/manager")).unwrap();
        assert_eq!(workspace_bind_args(&ws, true).len(), 3);
        assert!(protected_skill_bind_args(&ws, true).is_empty());
    }

    #[tokio::test]
    async fn sandboxed_git_escape_attempts_fail_and_real_worktrees_work() {
        if !bwrap_caps().await.available {
            return;
        }
        // Outside `/tmp`, which is private in the sandbox.
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let base = dir.path().canonicalize().unwrap();
        let sh = |guard: WorkspaceGuard, command: String| async move {
            run_shell(
                &guard,
                ShellArgs {
                    command,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
        };

        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(base.join("host.txt"), "host-data").unwrap();
        std::fs::write(ws.join(".git"), format!("gitdir: {}\n", base.display())).unwrap();
        let guard = WorkspaceGuard::new(ws, false).unwrap();
        let out = sh(guard, format!("cat {}/host.txt 2>&1", base.display())).await;
        assert!(out.contains("No such file"), "{out}");

        let (main, tree) = (base.join("main"), base.join("tree"));
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .current_dir(&base)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        let (main_s, tree_s) = (main.to_str().unwrap(), tree.to_str().unwrap());
        git(&["init", "-q", main_s]);
        std::fs::create_dir_all(main.join(".git/hooks")).unwrap();
        git(&["-C", main_s, "commit", "-q", "--allow-empty", "-m", "x"]);
        git(&["-C", main_s, "worktree", "add", "-q", tree_s]);
        let guard = WorkspaceGuard::new(tree, false).unwrap();
        let command = format!(
            "touch f && git add f && echo added=$?; \
             echo x > {main_s}/.git/hooks/pre-commit; echo hook=$?; \
             echo x >> {main_s}/.git/config; echo config=$?"
        );
        let out = sh(guard, command).await;
        assert!(out.contains("added=0"), "{out}");
        assert!(!out.contains("hook=0"), "{out}");
        assert!(!out.contains("config=0"), "{out}");
        assert!(!main.join(".git/hooks/pre-commit").exists());
    }

    #[test]
    fn bwrap_args_include_worktree_git_binds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("worktree");
        let (linked, common) = setup_worktree(&root, dir.path());
        let args = worktree_git_bind_args(&root);
        let flag = OsString::from("--bind");
        for expected in [&linked, &common] {
            let path = expected.as_os_str();
            assert!(
                args.windows(3).any(|window| window[0] == flag
                    && window[1].as_os_str() == path
                    && window[2].as_os_str() == path),
                "missing bind for {expected:?} in {args:?}"
            );
        }
    }

    #[test]
    fn bwrap_args_include_rust_toolchain_when_present() {
        let args = rust_toolchain_bind_args();
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return;
        };
        let flag = OsString::from("--ro-bind");
        for name in [".cargo", ".rustup"] {
            let dir = home.join(name);
            if !dir.is_dir() {
                continue;
            }
            let path = dir.as_os_str();
            assert!(
                args.windows(3).any(|window| window[0] == flag
                    && window[1].as_os_str() == path
                    && window[2].as_os_str() == path),
                "missing ro-bind for {dir:?} in {args:?}"
            );
        }
    }

    #[test]
    fn rust_toolchain_env_sets_cargo_and_rustup_when_dirs_exist() {
        let dir = tempfile::tempdir().unwrap();
        assert!(rust_toolchain_env_for_home(None).is_empty());
        assert!(rust_toolchain_env_for_home(Some(dir.path())).is_empty());

        let cargo_dir = dir.path().join(".cargo");
        std::fs::create_dir(&cargo_dir).unwrap();
        assert_eq!(
            rust_toolchain_env_for_home(Some(dir.path())),
            vec![("CARGO_HOME", cargo_dir.clone())]
        );

        let rustup_dir = dir.path().join(".rustup");
        std::fs::create_dir(&rustup_dir).unwrap();
        assert_eq!(
            rust_toolchain_env_for_home(Some(dir.path())),
            vec![("CARGO_HOME", cargo_dir), ("RUSTUP_HOME", rustup_dir)]
        );
    }

    #[cfg(unix)]
    #[test]
    fn rtk_binary_must_be_visible_in_the_actual_sandbox_mounts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let workspace = root.join("workspace");
        let host_bin = root.join("host-bin");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&host_bin).unwrap();
        let visible = workspace.join("rtk");
        let hidden = host_bin.join("rtk");
        std::fs::write(&visible, b"").unwrap();
        std::fs::write(&hidden, b"").unwrap();

        let mounts = build_bwrap_fs_args(&workspace, &[], &[], &[]);
        assert_eq!(rtk_binary_in_view(&visible, Some(&mounts)), Some(visible));
        assert_eq!(rtk_binary_in_view(&hidden, Some(&mounts)), None);
        assert_eq!(rtk_binary_in_view(&hidden, None), Some(hidden.clone()));

        let link = workspace.join("rtk-link");
        std::os::unix::fs::symlink(&hidden, &link).unwrap();
        assert_eq!(rtk_binary_in_view(&link, Some(&mounts)), None);

        let grants = [(host_bin, ScopeAccess::Read)];
        let mounts = build_bwrap_fs_args(&workspace, &grants, &[], &[]);
        assert_eq!(
            rtk_binary_in_view(&link, Some(&mounts)),
            Some(hidden.clone())
        );

        let mounts = build_bwrap_fs_args(&workspace, &grants, &[], &[hidden]);
        assert_eq!(rtk_binary_in_view(&link, Some(&mounts)), None);
    }

    #[test]
    fn rtk_visibility_uses_system_binds_and_excludes_ephemeral_tmp() {
        let mounts = system_bind_args();
        assert!(sandbox_exposes_path(
            Path::new("/usr/local/bin/rtk"),
            &mounts
        ));
        assert!(!sandbox_exposes_path(Path::new("/tmp/rtk"), &mounts));
        assert!(!sandbox_exposes_path(
            Path::new("/usr-local/bin/rtk"),
            &mounts
        ));
    }

    #[test]
    fn rtk_wraps_simple_commands() {
        let bin = Path::new("/usr/local/bin/rtk");
        assert_eq!(
            maybe_wrap_with_rtk("cargo test", Some(bin)),
            "/usr/local/bin/rtk cargo test"
        );
        assert_eq!(
            maybe_wrap_with_rtk("git status --short", Some(bin)),
            "/usr/local/bin/rtk git status --short"
        );
    }

    #[test]
    fn rtk_bypass_passthrough_strips_prefix() {
        let bin = Path::new("/usr/local/bin/rtk");
        assert_eq!(
            maybe_wrap_with_rtk("rtk bypass git log --oneline", Some(bin)),
            "git log --oneline"
        );
        assert_eq!(
            maybe_wrap_with_rtk("rtk bypass   cargo test", Some(bin)),
            "cargo test"
        );
        assert_eq!(maybe_wrap_with_rtk("rtk bypass ls", None), "ls");
    }

    #[test]
    fn rtk_does_not_double_wrap_or_touch_complex_builtins() {
        let bin = Path::new("/usr/local/bin/rtk");
        assert_eq!(
            maybe_wrap_with_rtk("rtk cargo test", Some(bin)),
            "rtk cargo test"
        );
        for command in [
            "cargo test | tail -5",
            "git status && git diff",
            "echo hello > out.txt",
            "cd /tmp",
            "export FOO=bar",
            "echo $(date)",
            "ls *.rs",
        ] {
            assert_eq!(
                maybe_wrap_with_rtk(command, Some(bin)),
                command,
                "must leave {command:?} unchanged"
            );
        }
    }

    #[test]
    fn rtk_missing_binary_or_empty_command_falls_back() {
        let bin = Path::new("/usr/local/bin/rtk");
        assert_eq!(maybe_wrap_with_rtk("cargo test", None), "cargo test");
        assert_eq!(maybe_wrap_with_rtk("", Some(bin)), "");
        assert_eq!(maybe_wrap_with_rtk("   ", Some(bin)), "   ");
    }

    #[test]
    fn rtk_quotes_binary_paths_with_spaces() {
        let bin = Path::new("/opt/rtk tools/rtk");
        assert_eq!(
            maybe_wrap_with_rtk("cargo test", Some(bin)),
            "'/opt/rtk tools/rtk' cargo test"
        );
    }

    #[test]
    fn active_grants_without_bwrap_fail_closed() {
        // (confine, bwrap available, active grants) -> allowed
        let table = [
            (true, false, true, false),
            (true, true, true, true),
            (true, false, false, true),
            (true, true, false, true),
            (false, false, true, true),
            (false, false, false, true),
        ];
        for (confine, bwrap, grants, ok) in table {
            let got = require_bwrap_for_grants(confine, bwrap, grants);
            assert_eq!(
                got.is_ok(),
                ok,
                "confine={confine} bwrap={bwrap} grants={grants}"
            );
            if let Err(err) = got {
                assert!(err.to_string().contains("bwrap"), "{err}");
            }
        }
    }

    fn bind_pos(args: &[OsString], flag: &str, path: &Path) -> Option<usize> {
        args.windows(3).position(|w| {
            w[0].as_os_str() == std::ffi::OsStr::new(flag)
                && w[1].as_os_str() == path.as_os_str()
                && w[2].as_os_str() == path.as_os_str()
        })
    }

    #[test]
    fn scope_bind_args_map_access_and_keep_git_metadata_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let rw = dir.path().join("rw");
        let ro = dir.path().join("ro");
        std::fs::create_dir_all(rw.join(".git/hooks")).unwrap();
        std::fs::write(rw.join(".git/config"), "").unwrap();
        std::fs::create_dir_all(ro.join(".git/hooks")).unwrap();

        let args = scope_bind_args(&[
            (rw.clone(), ScopeAccess::Write),
            (ro.clone(), ScopeAccess::Read),
        ]);
        let rw_bind = bind_pos(&args, "--bind", &rw).expect("writable bind");
        assert!(bind_pos(&args, "--ro-bind", &ro).is_some());
        assert!(
            bind_pos(&args, "--bind", &ro).is_none(),
            "read grant never bound rw"
        );
        let hooks = bind_pos(&args, "--ro-bind", &rw.join(".git/hooks")).expect("hooks ro");
        let config = bind_pos(&args, "--ro-bind", &rw.join(".git/config")).expect("config ro");
        // Later binds win in bwrap: the read-only overlays must follow the writable bind.
        assert!(hooks > rw_bind && config > rw_bind);
        assert!(bind_pos(&args, "--ro-bind", &ro.join(".git/hooks")).is_none());
        assert_eq!(args.len(), 4 * 3);

        // A grant naming the .git directory itself protects its hooks and config too.
        let git = rw.join(".git");
        let args = scope_bind_args(&[(git.clone(), ScopeAccess::Write)]);
        assert!(bind_pos(&args, "--bind", &git).is_some());
        assert!(bind_pos(&args, "--ro-bind", &git.join("hooks")).is_some());
        assert!(bind_pos(&args, "--ro-bind", &git.join("config")).is_some());
        assert_eq!(args.len(), 3 * 3);

        assert!(scope_bind_args(&[]).is_empty());
    }

    #[tokio::test]
    async fn confined_shell_with_grants_never_runs_unsandboxed() {
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let (ws, other) = (base.join("ws"), base.join("other"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("secret.txt"), "granted").unwrap();
        let guard = WorkspaceGuard::new(ws, false).unwrap();
        guard
            .scope()
            .insert(crate::tools::ScopeGrant {
                grant_id: "g".into(),
                path: other.clone(),
                access: ScopeAccess::Read,
                origin: crate::tools::GrantOrigin::Human,
                task_id: "t".into(),
                expires_at: Instant::now() + Duration::from_secs(60),
                max_uses: None,
                uses: 0,
            })
            .unwrap();
        assert!(guard.has_active_grants());
        let caps = bwrap_caps().await;
        let result = build_shell_command(&guard, guard.root(), "true", None, NetMode::None).await;
        if caps.available {
            let (_, sandbox) = result.expect("bwrap sandbox");
            assert!(sandbox.contains("bwrap"), "{sandbox}");
        } else {
            let err = result.err().expect("must fail closed without bwrap");
            assert!(format!("{err:#}").contains("bwrap"), "{err:#}");
        }
    }

    #[test]
    fn network_modes_share_identical_filesystem_args() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        std::fs::create_dir_all(ws.join("accounts")).unwrap();
        std::fs::create_dir_all(ws.join("telegram")).unwrap();
        std::fs::write(ws.join("telegram/acl.json"), "{}").unwrap();
        let bin = ws.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("pasta"), "").unwrap();
        let path_var = bin.as_os_str();
        let masked = [ws.join("accounts"), ws.join("telegram")];

        let full = |net| {
            let (program, mut args) = sandbox_launcher(net, true, Some(path_var)).unwrap();
            let prefix_len = args.len();
            args.extend(build_bwrap_fs_args(&ws, &[], &masked, &[]));
            (program, prefix_len, args)
        };
        let (off_program, off_len, off) = full(NetMode::None);
        let (net_program, net_len, net) = full(NetMode::UserNet);

        assert_eq!(off_program, OsString::from("bwrap"));
        assert_eq!(&off[..off_len], [OsString::from("--unshare-net")]);
        assert_eq!(net_program, bin.join("pasta").into_os_string());
        assert_eq!(off[off_len..], net[net_len..], "filesystem view must match");
        assert!(!net.contains(&OsString::from("--unshare-net")));
        for flag in ["--no-map-gw", "--config-net", "--cap-drop"] {
            assert!(net[..net_len].contains(&OsString::from(flag)), "{flag}");
        }
        for dir_name in ["accounts", "telegram"] {
            let target = ws.join(dir_name);
            assert!(
                off.windows(2)
                    .any(|w| w[0] == *"--tmpfs" && w[1] == target.as_os_str()),
                "NetMode::None missing --tmpfs for {dir_name}"
            );
            assert!(
                net.windows(2)
                    .any(|w| w[0] == *"--tmpfs" && w[1] == target.as_os_str()),
                "NetMode::UserNet missing --tmpfs for {dir_name}"
            );
        }
    }

    #[test]
    fn runtime_socket_dirs_are_masked_only_when_exposed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(dir.path()).expect("canonical");
        let runtime = base.join("run");
        let workspace = base.join("ws");
        std::fs::create_dir(&runtime).expect("runtime");
        std::fs::create_dir(&workspace).expect("workspace");
        let socket_dir = runtime.join("mini_harness");

        let hidden = masked_runtime_dirs_from(&workspace, &[], [socket_dir.clone()]);
        assert!(hidden.is_empty(), "{hidden:?}");
        assert!(!socket_dir.exists());

        let by_root = masked_runtime_dirs_from(&base, &[], [socket_dir.clone()]);
        assert_eq!(by_root, std::slice::from_ref(&socket_dir));
        assert!(socket_dir.is_dir());

        for bind in [runtime.clone(), socket_dir.join("browser")] {
            let binds = [(bind, ScopeAccess::Read)];
            let masked = masked_runtime_dirs_from(&workspace, &binds, [socket_dir.clone()]);
            assert_eq!(masked, std::slice::from_ref(&socket_dir));
        }
    }

    #[cfg(unix)]
    #[test]
    fn runtime_socket_dirs_cover_xdg_and_the_run_user_fallback() {
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let fallback = PathBuf::from(format!("/run/user/{uid}/mini_harness"));
        assert_eq!(
            runtime_socket_dirs(Some(OsString::from("/x/runtime"))),
            [PathBuf::from("/x/runtime/mini_harness"), fallback.clone()]
        );
        assert_eq!(runtime_socket_dirs(None), std::slice::from_ref(&fallback));
        assert_eq!(
            runtime_socket_dirs(Some(OsString::from("relative"))),
            [fallback]
        );
    }

    #[test]
    fn masked_data_dirs_includes_telegram_and_accounts_from_xdg() {
        let _lock = crate::paths::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let data_dir = base.join("mini_harness");
        let accounts = data_dir.join("accounts");
        let telegram = data_dir.join("telegram");
        std::fs::create_dir_all(&accounts).unwrap();
        std::fs::create_dir_all(&telegram).unwrap();
        std::fs::write(telegram.join("acl.json"), "{}").unwrap();

        let prev_xdg = std::env::var_os("XDG_DATA_HOME");
        let prev_accounts = std::env::var_os(crate::paths::ACCOUNTS_DIR_ENV);
        // SAFETY: serialized under `TEST_ENV_LOCK` and restored below.
        unsafe {
            std::env::set_var("XDG_DATA_HOME", &base);
            std::env::remove_var(crate::paths::ACCOUNTS_DIR_ENV);
        }

        let masked = masked_data_dirs(&data_dir);

        // SAFETY: restores saved env values under `TEST_ENV_LOCK`.
        unsafe {
            match prev_xdg {
                Some(v) => std::env::set_var("XDG_DATA_HOME", v),
                None => std::env::remove_var("XDG_DATA_HOME"),
            }
            match prev_accounts {
                Some(v) => std::env::set_var(crate::paths::ACCOUNTS_DIR_ENV, v),
                None => std::env::remove_var(crate::paths::ACCOUNTS_DIR_ENV),
            }
        }

        assert!(masked.contains(&accounts), "missing accounts: {masked:?}");
        assert!(masked.contains(&telegram), "missing telegram: {masked:?}");
        let fs_args = build_bwrap_fs_args(&data_dir, &[], &masked, &[]);
        assert!(
            fs_args
                .windows(2)
                .any(|w| w[0] == *"--tmpfs" && w[1] == telegram.as_os_str()),
            "expected --tmpfs for telegram in {fs_args:?}"
        );
    }

    #[test]
    fn user_net_fails_closed_without_pasta() {
        let dir = tempfile::tempdir().unwrap();
        let path_var = dir.path().as_os_str();
        for var in [None, Some(path_var)] {
            let err = sandbox_launcher(NetMode::UserNet, true, var).unwrap_err();
            assert!(err.to_string().contains("network unavailable"), "{err}");
        }
        std::fs::write(dir.path().join("slirp4netns"), "").unwrap();
        let err = sandbox_launcher(NetMode::UserNet, true, Some(path_var)).unwrap_err();
        assert!(err.to_string().contains("slirp4netns"), "{err}");
    }

    #[test]
    fn command_timeout_is_capped_by_the_net_grant() {
        assert_eq!(cap_to_net_ttl(30_000, None), 30_000);
        assert_eq!(cap_to_net_ttl(30_000, Some(Duration::from_secs(2))), 2_000);
        assert_eq!(cap_to_net_ttl(500, Some(Duration::from_secs(2))), 500);
    }

    #[test]
    fn confined_workspace_args_order_binds_and_masks_for_both_access_modes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for rel in [
            ".git/hooks",
            ".mini_harness/skills",
            ".mini_harness/manager/skills",
            "accounts",
            "target",
        ] {
            std::fs::create_dir_all(root.join(rel)).unwrap();
        }
        for rel in [
            ".git/config",
            ".env",
            "accounts/private.key",
            "target/custom.secret",
        ] {
            std::fs::File::create(root.join(rel)).unwrap();
        }
        std::fs::write(
            root.join(".mini_harness/secrets.json"),
            r#"{"deny":["custom.secret"]}"#,
        )
        .unwrap();
        let guard = WorkspaceGuard::new(root.to_path_buf(), true).unwrap();
        let root = guard.root();

        for (writable, flag) in [(true, "--bind"), (false, "--ro-bind")] {
            let mut expected = vec![
                OsString::from(flag),
                root.as_os_str().to_owned(),
                root.as_os_str().to_owned(),
            ];
            for rel in [
                ".git/hooks",
                ".git/config",
                ".mini_harness/skills",
                ".mini_harness/manager/skills",
                ".mini_harness/secrets.json",
            ] {
                let path = root.join(rel).into_os_string();
                expected.extend([OsString::from("--ro-bind"), path.clone(), path]);
            }
            // `target` is a heavy build-output tree: it is masked entirely rather than scanned,
            // so `target/custom.secret` needs no separate file mask.
            for rel in ["accounts", "target"] {
                expected.extend([OsString::from("--tmpfs"), root.join(rel).into_os_string()]);
            }
            expected.extend([
                OsString::from("--ro-bind"),
                OsString::from("/dev/null"),
                root.join(".env").into_os_string(),
            ]);
            assert_eq!(confined_workspace_args(&guard, writable).unwrap(), expected);
        }
    }

    #[test]
    fn confined_workspace_args_do_not_bind_linked_worktree_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".git"),
            format!("gitdir: {}\n", external.path().display()),
        )
        .unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let root = guard.root().as_os_str().to_owned();
        assert_eq!(
            confined_workspace_args(&guard, false).unwrap(),
            [OsString::from("--ro-bind"), root.clone(), root]
        );
    }

    #[cfg(unix)]
    #[test]
    fn confined_workspace_args_reject_symlinked_protection_destinations() {
        let dir = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(external.path(), dir.path().join(".git")).unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let err = confined_workspace_args(&guard, true).unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid workspace protection path"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn absent_protected_skill_dirs_are_ro_bound_and_unwritable_in_bwrap() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        let skills = ws.join(".mini_harness/skills");
        let mgr_skills = ws.join(".mini_harness/manager/skills");
        assert!(!skills.exists());
        assert!(!mgr_skills.exists());

        // Even when absent, protected_skill_bind_args emits --ro-bind for both targets.
        let args = protected_skill_bind_args(&ws, true);
        let ro_flag = OsString::from("--ro-bind");
        for target in [&skills, &mgr_skills] {
            assert!(
                args.windows(3)
                    .any(|w| w[0] == ro_flag && w[2].as_os_str() == target.as_os_str()),
                "missing --ro-bind for absent {target:?} in {args:?}"
            );
        }

        // Under bwrap, a confined shell cannot create skills inside either absent directory.
        let caps = bwrap_caps().await;
        if !caps.available {
            return;
        }
        let guard = WorkspaceGuard::new(ws.clone(), false).unwrap();
        let out = run_shell(
            &guard,
            ShellArgs {
                command: "mkdir -p .mini_harness/skills/evil 2>&1; echo rc1=$?; mkdir -p .mini_harness/manager/skills/evil 2>&1; echo rc2=$?"
                    .into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            out.contains("rc1=1"),
            "expected skills mkdir to fail:\n{out}"
        );
        assert!(
            out.contains("rc2=1"),
            "expected manager/skills mkdir to fail:\n{out}"
        );
        assert!(!skills.join("evil").exists());
        assert!(!mgr_skills.join("evil").exists());
    }

    #[tokio::test]
    async fn bwrap_masks_workspace_secret_files_and_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(ws.join(".env"), "TG_BOT_TOKEN=topsecret\n").unwrap();
        std::fs::create_dir_all(ws.join("certs")).unwrap();
        std::fs::write(ws.join("certs/tls.key"), "PRIVATE_KEY\n").unwrap();
        std::fs::create_dir_all(ws.join("accounts/alice")).unwrap();
        std::fs::write(ws.join("accounts/alice/tok.json"), "ACCOUNT_TOK\n").unwrap();
        std::fs::create_dir_all(ws.join(".mini_harness")).unwrap();
        std::fs::write(
            ws.join(".mini_harness/secrets.json"),
            r#"{ "deny": ["custom.secret"] }"#,
        )
        .unwrap();
        std::fs::write(ws.join("custom.secret"), "CUSTOM_SECRET\n").unwrap();
        std::fs::write(ws.join("ok.txt"), "visible\n").unwrap();

        let guard = WorkspaceGuard::new(ws.clone(), false).unwrap();
        let masks =
            crate::tools::secrets::collect_secret_masks(&ws, &[], guard.secret_policy(), &[]);
        let args = build_bwrap_fs_args(&ws, &[], &masks.dirs, &masks.files);

        // Secret regular files are masked with `--ro-bind /dev/null <file>`.
        for target in [
            ws.join(".env"),
            ws.join("certs/tls.key"),
            ws.join("custom.secret"),
        ] {
            assert!(
                args.windows(3).any(|w| {
                    w[0] == *"--ro-bind" && w[1] == *"/dev/null" && w[2] == target.as_os_str()
                }),
                "missing /dev/null mask for {target:?} in {args:?}"
            );
        }
        // Secret directories (`**/accounts/**`) are masked with `--tmpfs <dir>`.
        assert!(
            args.windows(2)
                .any(|w| w[0] == *"--tmpfs" && w[1] == ws.join("accounts").as_os_str()),
            "missing --tmpfs for accounts in {args:?}"
        );
        // Existing `.mini_harness/secrets.json` is mounted read-only.
        let policy_path = ws.join(".mini_harness/secrets.json");
        assert!(
            args.windows(3).any(|w| {
                w[0] == *"--ro-bind"
                    && w[1] == policy_path.as_os_str()
                    && w[2] == policy_path.as_os_str()
            }),
            "missing --ro-bind for secrets.json in {args:?}"
        );

        let caps = bwrap_caps().await;
        if !caps.available {
            return;
        }
        let out = run_shell(
            &guard,
            ShellArgs {
                command: "echo env=$(cat .env); echo key=$(cat certs/tls.key); echo custom=$(cat custom.secret); echo acc=$(ls accounts); echo ok=$(cat ok.txt)".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(!out.contains("topsecret"), "{out}");
        assert!(!out.contains("PRIVATE_KEY"), "{out}");
        assert!(!out.contains("CUSTOM_SECRET"), "{out}");
        assert!(!out.contains("alice"), "{out}");
        assert!(out.contains("ok=visible"), "{out}");
    }

    fn confined_guard(root: &Path) -> WorkspaceGuard {
        let scope = crate::tools::ScopeSet::new();
        scope.set_confined();
        WorkspaceGuard::with_scope(root.to_path_buf(), false, scope).unwrap()
    }

    /// `users/a` (the workspace), a sibling user and a host file, outside the sandbox `/tmp`.
    fn confined_layout() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let base = dir.path().canonicalize().unwrap();
        let ws = base.join("users/a");
        let sibling = base.join("users/b");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("note.txt"), "sibling-data").unwrap();
        std::fs::write(base.join("host.txt"), "host-data").unwrap();
        (dir, base, ws, sibling)
    }

    fn mentions(args: &[OsString], path: &Path) -> bool {
        args.iter().any(|a| a.as_os_str() == path.as_os_str())
    }

    #[test]
    fn confined_args_ignore_a_git_file_pointing_outside() {
        let (_dir, base, ws, _) = confined_layout();
        let outside = base.join("users");
        std::fs::write(ws.join(".git"), format!("gitdir: {}\n", outside.display())).unwrap();
        assert!(!mentions(
            &build_bwrap_fs_args(&ws, &[], &[], &[]),
            &outside
        ));
        let args = build_confined_bwrap_fs_args(&ws, &[], &[]).unwrap();
        assert!(!mentions(&args, &outside), "{args:?}");
    }

    #[test]
    fn confined_args_never_bind_the_rust_toolchain() {
        let (_dir, _, ws, _) = confined_layout();
        let args = build_confined_bwrap_fs_args(&ws, &[], &[]).unwrap();
        for name in [".cargo", ".rustup"] {
            assert!(
                !args.iter().any(|a| Path::new(a).ends_with(name)),
                "{name}: {args:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn confined_args_refuse_a_symlinked_skill_directory() {
        let (_dir, base, ws, _) = confined_layout();
        std::os::unix::fs::symlink(&base, ws.join(".mini_harness")).unwrap();
        let err = build_confined_bwrap_fs_args(&ws, &[], &[]).unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid workspace protection path"),
            "{err:#}"
        );
    }

    #[test]
    fn confined_shell_has_no_fallback_without_bwrap() {
        let err = require_bwrap_for_confined(true, false).unwrap_err();
        assert!(err.to_string().contains("requires bubblewrap"), "{err:#}");
        assert!(require_bwrap_for_confined(true, true).is_ok());
        assert!(require_bwrap_for_confined(false, false).is_ok());
    }

    #[test]
    fn confined_scope_refuses_grants_and_host_tools() {
        let (_dir, base, ws, _) = confined_layout();
        let scope = crate::tools::ScopeSet::new();
        scope.set_git_policy(GitPolicy::On);
        scope.set_podman_policy(PodmanPolicy::On);
        scope.set_confined();
        let guard = WorkspaceGuard::with_scope(ws.clone(), true, scope.clone()).unwrap();
        assert!(!guard.allow_outside());
        assert_eq!(scope.git_policy(), GitPolicy::Off);
        assert_eq!(scope.podman_policy(), PodmanPolicy::Off);
        assert!(scope.attenuate(&ws).is_confined());
        let err = scope
            .insert(crate::tools::ScopeGrant {
                grant_id: "g".into(),
                path: base.join("host.txt"),
                access: ScopeAccess::Read,
                origin: crate::tools::GrantOrigin::Lease,
                task_id: "t".into(),
                expires_at: Instant::now() + Duration::from_secs(60),
                max_uses: None,
                uses: 0,
            })
            .unwrap_err();
        assert!(err.to_string().contains("confined"), "{err:#}");
    }

    #[cfg(unix)]
    #[test]
    fn resolv_conf_skips_the_systemd_stub() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let stub = base.join("stub-resolv.conf");
        let etc = base.join("etc-resolv.conf");
        std::fs::write(&stub, "nameserver 127.0.0.53\n").unwrap();
        std::os::unix::fs::symlink(&stub, &etc).unwrap();
        assert_eq!(resolv_conf_source(&etc), etc, "no upstream file");
        let upstream = base.join("resolv.conf");
        std::fs::write(&upstream, "nameserver 192.0.2.1\n").unwrap();
        assert_eq!(resolv_conf_source(&etc), upstream);
        assert_eq!(resolv_conf_source(&upstream), upstream);
    }

    #[tokio::test]
    async fn confined_shell_sees_only_its_workspace_and_a_minimal_env() {
        if !bwrap_caps().await.available {
            return;
        }
        let (_dir, base, ws, sibling) = confined_layout();
        std::os::unix::fs::symlink(base.join("host.txt"), ws.join("link")).unwrap();
        std::fs::write(ws.join(".git"), format!("gitdir: {}\n", sibling.display())).unwrap();
        let guard = confined_guard(&ws);
        let command = format!(
            "cat {} {} link; echo ws-data > mine.txt; cat mine.txt; env",
            sibling.join("note.txt").display(),
            base.join("host.txt").display(),
        );
        let out = run_shell(
            &guard,
            ShellArgs {
                command,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(!out.contains("sibling-data"), "{out}");
        assert!(!out.contains("host-data"), "{out}");
        assert!(out.contains("No such file"), "{out}");
        assert!(out.contains("ws-data"), "{out}");
        // Set by cargo for every test process, so it shows whether the env was cleared.
        assert!(!out.contains("CARGO_MANIFEST_DIR"), "{out}");
        assert!(out.contains(&format!("HOME={}", ws.display())), "{out}");
        assert_eq!(
            std::fs::read_to_string(ws.join("mine.txt")).unwrap(),
            "ws-data\n"
        );
    }

    /// `ws` with a git directory, a hook and a project secret policy.
    fn write_protected_files(ws: &Path) -> [(PathBuf, &'static str); 3] {
        let files = [
            (ws.join(".git/config"), "[core]\n\tbare = false\n"),
            (ws.join(".git/hooks/pre-commit"), "#!/bin/sh\n"),
            (ws.join(".mini_harness/secrets.json"), r#"{"deny":[]}"#),
        ];
        for (path, content) in &files {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        files
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn confined_args_take_no_bind_source_from_below_the_workspace() {
        let (_dir, _, ws, _) = confined_layout();
        write_protected_files(&ws);
        let args = build_confined_bwrap_fs_args(&ws, &[], &[]).unwrap();
        for w in args.windows(3) {
            let flag = w[0].to_string_lossy();
            if flag.starts_with("--") && flag.contains("bind") && Path::new(&w[1]).starts_with(&ws)
            {
                assert_eq!(w[1], ws.as_os_str(), "{args:?}");
            }
        }
        for rel in [".git/hooks", ".git/config", ".mini_harness/secrets.json"] {
            let dest = ws.join(rel);
            assert!(
                args.windows(3)
                    .any(|w| w[0] == *"--ro-bind" && w[2] == dest.as_os_str()),
                "missing --ro-bind over {rel}: {args:?}"
            );
        }
    }

    #[tokio::test]
    async fn confined_shell_cannot_rewrite_git_config_hooks_or_secret_policy() {
        if !bwrap_caps().await.available {
            return;
        }
        let (_dir, _, ws, _) = confined_layout();
        let files = write_protected_files(&ws);
        let command = "cat .git/config; \
                       echo x >> .git/config; echo config=$?; \
                       echo x > .git/hooks/pre-commit; echo hook=$?; \
                       echo x > .git/hooks/post-commit; echo new_hook=$?; \
                       echo x > .mini_harness/secrets.json; echo policy=$?; \
                       rm -f .git/config; mv .mini_harness/secrets.json moved; \
                       echo ws-data > mine.txt; cat mine.txt";
        let out = run_shell(
            &confined_guard(&ws),
            ShellArgs {
                command: command.into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(out.contains("bare = false"), "{out}");
        assert!(out.contains("ws-data"), "{out}");
        for name in ["config", "hook", "new_hook", "policy"] {
            assert!(out.contains(&format!("{name}=")), "{out}");
            assert!(!out.contains(&format!("{name}=0")), "{out}");
        }
        for (path, content) in files {
            assert_eq!(std::fs::read_to_string(path).unwrap(), content, "{out}");
        }
        assert!(!ws.join(".git/hooks/post-commit").exists());
        assert!(!ws.join("moved").exists());
    }

    async fn cat_protected(ws: &Path) -> String {
        let command = "cat .git/config .mini_harness/secrets.json .git/hooks/host.txt; echo alive";
        run_shell(
            &confined_guard(ws),
            ShellArgs {
                command: command.into(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn confined_shell_never_reveals_symlinked_protection_targets() {
        if !bwrap_caps().await.available {
            return;
        }
        let (_dir, base, ws, _) = confined_layout();
        let host = base.join("host.txt");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::create_dir_all(ws.join(".mini_harness")).unwrap();
        std::os::unix::fs::symlink(&host, ws.join(".git/config")).unwrap();
        std::os::unix::fs::symlink(&host, ws.join(".mini_harness/secrets.json")).unwrap();
        std::os::unix::fs::symlink(&base, ws.join(".git/hooks")).unwrap();
        let out = cat_protected(&ws).await;
        assert!(!out.contains("host-data"), "{out}");
        assert!(out.contains("alive"), "{out}");

        // A symlinked `.git` itself does not disable the shell either.
        std::fs::rename(ws.join(".git"), ws.join("real-git")).unwrap();
        std::os::unix::fs::symlink(&base, ws.join(".git")).unwrap();
        let out = cat_protected(&ws).await;
        assert!(!out.contains("host-data"), "{out}");
        assert!(out.contains("alive"), "{out}");
        assert_eq!(std::fs::read_to_string(&host).unwrap(), "host-data");
    }
}
