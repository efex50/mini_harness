//! Rootless Podman executor.
//!
//! Podman runs on the host, outside bwrap, so isolation rests entirely on the fixed argument
//! list built here. Requests carry data only: no field can add a Podman flag.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use super::WorkspaceGuard;
use crate::fleet::proto::random_hex_secure;
use crate::fleet::redact::redact_secrets;
use crate::net_policy::{NetMode, PodmanLimits, PodmanPolicy};

const IMAGE_MAX_LEN: usize = 255;
const IMAGE_MAX_PATH_COMPONENTS: usize = 4;
const ARGV_MAX_ITEMS: usize = 64;
const ARGV_MAX_BYTES: usize = 32 * 1024;
const ENV_MAX_ITEMS: usize = 32;
const ENV_MAX_BYTES: usize = 32 * 1024;
/// Captured output ceiling, split between stdout and stderr.
const OUTPUT_MAX_BYTES: usize = 1024 * 1024;
const DEFAULT_TIMEOUT_SECS: u32 = 300;
const PODMAN_ADMIN_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const HOST_ENV: &[&str] = &["PATH", "HOME", "XDG_RUNTIME_DIR", "LANG"];
const MOUNT_DST: &str = "/workspace";
/// Host state and execution surfaces that are hidden from the container.
const MASKED_PATHS: &[&str] = &[".git", ".mini_harness"];

fn default_timeout() -> u32 {
    DEFAULT_TIMEOUT_SECS
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContainerRunRequest {
    pub image: String,
    pub argv: Vec<String>,
    /// Relative to `/workspace`.
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u32,
    /// Network is only attached when this is set *and* the net policy allows it.
    #[serde(default)]
    pub want_net: bool,
}

/// `[a-z0-9]+(?:[._-][a-z0-9]+)*`
fn is_image_component(part: &str) -> bool {
    !part.is_empty()
        && part.split(['.', '_', '-']).all(|run| {
            !run.is_empty()
                && run
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn is_image_tag(tag: &str) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    tag.len() <= 128
        && tag.bytes().next().is_some_and(word)
        && tag.bytes().all(|b| word(b) || matches!(b, b'.' | b'-'))
}

/// Accepts only fully qualified references to an allowed registry.
pub fn validate_image(image: &str, allowed_registries: &[String]) -> anyhow::Result<()> {
    if image.len() > IMAGE_MAX_LEN {
        bail!("image reference exceeds {IMAGE_MAX_LEN} characters");
    }
    if image.starts_with('-') {
        bail!("image reference cannot start with `-`");
    }
    let Some((registry, path)) = image.split_once('/') else {
        bail!("image must be fully qualified (registry/name); short names are refused");
    };
    if !allowed_registries.iter().any(|r| r == registry) {
        bail!("image registry is not in the allowlist");
    }
    let (named, digest) = match path.split_once('@') {
        Some((named, digest)) => (named, Some(digest)),
        None => (path, None),
    };
    if let Some(digest) = digest {
        let valid = digest.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        });
        if !valid {
            bail!("image digest must be sha256:<64 lowercase hex>");
        }
    }
    let (repository, tag) = match named.split_once(':') {
        Some((repository, tag)) => (repository, Some(tag)),
        None => (named, None),
    };
    if tag.is_some_and(|t| !is_image_tag(t)) {
        bail!("invalid image tag");
    }
    let parts: Vec<&str> = repository.split('/').collect();
    if parts.len() > IMAGE_MAX_PATH_COMPONENTS || !parts.iter().all(|p| is_image_component(p)) {
        bail!("invalid image repository name");
    }
    Ok(())
}

fn is_env_key(key: &str) -> bool {
    key.len() <= 64
        && key.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
        && key
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn is_forbidden_env_key(key: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "LD_",
        "PATH",
        "CONTAINER_",
        "DOCKER_",
        "ANTHROPIC_",
        "CLAUDE_",
        "GEMINI_",
        "GOOGLE_",
        "TG_",
        "MHT_",
    ];
    key == "HOME" || key.contains("PROXY") || PREFIXES.iter().any(|p| key.starts_with(p))
}

fn has_line_breaks_or_nul(value: &str) -> bool {
    value.contains(['\0', '\n', '\r'])
}

pub fn validate_container_env(env: &BTreeMap<String, String>) -> anyhow::Result<()> {
    if env.len() > ENV_MAX_ITEMS {
        bail!("too many environment variables (max {ENV_MAX_ITEMS})");
    }
    let mut total = 0usize;
    for (key, value) in env {
        if !is_env_key(key) {
            bail!("invalid environment variable name");
        }
        if is_forbidden_env_key(key) {
            bail!("environment variable `{key}` is not allowed");
        }
        // The value is never echoed: it may be a secret.
        if has_line_breaks_or_nul(value) {
            bail!("environment variable `{key}` contains NUL or a newline");
        }
        total = total.saturating_add(key.len() + value.len());
    }
    if total > ENV_MAX_BYTES {
        bail!("environment is too large (max {ENV_MAX_BYTES} bytes)");
    }
    Ok(())
}

fn validate_argv(argv: &[String]) -> anyhow::Result<()> {
    if argv.is_empty() || argv.len() > ARGV_MAX_ITEMS {
        bail!("argv must have 1..={ARGV_MAX_ITEMS} items");
    }
    if argv.iter().map(String::len).sum::<usize>() > ARGV_MAX_BYTES {
        bail!("argv is too large (max {ARGV_MAX_BYTES} bytes)");
    }
    if argv.iter().any(|a| has_line_breaks_or_nul(a)) {
        bail!("argv items cannot contain NUL or newlines");
    }
    Ok(())
}

fn container_workdir(workdir: Option<&str>) -> anyhow::Result<String> {
    let mut out = String::from(MOUNT_DST);
    let Some(raw) = workdir else {
        return Ok(out);
    };
    if has_line_breaks_or_nul(raw) {
        bail!("workdir cannot contain NUL or newlines");
    }
    for component in Path::new(raw).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                out.push('/');
                out.push_str(part.to_str().context("workdir is not UTF-8")?);
            }
            _ => bail!("workdir must be relative to the workspace and cannot contain `..`"),
        }
    }
    Ok(out)
}

/// A path that is safe to splice into a comma separated `--mount` value.
pub(super) fn mount_str(path: &Path) -> anyhow::Result<&str> {
    let text = path.to_str().context("mount path is not UTF-8")?;
    if text.contains([',', ':', '=', '\n', '\r', '\0']) {
        bail!("mount path contains a character that would corrupt --mount parsing");
    }
    Ok(text)
}

/// Rejects mount sources that would expose the host. `ws` must be canonical.
fn check_mount_source(ws: &Path, home: Option<&Path>, denied: &[PathBuf]) -> anyhow::Result<()> {
    mount_str(ws)?;
    if ws.parent().is_none() {
        bail!("refusing to mount the filesystem root");
    }
    if home.is_some_and(|home| home.starts_with(ws)) {
        bail!("refusing to mount $HOME or an ancestor of it");
    }
    if ["/run", "/var/run", "/proc", "/sys", "/dev", "/etc"]
        .iter()
        .any(|dir| ws.starts_with(dir))
    {
        bail!("refusing to mount a host system directory");
    }
    if ws.extension().is_some_and(|ext| ext == "sock") {
        bail!("refusing to mount a socket path");
    }
    if denied
        .iter()
        .any(|deny| ws.starts_with(deny) || deny.starts_with(ws))
    {
        bail!("workspace overlaps the data or a credential directory");
    }
    Ok(())
}

/// Canonical workspace path that may be bind mounted into a container.
pub fn validate_mount_workspace(guard: &WorkspaceGuard) -> anyhow::Result<PathBuf> {
    let ws = std::fs::canonicalize(guard.root()).context("failed to canonicalize workspace")?;
    if ws != guard.root() {
        bail!("workspace root changed since it was opened");
    }
    let home = super::home_dir().map(|h| std::fs::canonicalize(&h).unwrap_or(h));
    let mut denied = super::credential_paths();
    // `<data>` is the parent of the accounts directory when it is the standard layout.
    if let Some(data) = crate::paths::accounts_dir()
        .as_deref()
        .and_then(Path::parent)
        .filter(|p| p.file_name().is_some_and(|n| n == "mini_harness"))
    {
        denied.push(std::fs::canonicalize(data).unwrap_or_else(|_| data.to_path_buf()));
        denied.push(data.to_path_buf());
    }
    check_mount_source(&ws, home.as_deref(), &denied)?;
    Ok(ws)
}

fn bind_mount(src: &Path, dst: &str, access: &str) -> anyhow::Result<String> {
    Ok(format!(
        "type=bind,src={},dst={dst},{access},nosuid,nodev",
        mount_str(src)?
    ))
}

/// Masks `.git` and `.mini_harness` inside the writable mount. No path below the workspace is
/// ever used as a bind source, so a concurrent rename or symlink swap cannot redirect a mount.
/// The mount points also keep the container from renaming or replacing these entries.
fn protected_mount_args(ws: &Path) -> anyhow::Result<Vec<String>> {
    let mut args = Vec::new();
    for rel in MASKED_PATHS {
        let dst = format!("{MOUNT_DST}/{rel}");
        let is_file = match std::fs::symlink_metadata(ws.join(rel)) {
            Ok(meta) if meta.is_dir() => false,
            // A worktree `.git` pointer: rewriting it would redirect host git to attacker hooks.
            Ok(meta) if meta.is_file() => true,
            Ok(_) => bail!("refusing to run: protected path `{rel}` is a symlink or special file"),
            // Covered as well, so it cannot be created.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => {
                return Err(err).with_context(|| format!("failed to inspect protected `{rel}`"));
            }
        };
        if is_file {
            args.push("--mount".to_string());
            args.push(format!("type=bind,src=/dev/null,dst={dst},ro"));
        } else {
            args.push("--tmpfs".to_string());
            args.push(format!("{dst}:ro,size=64k,mode=0555"));
        }
    }
    Ok(args)
}

#[cfg(unix)]
fn current_ids() -> (u32, u32) {
    // SAFETY: geteuid and getegid are always safe to call.
    unsafe { (libc::geteuid(), libc::getegid()) }
}

#[cfg(not(unix))]
fn current_ids() -> (u32, u32) {
    (0, 0)
}

fn is_label_value(value: &str) -> bool {
    value.len() <= 64
        && value
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Arguments for `podman`, starting with `run`. `ws` must come from
/// [`validate_mount_workspace`]. Everything after the image is passed to the container.
pub fn build_podman_argv(
    req: &ContainerRunRequest,
    ws: &Path,
    net_mode: NetMode,
    limits: &PodmanLimits,
    project_id: &str,
    container_name: &str,
) -> anyhow::Result<Vec<String>> {
    let limits = limits.clamped();
    validate_image(&req.image, &limits.allowed_registries)?;
    validate_argv(&req.argv)?;
    validate_container_env(&req.env)?;
    if !is_label_value(project_id) || !is_label_value(container_name) {
        bail!("project id and container name must match [A-Za-z0-9][A-Za-z0-9._-]{{0,63}}");
    }
    let workdir = container_workdir(req.workdir.as_deref())?;
    let (uid, gid) = current_ids();
    let network = match net_mode {
        NetMode::UserNet if req.want_net => "--network=pasta:--no-map-gw",
        _ => "--network=none",
    };
    // Pulling uses the host network, so it is only allowed when the session has network access.
    let pull = match net_mode {
        NetMode::None => "--pull=never",
        NetMode::UserNet => "--pull=missing",
    };

    let mut args: Vec<String> = [
        "run",
        "--rm",
        "--init",
        "--name",
        container_name,
        "--label",
        "mini_harness.managed=1",
        "--label",
    ]
    .map(String::from)
    .to_vec();
    args.push(format!("mini_harness.project={project_id}"));
    args.extend(
        [
            pull,
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--userns=keep-id",
            "--read-only",
            "--tmpfs",
            "/tmp:rw,nosuid,nodev,size=512m",
            "--ulimit",
            "nofile=4096:4096",
            "--ipc=private",
            "--uts=private",
            "--cgroupns=private",
            "--no-hosts",
            "--http-proxy=false",
            network,
        ]
        .map(String::from),
    );
    args.push(format!("--user={uid}:{gid}"));
    args.push(format!("--pids-limit={}", limits.max_pids));
    args.push(format!("--memory={}m", limits.max_memory_mb));
    args.push(format!("--memory-swap={}m", limits.max_memory_mb));
    args.push(format!("--cpus={}", limits.max_cpus));
    args.push("--mount".to_string());
    args.push(bind_mount(ws, MOUNT_DST, "rw")?);
    args.extend(protected_mount_args(ws)?);
    args.push("--workdir".to_string());
    args.push(workdir);
    for (key, value) in &req.env {
        args.push("--env".to_string());
        args.push(format!("{key}={value}"));
    }
    args.push(req.image.clone());
    args.extend(req.argv.iter().cloned());
    Ok(args)
}

/// `podman` with a minimal environment, so `CONTAINER_HOST`, proxies and the like never apply.
pub(super) fn podman_command(args: &[&str]) -> Command {
    let mut cmd = Command::new("podman");
    cmd.env_clear()
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    for key in HOST_ENV {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd
}

/// Expects `<rootless> <cgroups version>`. Rootless resource limits need cgroup v2.
fn check_podman_info(stdout: &str) -> anyhow::Result<()> {
    let mut fields = stdout.split_whitespace();
    if fields.next() != Some("true") {
        bail!("rootless podman is not available");
    }
    if fields.next() != Some("v2") || fields.next().is_some() {
        bail!("rootless podman requires cgroup v2 to enforce resource limits");
    }
    Ok(())
}

pub(super) async fn ensure_rootless() -> anyhow::Result<()> {
    if current_ids().0 == 0 {
        bail!("container runs require a non-root user");
    }
    let output = tokio::time::timeout(
        PODMAN_ADMIN_TIMEOUT,
        podman_command(&[
            "info",
            "--format",
            "{{.Host.Security.Rootless}} {{.Host.CgroupsVersion}}",
        ])
        .output(),
    )
    .await
    .context("`podman info` timed out")?
    .context("failed to run `podman info`")?;
    if !output.status.success() {
        bail!("rootless podman is not available");
    }
    check_podman_info(&String::from_utf8_lossy(&output.stdout))
}

async fn remove_container(name: &str) {
    for args in [["kill", name].as_slice(), ["rm", "-f", name].as_slice()] {
        let mut cmd = podman_command(args);
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        let _ = tokio::time::timeout(PODMAN_ADMIN_TIMEOUT, cmd.status()).await;
    }
}

/// Removes the container if the run future is dropped: killing the client does not stop it.
pub(super) struct CleanupOnDrop(pub(super) Option<String>);

impl Drop for CleanupOnDrop {
    fn drop(&mut self) {
        let Some(name) = self.0.take() else {
            return;
        };
        let mut cmd = std::process::Command::new("podman");
        cmd.env_clear()
            .args(["rm", "-f", &name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for key in HOST_ENV {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        std::thread::spawn(move || {
            let _ = cmd.status();
        });
    }
}

/// Reads to EOF so the child never blocks, keeping at most `cap` bytes.
async fn read_capped<R: AsyncRead + Unpin>(reader: Option<R>, cap: usize) -> (Vec<u8>, bool) {
    let (mut kept, mut truncated) = (Vec::new(), false);
    let Some(mut reader) = reader else {
        return (kept, truncated);
    };
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let take = n.min(cap - kept.len());
                kept.extend_from_slice(&buf[..take]);
                truncated |= take < n;
            }
        }
    }
    (kept, truncated)
}

/// Resolves the effective container timeout, capping networked runs to the remaining `NetGrant`
/// TTL so a container can never outlive its network grant.
pub(crate) fn effective_container_timeout(
    req_timeout_secs: u32,
    max_timeout_secs: u32,
    net_ttl: Option<Duration>,
) -> Option<Duration> {
    let base = crate::net_policy::resolve_podman_timeout_secs(req_timeout_secs, max_timeout_secs)
        .map(|s| Duration::from_secs(u64::from(s)));
    match net_ttl {
        Some(left) => Some(base.map_or(left, |t| t.min(left))),
        None => base,
    }
}

/// Runs one container. The caller is responsible for the human approval that `PodmanPolicy::Ask`
/// requires and for passing the session's `net_mode`.
pub async fn run_container(
    guard: &WorkspaceGuard,
    req: ContainerRunRequest,
    net_mode: NetMode,
    limits: &PodmanLimits,
    project_id: &str,
) -> anyhow::Result<String> {
    if guard.scope().podman_policy() == PodmanPolicy::Off {
        bail!("denied: containers are disabled by project policy");
    }
    let limits = limits.clamped();
    let ws = validate_mount_workspace(guard)?;
    let name = format!("mh-{}", random_hex_secure(16)?);
    // Validates the whole request before podman is touched.
    let args = build_podman_argv(&req, &ws, net_mode, &limits, project_id, &name)?;
    ensure_rootless().await?;

    let networked = req.want_net && net_mode == NetMode::UserNet;
    let net_ttl = if networked {
        guard.scope().current_net().1
    } else {
        None
    };
    let timeout = effective_container_timeout(req.timeout_secs, limits.max_timeout_secs, net_ttl);

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let started = Instant::now();
    let mut cleanup = CleanupOnDrop(Some(name.clone()));
    let mut child = podman_command(&arg_refs)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn podman")?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let run = async {
        tokio::join!(
            child.wait(),
            read_capped(stdout, OUTPUT_MAX_BYTES / 2),
            read_capped(stderr, OUTPUT_MAX_BYTES / 2),
        )
    };
    let (status, out, err) = match timeout {
        Some(timeout) => match tokio::time::timeout(timeout, run).await {
            Ok(res) => res,
            Err(_) => {
                remove_container(&name).await;
                let _ = child.kill().await;
                cleanup.0 = None;
                bail!("container timed out after {} ms", timeout.as_millis());
            }
        },
        None => run.await,
    };
    cleanup.0 = None;
    let status = status.context("failed waiting for podman")?;

    let exit = status
        .code()
        .map_or_else(|| "signal".to_string(), |code| format!("code {code}"));
    let net = if networked { "user" } else { "off" };
    let mut report = format!(
        "exit: {exit} | duration: {} ms | container (net={net})",
        started.elapsed().as_millis()
    );
    for (label, (bytes, truncated)) in [("stdout", out), ("stderr", err)] {
        if bytes.is_empty() {
            continue;
        }
        report.push_str(&format!("\n--- {label} ---\n"));
        report.push_str(String::from_utf8_lossy(&bytes).trim_end_matches('\n'));
        if truncated {
            report.push_str("\n[note: output truncated]");
        }
    }
    Ok(redact_secrets(&report))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(image: &str, argv: &[&str]) -> ContainerRunRequest {
        ContainerRunRequest {
            image: image.into(),
            argv: argv.iter().map(|a| a.to_string()).collect(),
            workdir: None,
            env: BTreeMap::new(),
            timeout_secs: 60,
            want_net: false,
        }
    }

    const IMAGE: &str = "docker.io/library/python:3.12-slim";

    fn workspace() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        (dir, ws)
    }

    fn build(req: &ContainerRunRequest, ws: &Path, net: NetMode) -> anyhow::Result<Vec<String>> {
        build_podman_argv(req, ws, net, &PodmanLimits::default(), "proj", "mh-test")
    }

    #[test]
    fn hostile_image_references_are_rejected() {
        let registries = PodmanLimits::default().allowed_registries;
        let long = format!("docker.io/library/{}", "a".repeat(256));
        for image in [
            "--privileged",
            "-v/:/h",
            "alpine",
            "library/alpine",
            "docker.io/library/alpine --net=host",
            "docker.io/x;rm",
            "docker.io/x\n",
            "docker.io/$(id)",
            "evil.com/x",
            "Docker.io/X",
            "docker.io/X",
            "docker.io/",
            "docker.io/../x",
            "docker.io/x:",
            "docker.io/x@sha256:abc",
            long.as_str(),
        ] {
            assert!(validate_image(image, &registries).is_err(), "{image:?}");
        }
    }

    #[test]
    fn fully_qualified_images_are_accepted() {
        let registries = PodmanLimits::default().allowed_registries;
        let digest = format!("ghcr.io/o/i@sha256:{}", "a".repeat(64));
        for image in [IMAGE, digest.as_str(), "quay.io/a/b/c:v1.0_x"] {
            validate_image(image, &registries).unwrap();
        }
        assert!(validate_image(IMAGE, &[]).is_err());
    }

    #[test]
    fn hostile_argv_stays_after_the_image() {
        let (_dir, ws) = workspace();
        let argv = ["--privileged", "-v", "/:/h"];
        let args = build(&request(IMAGE, &argv), &ws, NetMode::None).unwrap();
        let image = args.iter().position(|a| a == IMAGE).unwrap();
        assert_eq!(args[image + 1..], argv);
    }

    #[test]
    fn built_flags_are_fixed_and_free_of_dangerous_tokens() {
        let (_dir, ws) = workspace();
        let mut req = request(IMAGE, &["true"]);
        let args = build(&req, &ws, NetMode::UserNet).unwrap();
        assert!(
            args.contains(&"--network=none".to_string()),
            "net not requested"
        );
        for flag in [
            "--rm",
            "--init",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--userns=keep-id",
            "--read-only",
            "--pids-limit=512",
            "--memory=2048m",
            "--memory-swap=2048m",
            "--cpus=2",
            "--ipc=private",
            "--uts=private",
            "--cgroupns=private",
            "--no-hosts",
            "--http-proxy=false",
            "--pull=missing",
        ] {
            assert!(args.iter().any(|a| a == flag), "missing {flag}");
        }
        let flags = &args[..args.iter().position(|a| a == IMAGE).unwrap()];
        for token in [
            "--privileged",
            "-v",
            "--volume",
            "--network=host",
            "--net=host",
            "--pid=host",
            "--device",
            "--cap-add",
        ] {
            assert!(!flags.iter().any(|a| a == token), "{token}");
        }
        for needle in [
            "docker.sock",
            "podman.sock",
            "src=/run",
            "src=/home",
            "accounts",
        ] {
            assert!(!flags.iter().any(|a| a.contains(needle)), "{needle}");
        }

        req.want_net = true;
        let args = build(&req, &ws, NetMode::UserNet).unwrap();
        assert!(args.contains(&"--network=pasta:--no-map-gw".to_string()));
        let args = build(&req, &ws, NetMode::None).unwrap();
        assert!(args.contains(&"--network=none".to_string()));
    }

    fn flag_values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        args.windows(2)
            .filter(|pair| pair[0] == flag)
            .map(|pair| pair[1].as_str())
            .collect()
    }

    /// Every bind source is the workspace itself or `/dev/null`, never a path below it.
    fn assert_bind_sources(args: &[String], ws: &Path) {
        let ws = ws.to_str().unwrap();
        for mount in flag_values(args, "--mount") {
            let sources: Vec<&str> = mount
                .split(',')
                .filter_map(|field| field.strip_prefix("src="))
                .collect();
            assert_eq!(sources.len(), 1, "{mount}");
            assert!(sources[0] == ws || sources[0] == "/dev/null", "{mount}");
        }
        assert!(!args.iter().any(|a| a.starts_with("--mount=") || a == "-v"));
    }

    fn tmpfs_mask(rel: &str) -> String {
        format!("/workspace/{rel}:ro,size=64k,mode=0555")
    }

    #[test]
    fn git_and_harness_state_are_masked_with_tmpfs() {
        for existing in [false, true] {
            let (_dir, ws) = workspace();
            if existing {
                std::fs::create_dir_all(ws.join(".mini_harness/skills")).unwrap();
                std::fs::create_dir_all(ws.join(".mini_harness/manager/skills")).unwrap();
                std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
                std::fs::write(ws.join(".git/config"), "").unwrap();
            }
            let args = build(&request(IMAGE, &["true"]), &ws, NetMode::None).unwrap();
            assert_bind_sources(&args, &ws);
            assert_eq!(
                flag_values(&args, "--mount"),
                [bind_mount(&ws, MOUNT_DST, "rw").unwrap()]
            );
            let tmpfs = flag_values(&args, "--tmpfs");
            for rel in MASKED_PATHS {
                assert!(tmpfs.contains(&tmpfs_mask(rel).as_str()), "{rel}: {args:?}");
            }
        }
    }

    #[test]
    fn protected_files_are_masked_with_dev_null() {
        let (_dir, ws) = workspace();
        for rel in MASKED_PATHS {
            std::fs::write(ws.join(rel), "gitdir: /elsewhere").unwrap();
        }
        let args = build(&request(IMAGE, &["true"]), &ws, NetMode::None).unwrap();
        assert_bind_sources(&args, &ws);
        let mounts = flag_values(&args, "--mount");
        for rel in MASKED_PATHS {
            let expected = format!("type=bind,src=/dev/null,dst=/workspace/{rel},ro");
            assert!(mounts.contains(&expected.as_str()), "{rel}: {args:?}");
            assert!(!args.contains(&tmpfs_mask(rel)), "{rel}: {args:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_protected_paths_are_rejected() {
        for rel in MASKED_PATHS {
            // Both a live and a dangling link.
            for create_target in [true, false] {
                let (_dir, ws) = workspace();
                if create_target {
                    std::fs::create_dir(ws.join("target")).unwrap();
                }
                std::os::unix::fs::symlink(ws.join("target"), ws.join(rel)).unwrap();
                let err = build(&request(IMAGE, &["true"]), &ws, NetMode::None)
                    .unwrap_err()
                    .to_string();
                assert!(err.contains(rel), "{err}");
            }
        }
    }

    #[test]
    fn images_are_only_pulled_with_network_access() {
        let (_dir, ws) = workspace();
        for want_net in [false, true] {
            let mut req = request(IMAGE, &["true"]);
            req.want_net = want_net;
            for (net, expected, refused) in [
                (NetMode::None, "--pull=never", "--pull=missing"),
                (NetMode::UserNet, "--pull=missing", "--pull=never"),
            ] {
                let args = build(&req, &ws, net).unwrap();
                assert!(args.iter().any(|a| a == expected), "{args:?}");
                assert!(!args.iter().any(|a| a == refused), "{args:?}");
            }
        }
    }

    #[test]
    fn podman_info_requires_rootless_and_cgroup_v2() {
        check_podman_info("true v2\n").unwrap();
        for bad in ["", "true", "false v2", "true v1", "v2 true", "true v2 x"] {
            assert!(check_podman_info(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn workdir_cannot_escape_the_workspace() {
        assert_eq!(container_workdir(None).unwrap(), "/workspace");
        assert_eq!(container_workdir(Some("./a/b")).unwrap(), "/workspace/a/b");
        for bad in ["..", "a/../..", "/etc", "a\nb"] {
            assert!(container_workdir(Some(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn unsafe_mount_sources_are_rejected() {
        let (_dir, base) = workspace();
        let home = base.join("home");
        let data = home.join("data");
        let denied = vec![data.clone()];
        let check = |p: &Path| check_mount_source(p, Some(&home), &denied);
        check(&base.join("ws")).unwrap();
        check(&home.join("projects/ws")).unwrap();
        for bad in [
            base.join("a,b"),
            base.join("a:b"),
            base.join("a=b"),
            base.join("a\nb"),
            base.join("x.sock"),
            PathBuf::from("/"),
            PathBuf::from("/run/user/1000"),
            PathBuf::from("/var/run"),
            home.clone(),
            base.clone(),
            data.clone(),
            data.join("sub"),
        ] {
            assert!(check(&bad).is_err(), "{bad:?}");
        }
        #[cfg(unix)]
        {
            std::fs::create_dir_all(&home).unwrap();
            std::os::unix::fs::symlink(&home, base.join("link")).unwrap();
            let guard = WorkspaceGuard::new(base.join("link"), false).unwrap();
            assert!(check(guard.root()).is_err(), "symlink to $HOME");
        }
    }

    #[test]
    fn dangerous_environment_is_rejected() {
        let env = |k: &str, v: &str| BTreeMap::from([(k.to_string(), v.to_string())]);
        validate_container_env(&env("MY_VAR_1", "x y")).unwrap();
        for key in [
            "LD_PRELOAD",
            "PATH",
            "PATHEXT",
            "HTTP_PROXY",
            "NO_PROXY",
            "http_proxy",
            "HOME",
            "CONTAINER_HOST",
            "DOCKER_HOST",
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "GEMINI_API_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "TG_BOT_TOKEN",
            "MHT_TOKEN",
            "1A",
            "A=B",
            "",
        ] {
            assert!(validate_container_env(&env(key, "v")).is_err(), "{key}");
        }
        for value in ["a\nb", "a\0b", "a\rb"] {
            assert!(validate_container_env(&env("OK", value)).is_err());
        }
        let many: BTreeMap<String, String> =
            (0..33).map(|i| (format!("V{i}"), String::new())).collect();
        assert!(validate_container_env(&many).is_err());
    }

    #[test]
    fn request_refuses_unknown_fields() {
        let ok: ContainerRunRequest =
            serde_json::from_str(r#"{"image":"x","argv":["a"]}"#).unwrap();
        assert_eq!(ok.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert!(!ok.want_net);
        assert!(
            serde_json::from_str::<ContainerRunRequest>(
                r#"{"image":"x","argv":["a"],"privileged":true}"#
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn run_is_denied_while_podman_policy_is_off() {
        let (_dir, ws) = workspace();
        let guard = WorkspaceGuard::new(ws, false).unwrap();
        let err = run_container(
            &guard,
            request(IMAGE, &["true"]),
            NetMode::None,
            &PodmanLimits::default(),
            "proj",
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("disabled by project policy"), "{err}");
    }

    #[test]
    fn effective_container_timeout_respects_zero_cap_and_net_ttl() {
        let secs = Duration::from_secs;
        assert_eq!(effective_container_timeout(0, 0, None), None);
        assert_eq!(effective_container_timeout(0, 600, None), Some(secs(600)));
        assert_eq!(effective_container_timeout(120, 0, None), Some(secs(120)));
        assert_eq!(effective_container_timeout(900, 600, None), Some(secs(600)));
        assert_eq!(effective_container_timeout(120, 600, None), Some(secs(120)));
        assert_eq!(
            effective_container_timeout(0, 0, Some(secs(45))),
            Some(secs(45))
        );
        assert_eq!(
            effective_container_timeout(0, 600, Some(secs(45))),
            Some(secs(45))
        );
        assert_eq!(
            effective_container_timeout(0, 30, Some(secs(45))),
            Some(secs(30))
        );
        assert_eq!(
            effective_container_timeout(120, 0, Some(secs(45))),
            Some(secs(45))
        );
        assert_eq!(
            effective_container_timeout(30, 0, Some(secs(45))),
            Some(secs(30))
        );
    }

    #[test]
    fn request_accepts_zero_timeout() {
        let req: ContainerRunRequest =
            serde_json::from_str(r#"{"image":"x","argv":["a"],"timeout_secs":0}"#).unwrap();
        assert_eq!(req.timeout_secs, 0);
    }
}
