//! The update job: written by the server after human approval, executed by
//! `mini_harness update apply --job <file>` in a detached `systemd-run --user` unit.

use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use harness_core::fleet::redact::redact_secrets;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::pending::{
    PENDING_TTL_SECS, PendingUpdate, pending_path, write_failed_update, write_pending,
    write_private_atomic,
};
use super::swap::{atomic_swap_binary, rollback_binary};
use super::verify::{
    BinarySourceKind, is_sha256_hex, read_private_file, sha256_file, sha256_hex, sha256_matches,
    valid_id, validate_binary_source, verify_elf64_host,
};
use super::{UpdateConfig, UpdateInitiator, UpdateMode};
use crate::fleet::proto::random_hex;
use crate::fleet::store_util::now_unix;

const JOB_MAX_BYTES: u64 = 256 * 1024;
/// A job file older than this is never executed.
const JOB_MAX_AGE_SECS: u64 = 3600;
const HEALTH_DEADLINE: Duration = Duration::from_secs(30);
const MAX_ERROR_CHARS: usize = 4000;

static BUILD_IDENTITY: OnceLock<(String, String)> = OnceLock::new();

/// Lets the `mini_harness` binary report its own version and git SHA (the server crate cannot see
/// the root crate's `build.rs` environment). Call once at startup; later calls are ignored.
pub fn set_build_identity(version: &str, git_sha: &str) {
    let _ = BUILD_IDENTITY.set((version.to_string(), git_sha.to_string()));
}

/// `{ "version", "git_sha" }` of the running binary.
pub fn build_version_info() -> Value {
    let (version, sha) = match BUILD_IDENTITY.get() {
        Some((v, s)) => (v.as_str(), s.as_str()),
        None => (
            env!("CARGO_PKG_VERSION"),
            option_env!("MINI_HARNESS_GIT_SHA").unwrap_or("unknown"),
        ),
    };
    json!({ "version": version, "git_sha": sha })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateJob {
    pub id: String,
    /// Set only by the approval path; the runner refuses a job without it.
    pub approved: bool,
    pub mode: UpdateMode,
    pub initiator: UpdateInitiator,
    pub approved_by: String,
    pub config: UpdateConfig,
    pub data_dir: PathBuf,
    pub created_at: u64,
    /// Source mode only: the `HEAD` of the checkout at submit time. A build without `pull` must
    /// still see exactly this commit.
    #[serde(default)]
    pub expected_head: Option<String>,
}

/// Runs a short git command synchronously and returns trimmed stdout.
fn git_sync(repo: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .context("failed to run git")?;
    if !out.status.success() {
        bail!(
            "`git {}` failed: {}",
            args.first().copied().unwrap_or(""),
            clip(&String::from_utf8_lossy(&out.stderr))
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `(HEAD sha, working tree clean)` of the configured source checkout.
pub fn source_head_state(cfg: &UpdateConfig) -> anyhow::Result<(String, bool)> {
    let repo = Path::new(&cfg.source_repo);
    let head = git_sync(repo, &["rev-parse", "HEAD"])?;
    if head.is_empty() || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("unexpected `git rev-parse HEAD` output");
    }
    let clean = git_sync(repo, &["status", "--porcelain"])?.is_empty();
    Ok((head, clean))
}

/// First 10 characters of a commit SHA, for prompts and audit.
pub fn short_sha(sha: &str) -> &str {
    sha.get(..sha.len().min(10)).unwrap_or(sha)
}

fn jobs_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("update").join("jobs")
}

/// `<data>/update/jobs/<id>.json`.
pub fn job_path(data_dir: &Path, id: &str) -> PathBuf {
    jobs_dir(data_dir).join(format!("{id}.json"))
}

fn write_job(job: &UpdateJob) -> anyhow::Result<PathBuf> {
    if !valid_id(&job.id) {
        bail!("invalid update id");
    }
    let dir = jobs_dir(&job.data_dir);
    std::fs::create_dir_all(&dir)?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    let path = job_path(&job.data_dir, &job.id);
    write_private_atomic(&path, &serde_json::to_vec_pretty(job)?)?;
    Ok(path)
}

/// Checks everything that can be checked before a human is asked (and again before running).
pub fn validate_mode(mode: &UpdateMode, cfg: &UpdateConfig) -> anyhow::Result<()> {
    match mode {
        UpdateMode::Source { pull, .. } => {
            if *pull && !cfg.allow_pull {
                bail!("`pull` is disabled by [update] allow_pull");
            }
            let repo = Path::new(&cfg.source_repo);
            if !repo.join("Cargo.toml").is_file() {
                bail!("[update] source_repo is not a Cargo workspace");
            }
            for r in [&cfg.git_remote, &cfg.git_branch] {
                if !valid_git_ref(r) {
                    bail!("[update] git_remote/git_branch contain unsupported characters");
                }
            }
        }
        UpdateMode::Binary {
            source,
            sha256,
            worker_lite_source,
            worker_lite_sha256,
        } => {
            if !is_sha256_hex(sha256) {
                bail!("`sha256` must be 64 hex digits");
            }
            validate_binary_source(source, cfg)?;
            match (worker_lite_source, worker_lite_sha256) {
                (None, None) => {}
                (Some(src), Some(sha)) => {
                    if !is_sha256_hex(sha) {
                        bail!("`worker_lite_sha256` must be 64 hex digits");
                    }
                    validate_binary_source(src, cfg)?;
                }
                _ => bail!("worker-lite needs both a source and a sha256"),
            }
        }
    }
    Ok(())
}

fn valid_git_ref(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}

/// Validates, writes an approved job and starts it detached. Returns the update id.
///
/// Callers must already hold a human approval (Telegram step-up, Web step-up, CLI, or an approved
/// Main Agent `update_request`).
pub fn submit_update(
    cfg: &UpdateConfig,
    data_dir: &Path,
    mode: UpdateMode,
    initiator: UpdateInitiator,
    approved_by: &str,
) -> anyhow::Result<String> {
    validate_mode(&mode, cfg)?;
    let install_dir = cfg.resolved_install_dir()?;
    let expected_head = match &mode {
        UpdateMode::Source { .. } => {
            let (head, clean) = source_head_state(cfg)?;
            if matches!(initiator, UpdateInitiator::MainAgent { .. }) && !clean {
                bail!(
                    "source checkout has uncommitted changes; an agent cannot start a source update"
                );
            }
            Some(head)
        }
        UpdateMode::Binary { .. } => None,
    };
    let id = format!("upd-{}", random_hex(6));
    let job = UpdateJob {
        id: id.clone(),
        approved: true,
        mode,
        initiator,
        approved_by: approved_by.to_string(),
        config: cfg.clone(),
        data_dir: data_dir.to_path_buf(),
        created_at: now_unix(),
        expected_head,
    };
    let path = write_job(&job)?;
    if let Err(err) = spawn_detached_update(&path, &install_dir) {
        let _ = std::fs::remove_file(&path);
        return Err(err);
    }
    Ok(id)
}

/// `systemd-run --user --unit=mini-harness-update-<id> --collect <mini_harness> update apply --job <file>`.
pub fn spawn_detached_update(job_path: &Path, install_dir: &Path) -> anyhow::Result<()> {
    let id = job_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| valid_id(s))
        .ok_or_else(|| anyhow!("job file name is not a valid update id"))?;
    let bin = install_dir.join("mini_harness");
    if !bin.is_file() {
        bail!(
            "{} not found; cannot start the update runner",
            bin.display()
        );
    }
    let job_sha256 = sha256_file(job_path)?;
    let output = std::process::Command::new("systemd-run")
        .arg("--user")
        .arg(format!("--unit=mini-harness-update-{id}"))
        .arg("--collect")
        .arg(&bin)
        .args(["update", "apply", "--job"])
        .arg(job_path)
        .args(["--job-sha256", &job_sha256])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("failed to run systemd-run")?;
    if !output.status.success() {
        bail!(
            "systemd-run failed: {}",
            clip(&String::from_utf8_lossy(&output.stderr))
        );
    }
    Ok(())
}

fn clip(text: &str) -> String {
    let text = redact_secrets(text.trim());
    if text.chars().count() <= MAX_ERROR_CHARS {
        return text;
    }
    let tail: String = text
        .chars()
        .rev()
        .take(MAX_ERROR_CHARS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{tail}")
}

/// Executes an approved job file. Used by `mini_harness update apply --job`.
///
/// When `expected_job_sha256` is given (always, for `systemd-run` launches) the bytes that are
/// about to be parsed must hash to it, so a job file swapped after approval is refused.
pub async fn run_apply_job(
    job_path: &Path,
    expected_job_sha256: Option<&str>,
) -> anyhow::Result<()> {
    let bytes = read_private_file(job_path, JOB_MAX_BYTES)?;
    check_job_sha256(&bytes, expected_job_sha256)?;
    let job: UpdateJob = serde_json::from_slice(&bytes).context("invalid update job")?;
    let expected_name = format!("{}.json", job.id);
    if !valid_id(&job.id)
        || job_path.file_name().and_then(|n| n.to_str()) != Some(expected_name.as_str())
    {
        bail!("job file name does not match its id");
    }
    if !job.approved {
        bail!("update job is not approved");
    }
    if now_unix().saturating_sub(job.created_at) > JOB_MAX_AGE_SECS {
        bail!("update job is stale");
    }
    let _lock = acquire_lock(&job.data_dir)?;
    // Consuming the job file makes a replay impossible.
    let running = job_path.with_file_name(format!("{}.running.json", job.id));
    std::fs::rename(job_path, &running).context("failed to claim the job file")?;

    eprintln!("[update] {} started: {}", job.id, job.mode.summary());
    let result = apply_locked(&job).await;
    let (status, error) = match &result {
        Ok(()) => ("ok", None),
        Err(err) => ("failed", Some(clip(&format!("{err:#}")))),
    };
    let done = json!({ "id": job.id, "status": status, "error": error, "finished_at": now_unix() });
    let _ = write_private_atomic(
        &job_path.with_file_name(format!("{}.result.json", job.id)),
        done.to_string().as_bytes(),
    );
    // If the update failed *before* swapping binaries (so no server restart or rollback trigger
    // was written to `pending_update.json`), leave a one-shot `failed_update.json` trigger so the
    // still-running server notifies Telegram and wakes the Main Agent with `update_completed`.
    if let Err(err) = &result
        && !pending_path(&job.data_dir).exists()
    {
        let info = build_version_info();
        let failed = PendingUpdate {
            id: job.id.clone(),
            initiator: job.initiator.clone(),
            mode: job.mode.clone(),
            source_summary: job.mode.summary(),
            old_version: info["version"].as_str().unwrap_or("unknown").to_string(),
            old_git_sha: info["git_sha"].as_str().unwrap_or("unknown").to_string(),
            expected_new_git_sha: job.expected_head.clone(),
            expected_new_sha256: None,
            approved_by: job.approved_by.clone(),
            requested_at: job.created_at,
            expires_at: now_unix() + PENDING_TTL_SECS,
            status: "failed".into(),
            error: Some(clip(&format!("{err:#}"))),
        };
        if let Err(werr) = write_failed_update(&job.data_dir, &failed) {
            eprintln!(
                "[update] {} failed to write failed_update trigger: {werr:#}",
                job.id
            );
        }
    }
    let _ = std::fs::rename(
        &running,
        job_path.with_file_name(format!("{}.done.json", job.id)),
    );
    match &result {
        Ok(()) => eprintln!("[update] {} finished", job.id),
        Err(err) => eprintln!("[update] {} failed: {}", job.id, clip(&format!("{err:#}"))),
    }
    result
}

/// Constant-time check of the job bytes against the hash passed on the command line.
pub(super) fn check_job_sha256(bytes: &[u8], expected: Option<&str>) -> anyhow::Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let actual = sha256_hex(bytes);
    if !sha256_matches(expected, &actual) {
        bail!("update job does not match --job-sha256; refusing to run it");
    }
    Ok(())
}

fn acquire_lock(data_dir: &Path) -> anyhow::Result<std::fs::File> {
    let dir = data_dir.join("update");
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join("update.lock"))
        .context("failed to open update.lock")?;
    // SAFETY: the descriptor is valid for the lifetime of `file`.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        bail!("another update is already running");
    }
    Ok(file)
}

/// New binaries placed next to their targets, ready for an atomic rename.
struct Staged {
    files: Vec<(PathBuf, PathBuf)>,
    expected_git_sha: Option<String>,
}

async fn apply_locked(job: &UpdateJob) -> anyhow::Result<()> {
    let cfg = &job.config;
    validate_mode(&job.mode, cfg)?;
    let install_dir = cfg.resolved_install_dir()?;
    if !install_dir.is_dir() {
        bail!("install dir {} does not exist", install_dir.display());
    }
    let info = build_version_info();
    let staged = match &job.mode {
        UpdateMode::Source { pull, build_web } => {
            build_source(job, *pull, *build_web, &install_dir).await?
        }
        UpdateMode::Binary { .. } => stage_binary(job, &install_dir).await?,
    };
    let main_stage = staged
        .files
        .first()
        .map(|(stage, _)| stage.clone())
        .ok_or_else(|| anyhow!("nothing to install"))?;
    let new_sha256 = sha256_file(&main_stage)?;

    let mut pending = PendingUpdate {
        id: job.id.clone(),
        initiator: job.initiator.clone(),
        mode: job.mode.clone(),
        source_summary: job.mode.summary(),
        old_version: info["version"].as_str().unwrap_or("unknown").to_string(),
        old_git_sha: info["git_sha"].as_str().unwrap_or("unknown").to_string(),
        expected_new_git_sha: staged.expected_git_sha.clone(),
        expected_new_sha256: Some(new_sha256),
        approved_by: job.approved_by.clone(),
        requested_at: job.created_at,
        expires_at: now_unix() + PENDING_TTL_SECS,
        status: "pending".into(),
        error: None,
    };

    let mut swapped: Vec<PathBuf> = Vec::new();
    for (stage, target) in &staged.files {
        if let Err(err) = atomic_swap_binary(stage, target) {
            rollback_all(&swapped);
            return Err(err);
        }
        swapped.push(target.clone());
    }
    if let Err(err) = write_pending(&job.data_dir, &pending) {
        rollback_all(&swapped);
        return Err(err.context("failed to write the pending update trigger"));
    }

    let healthy = restart_and_check(&cfg.services).await;
    if let Err(err) = healthy {
        eprintln!("[update] health check failed, rolling back: {err:#}");
        rollback_all(&swapped);
        pending.status = "rolled_back".into();
        let _ = write_pending(&job.data_dir, &pending);
        let _ = restart_and_check(&cfg.services).await;
        return Err(err.context("update rolled back"));
    }
    Ok(())
}

/// Restores every `.bak` of the given targets (best effort, logged).
fn rollback_all(targets: &[PathBuf]) {
    for target in targets {
        if let Err(err) = rollback_binary(target) {
            eprintln!("[update] rollback of {} failed: {err:#}", target.display());
        }
    }
}

// ---------------------------------------------------------------- command helpers

/// Host variables a build may see; everything else (tokens, API keys) is dropped.
const BUILD_ENV_KEYS: [&str; 5] = ["PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME", "USER"];

async fn run_cmd(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    envs: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<String> {
    run_cmd_inner(
        program,
        args,
        cwd,
        envs,
        (!timeout.is_zero()).then_some(timeout),
        false,
    )
    .await
}

/// Like [`run_cmd`] but starts from an empty environment plus [`BUILD_ENV_KEYS`] (cargo, bun).
async fn run_build_cmd(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    envs: &[(&str, &str)],
    timeout: Option<Duration>,
) -> anyhow::Result<String> {
    run_cmd_inner(program, args, cwd, envs, timeout, true).await
}

async fn run_cmd_inner(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    envs: &[(&str, &str)],
    timeout: Option<Duration>,
    minimal_env: bool,
) -> anyhow::Result<String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if minimal_env {
        cmd.env_clear();
        for key in BUILD_ENV_KEYS {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
    }
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let label = format!("{program} {}", args.first().copied().unwrap_or(""));
    let out = match timeout {
        Some(limit) => tokio::time::timeout(limit, cmd.output())
            .await
            .map_err(|_| anyhow!("`{label}` timed out after {}s", limit.as_secs()))?
            .with_context(|| format!("failed to run `{label}`"))?,
        None => cmd
            .output()
            .await
            .with_context(|| format!("failed to run `{label}`"))?,
    };
    if !out.status.success() {
        let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stdout));
        bail!("`{label}` failed ({}): {}", out.status, clip(&text));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `explicit`, else `$HOME/<home_rel>/name`, else `name` on `PATH`, else bare `name`.
fn resolve_tool(explicit: Option<&str>, name: &str, home_rel: &str) -> String {
    resolve_tool_with(
        explicit,
        name,
        home_rel,
        std::env::var_os("HOME").as_deref(),
        std::env::var_os("PATH").as_deref(),
    )
}

/// Pure, testable core of [`resolve_tool`].
pub(super) fn resolve_tool_with(
    explicit: Option<&str>,
    name: &str,
    home_rel: &str,
    home: Option<&std::ffi::OsStr>,
    path: Option<&std::ffi::OsStr>,
) -> String {
    if let Some(e) = explicit.filter(|e| !e.trim().is_empty()) {
        return e.to_string();
    }
    let runnable = |p: &Path| {
        p.metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    };
    // The user's own toolchain (`~/.bun/bin`, `~/.cargo/bin`) wins over PATH: a systemd unit's
    // PATH often reaches an older distro package first (e.g. /usr/bin/bun 1.3 cannot parse the
    // lockfile written by ~/.bun/bin/bun 1.4, so `bun install --frozen-lockfile` fails).
    if let Some(home) = home {
        let candidate = Path::new(home).join(home_rel).join(name);
        if runnable(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    if let Some(path) = path {
        for dir in std::env::split_paths(path) {
            let candidate = dir.join(name);
            if runnable(&candidate) {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    name.to_string()
}

// ---------------------------------------------------------------- source mode

/// An isolated `git worktree` of one commit, removed again on drop. Edits made to the live
/// checkout while the build runs can never enter the build.
struct WorktreeGuard {
    repo: PathBuf,
    path: PathBuf,
}

impl WorktreeGuard {
    fn create(repo: &Path, path: PathBuf, sha: &str) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).context("failed to create the build worktree directory")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        let guard = Self {
            repo: repo.to_path_buf(),
            path,
        };
        let path_str = guard.path.to_string_lossy().into_owned();
        // `sha` is a verified hex object name, so it cannot be mistaken for an option.
        git_sync(repo, &["worktree", "add", "--detach", &path_str, sha])?;
        Ok(guard)
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        let path = self.path.to_string_lossy().into_owned();
        let _ = git_sync(&self.repo, &["worktree", "remove", "--force", &path]);
        let _ = std::fs::remove_dir_all(&self.path);
        let _ = git_sync(&self.repo, &["worktree", "prune"]);
    }
}

async fn build_source(
    job: &UpdateJob,
    pull: bool,
    build_web: bool,
    install_dir: &Path,
) -> anyhow::Result<Staged> {
    let cfg = &job.config;
    let repo = Path::new(&cfg.source_repo);
    let git_env = [("GIT_TERMINAL_PROMPT", "0")];
    let short = Duration::from_secs(300);
    if pull {
        if !cfg.allow_pull {
            bail!("`pull` is disabled by [update] allow_pull");
        }
        if cfg.require_clean_tree_for_pull {
            let status = run_cmd(
                "git",
                &["status", "--porcelain"],
                Some(repo),
                &git_env,
                short,
            )
            .await?;
            if !status.trim().is_empty() {
                bail!("working tree is not clean; refusing to pull");
            }
        }
        run_cmd(
            "git",
            &["fetch", "--", &cfg.git_remote, &cfg.git_branch],
            Some(repo),
            &git_env,
            short,
        )
        .await?;
        let upstream = format!("{}/{}", cfg.git_remote, cfg.git_branch);
        run_cmd(
            "git",
            &["merge", "--ff-only", &upstream],
            Some(repo),
            &git_env,
            short,
        )
        .await?;
    }
    let sha = run_cmd("git", &["rev-parse", "HEAD"], Some(repo), &git_env, short)
        .await?
        .trim()
        .to_string();
    if sha.is_empty() || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("unexpected `git rev-parse HEAD` output");
    }
    if !pull
        && let Some(expected) = job.expected_head.as_deref()
        && !expected.eq_ignore_ascii_case(&sha)
    {
        bail!(
            "source checkout HEAD moved since approval (expected {}, found {}); refusing to build",
            short_sha(expected),
            short_sha(&sha)
        );
    }
    let update_dir = job.data_dir.join("update");
    let worktree =
        WorktreeGuard::create(repo, update_dir.join(format!("worktree-{}", job.id)), &sha)?;
    let wt = worktree.path.as_path();
    // Dedicated target dir: warm after the first build, never shared with the live checkout.
    let target_dir = update_dir.join("target");
    std::fs::create_dir_all(&target_dir)?;
    let target_str = target_dir.to_string_lossy().into_owned();

    let build_timeout =
        (cfg.build_timeout_secs > 0).then(|| Duration::from_secs(cfg.build_timeout_secs));
    let web = wt.join("web");
    if build_web && web.is_dir() {
        let bun = resolve_tool(cfg.bun_bin.as_deref(), "bun", ".bun/bin");
        run_build_cmd(
            &bun,
            &["install", "--frozen-lockfile"],
            Some(&web),
            &[],
            build_timeout,
        )
        .await?;
        run_build_cmd(&bun, &["run", "build"], Some(&web), &[], build_timeout).await?;
    }
    let cargo = resolve_tool(cfg.cargo_bin.as_deref(), "cargo", ".cargo/bin");
    run_build_cmd(
        &cargo,
        &[
            "build",
            "--release",
            "--locked",
            "-p",
            "mini_harness",
            "-p",
            "worker-lite",
        ],
        Some(wt),
        &[
            ("CARGO_TERM_COLOR", "never"),
            ("CARGO_TARGET_DIR", &target_str),
        ],
        build_timeout,
    )
    .await?;

    let release = target_dir.join("release");
    let mut files = Vec::new();
    for name in ["mini_harness", "worker-lite"] {
        let stage = stage_copy(&release.join(name), install_dir, name)?;
        files.push((stage, install_dir.join(name)));
    }
    Ok(Staged {
        files,
        expected_git_sha: Some(sha),
    })
}

/// Copies a built/downloaded binary to `<install_dir>/<name>.new` after an ELF check.
///
/// The stage file is created with `create_new` + `O_NOFOLLOW` so a planted symlink or file at the
/// `.new` path can neither be followed nor reused.
fn stage_copy(src: &Path, install_dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let mut input =
        std::fs::File::open(src).with_context(|| format!("missing artifact {}", src.display()))?;
    let mut head = [0u8; 64];
    let n = input.read(&mut head)?;
    verify_elf64_host(&head[..n]).with_context(|| format!("artifact {name}"))?;
    input.seek(SeekFrom::Start(0))?;
    let stage = install_dir.join(format!("{name}.new"));
    // Removing a symlink here removes the link itself, never its target.
    let _ = std::fs::remove_file(&stage);
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&stage)
        .with_context(|| format!("failed to create {}", stage.display()))?;
    std::io::copy(&mut input, &mut out).with_context(|| format!("failed to stage {name}"))?;
    out.sync_all()?;
    Ok(stage)
}

// ---------------------------------------------------------------- binary mode

async fn stage_binary(job: &UpdateJob, install_dir: &Path) -> anyhow::Result<Staged> {
    let UpdateMode::Binary {
        source,
        sha256,
        worker_lite_source,
        worker_lite_sha256,
    } = &job.mode
    else {
        bail!("not a binary update");
    };
    let staging = job
        .data_dir
        .join("update")
        .join(format!("staging-{}", job.id));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o700))?;
    let mut wanted = vec![("mini_harness", source.as_str(), sha256.as_str())];
    if let (Some(src), Some(sha)) = (worker_lite_source, worker_lite_sha256) {
        wanted.push(("worker-lite", src.as_str(), sha.as_str()));
    }
    let mut files = Vec::new();
    let mut outcome = Ok(());
    for (name, src, sha) in wanted {
        let step = async {
            let fetched = fetch_verified(src, sha, &job.config, &staging, name).await?;
            stage_copy(&fetched, install_dir, name)
        }
        .await;
        match step {
            Ok(stage) => files.push((stage, install_dir.join(name))),
            Err(err) => {
                outcome = Err(err);
                break;
            }
        }
    }
    let _ = std::fs::remove_dir_all(&staging);
    outcome?;
    Ok(Staged {
        files,
        expected_git_sha: None,
    })
}

/// Downloads or copies `source` into `staging/<name>` and proves SHA-256 and ELF validity.
/// The hash is computed on the private copy, never on the original (no TOCTOU window).
async fn fetch_verified(
    source: &str,
    expected_sha: &str,
    cfg: &UpdateConfig,
    staging: &Path,
    name: &str,
) -> anyhow::Result<PathBuf> {
    let kind = validate_binary_source(source, cfg)?;
    let dest = staging.join(name);
    let max = cfg.max_download_bytes;
    match kind {
        BinarySourceKind::Https(url) => {
            let bytes = download(&url, max).await?;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&dest)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        BinarySourceKind::Local(path) => {
            let mut src = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)?;
            let mut dst = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&dest)?;
            let copied = std::io::copy(&mut (&mut src).take(max + 1), &mut dst)?;
            if copied > max {
                bail!("update file is larger than max_download_bytes");
            }
            dst.sync_all()?;
        }
    }
    let actual = sha256_file(&dest)?;
    if !sha256_matches(expected_sha, &actual) {
        bail!("SHA-256 mismatch for {name} (got {actual})");
    }
    let mut head = [0u8; 64];
    let n = std::fs::File::open(&dest)?.read(&mut head)?;
    verify_elf64_host(&head[..n]).with_context(|| name.to_string())?;
    Ok(dest)
}

/// Bounded HTTPS GET; redirects are not followed.
async fn download(url: &str, max_bytes: u64) -> anyhow::Result<Vec<u8>> {
    let parsed = harness_core::httpc::Url::parse(url)?;
    if !parsed.https {
        bail!("update downloads require https");
    }
    let addrs = parsed.resolve().await?;
    let limit = usize::try_from(max_bytes)
        .unwrap_or(usize::MAX)
        .saturating_add(64 * 1024);
    let resp = harness_core::httpc::request_with_timeout(
        &parsed,
        &addrs,
        "GET",
        &[],
        &[],
        Duration::from_secs(600),
        limit,
    )
    .await?;
    if resp.status != 200 {
        bail!("download failed with HTTP {}", resp.status);
    }
    if resp.body.len() as u64 > max_bytes {
        bail!("download is larger than max_download_bytes");
    }
    Ok(resp.body)
}

// ---------------------------------------------------------------- restart + health

async fn restart_and_check(services: &[String]) -> anyhow::Result<()> {
    if services.is_empty() {
        return Ok(());
    }
    if services.iter().any(|s| !valid_unit(s)) {
        bail!("[update] services contains an invalid unit name");
    }
    let mut args = vec!["--user", "restart"];
    args.extend(services.iter().map(String::as_str));
    run_cmd("systemctl", &args, None, &[], Duration::from_secs(120)).await?;

    let deadline = Instant::now() + HEALTH_DEADLINE;
    let mut was_active = false;
    loop {
        if all_active(services).await {
            if was_active {
                return Ok(());
            }
            // Active once: confirm it stays up (catches crash loops).
            was_active = true;
            tokio::time::sleep(Duration::from_secs(3)).await;
            continue;
        }
        was_active = false;
        if Instant::now() >= deadline {
            bail!(
                "services did not become active within {}s",
                HEALTH_DEADLINE.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

fn valid_unit(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@' | b':'))
}

async fn all_active(services: &[String]) -> bool {
    for svc in services {
        let out = run_cmd(
            "systemctl",
            &["--user", "is-active", svc],
            None,
            &[],
            Duration::from_secs(10),
        )
        .await;
        if out.map(|s| s.trim() != "active").unwrap_or(true) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn run_build_cmd_supports_none_unlimited_and_positive_timeout() {
        // timeout = None (from build_timeout_secs = 0) runs without deadline.
        let out = run_build_cmd("sh", &["-c", "echo ok"], None, &[], None)
            .await
            .unwrap();
        assert_eq!(out.trim(), "ok");

        // Positive timeout enforces deadline.
        let err = run_build_cmd(
            "sh",
            &["-c", "sleep 5"],
            None,
            &[],
            Some(Duration::from_millis(50)),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");
    }

    #[test]
    fn resolve_tool_prefers_explicit_then_home_toolchain_then_path() {
        let dir = tempfile::tempdir().unwrap();
        let fake_home = dir.path().join("home");
        let home_bun_dir = fake_home.join(".bun").join("bin");
        let sys_bin_dir = dir.path().join("usr_bin");
        std::fs::create_dir_all(&home_bun_dir).unwrap();
        std::fs::create_dir_all(&sys_bin_dir).unwrap();

        let home_bun = home_bun_dir.join("bun");
        let sys_bun = sys_bin_dir.join("bun");
        for p in [&home_bun, &sys_bun] {
            std::fs::write(p, b"#!/bin/sh\n").unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        // 1. Explicit override wins over everything.
        assert_eq!(
            resolve_tool_with(
                Some("/opt/custom/bun"),
                "bun",
                ".bun/bin",
                Some(fake_home.as_os_str()),
                Some(sys_bin_dir.as_os_str()),
            ),
            "/opt/custom/bun"
        );

        // 2. Without explicit override, `~/.bun/bin/bun` beats `/usr/bin/bun` on PATH.
        assert_eq!(
            resolve_tool_with(
                None,
                "bun",
                ".bun/bin",
                Some(fake_home.as_os_str()),
                Some(sys_bin_dir.as_os_str()),
            ),
            home_bun.to_string_lossy()
        );

        // 3. When `~/.bun/bin/bun` is absent, PATH fallback is used.
        std::fs::remove_file(&home_bun).unwrap();
        assert_eq!(
            resolve_tool_with(
                None,
                "bun",
                ".bun/bin",
                Some(fake_home.as_os_str()),
                Some(sys_bin_dir.as_os_str()),
            ),
            sys_bun.to_string_lossy()
        );

        // 4. When neither exists, bare tool name is returned.
        std::fs::remove_file(&sys_bun).unwrap();
        assert_eq!(
            resolve_tool_with(
                None,
                "bun",
                ".bun/bin",
                Some(fake_home.as_os_str()),
                Some(sys_bin_dir.as_os_str()),
            ),
            "bun"
        );
    }
}
