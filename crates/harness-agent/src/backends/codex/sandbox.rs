//! Mandatory bubblewrap confinement for every Codex ACP launch (bug 007).
//!
//! The planner ([`build_codex_plan`]) is pure: it turns validated [`CodexSandboxInputs`] into a
//! `bwrap` launch plan that starts from an empty filesystem root. Host probing (bwrap capability,
//! canonical paths, adapter/runtime discovery) lives in [`confine_codex`] and fails closed.

// Wired into the ACP launch path separately; keep the module warning-free until then.
#![allow(dead_code)]

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail};
use harness_core::permission::PermissionMode;
use harness_core::tools::WorkspaceGuard;

use crate::accounts::{LaunchPlan, NAMED_ENV_REMOVE};

/// Optional system paths mounted read-only when present on the host.
const OPTIONAL_SYSTEM_PATHS: &[&str] = &[
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/etc/ssl",
    // Fedora/RHEL: /etc/ssl/certs and cert.pem are symlinks into /etc/pki.
    "/etc/pki/ca-trust",
    "/etc/pki/tls",
    "/etc/crypto-policies",
    "/etc/ca-certificates",
    // systemd-resolved: /etc/resolv.conf -> /run/systemd/resolve/stub-resolv.conf.
    "/run/systemd/resolve",
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/alternatives",
    "/etc/nsswitch.conf",
    "/etc/ld.so.cache",
];

/// HOME-relative directories protected from ordinary runtime mounts.
const SENSITIVE_HOME_DIRS: &[&str] = &[".ssh", ".config", ".cargo", ".rustup", ".gnupg", ".codex"];

const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// Locale variables forwarded from the host environment.
const LOCALE_VARS: &[&str] = &["LANG", "LC_ALL", "LC_CTYPE", "LC_MESSAGES"];

/// Everything the planner needs. All paths are absolute and already validated by the caller.
#[derive(Debug, Clone)]
pub(super) struct CodexSandboxInputs {
    /// Canonical host HOME (`U`).
    pub home: PathBuf,
    /// Canonical workspace root (`W`).
    pub workspace: PathBuf,
    /// Accounts root (`R`); never mounted, used for overlap checks.
    pub accounts_root: PathBuf,
    /// Selected Codex configuration directory (`C`).
    pub codex_home: PathBuf,
    /// Workspace is bound read-write (AutoAll only).
    pub writable: bool,
    /// Absolute path of the host bubblewrap executable.
    pub bwrap: PathBuf,
    /// Absolute adapter program path executed inside the sandbox.
    pub adapter: PathBuf,
    /// Validated read-only runtime mounts `(source, destination)`.
    pub runtime_mounts: Vec<(PathBuf, PathBuf)>,
    /// Executable aliases recreated inside the sandbox `(link target, link path)`.
    pub runtime_symlinks: Vec<(PathBuf, PathBuf)>,
    /// Optional system paths that exist on the host (mounted with `--ro-bind-try`).
    pub system_paths: Vec<PathBuf>,
    /// Exact path advertised for the MCP proxy (`current_exe`), bound read-only.
    pub mcp_proxy_exe: PathBuf,
    /// Workspace bind plus protections from `confined_workspace_args`.
    pub workspace_args: Vec<OsString>,
    /// Trusted `PATH` value for the adapter.
    pub path_env: String,
    /// Locale variables to forward.
    pub locale_env: Vec<(String, String)>,
}

fn os(s: &str) -> OsString {
    OsString::from(s)
}

fn push3(args: &mut Vec<OsString>, flag: &str, a: &Path, b: &Path) {
    args.push(os(flag));
    args.push(a.as_os_str().to_owned());
    args.push(b.as_os_str().to_owned());
}

fn push2(args: &mut Vec<OsString>, flag: &str, a: &Path) {
    args.push(os(flag));
    args.push(a.as_os_str().to_owned());
}

fn path_utf8(path: &Path, label: &str) -> anyhow::Result<String> {
    if !path.is_absolute() {
        bail!("codex confinement: {label} path must be absolute");
    }
    path.to_str()
        .map(str::to_string)
        .with_context(|| format!("codex confinement: {label} path is not valid UTF-8"))
}

fn valid_account_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !name.starts_with('.')
}

/// True when mounting `path` would expose (equal to / ancestor of) or sit inside a forbidden tree.
fn exposes_forbidden(path: &Path, inputs: &CodexSandboxInputs) -> bool {
    let u = &inputs.home;
    let ancestors_forbidden = [
        PathBuf::from("/"),
        PathBuf::from("/home"),
        PathBuf::from("/tmp"),
        PathBuf::from("/run"),
        PathBuf::from("/root"),
        u.clone(),
        u.join(".local"),
        u.join(".local/share"),
        inputs.accounts_root.clone(),
    ];
    if ancestors_forbidden.iter().any(|bad| bad.starts_with(path)) {
        return true;
    }
    SENSITIVE_HOME_DIRS
        .iter()
        .any(|dir| path.starts_with(u.join(dir)))
        || path.starts_with(&inputs.accounts_root)
}

fn validate_inputs(inputs: &CodexSandboxInputs) -> anyhow::Result<()> {
    path_utf8(&inputs.home, "HOME")?;
    path_utf8(&inputs.workspace, "workspace")?;
    path_utf8(&inputs.accounts_root, "accounts root")?;
    path_utf8(&inputs.codex_home, "codex home")?;
    path_utf8(&inputs.adapter, "adapter")?;
    path_utf8(&inputs.mcp_proxy_exe, "mcp proxy")?;
    if inputs.home == Path::new("/") {
        bail!("codex confinement: HOME must not be the filesystem root");
    }
    if inputs.home.starts_with(&inputs.workspace) {
        bail!("codex confinement: workspace must not cover HOME");
    }
    for protected in [&inputs.accounts_root, &inputs.codex_home] {
        if inputs.workspace.starts_with(protected) || protected.starts_with(&inputs.workspace) {
            bail!("codex confinement: workspace overlaps a protected location");
        }
    }
    if inputs.codex_home == inputs.home || inputs.codex_home == inputs.accounts_root {
        bail!("codex confinement: codex home must be a dedicated directory");
    }
    if !inputs.codex_home.starts_with(&inputs.home)
        && !inputs.codex_home.starts_with(&inputs.accounts_root)
    {
        bail!("codex confinement: codex home is outside HOME and the accounts root");
    }
    for (src, dest) in &inputs.runtime_mounts {
        path_utf8(src, "runtime mount source")?;
        path_utf8(dest, "runtime mount destination")?;
        // Host discovery only supplies standalone release directories for this exception.
        let package_mount = src == dest
            && !inputs.accounts_root.starts_with(src)
            && !inputs.codex_home.starts_with(src)
            && !src.starts_with(&inputs.codex_home)
            && codex_package_subpath(src, &inputs.home, &inputs.accounts_root)
                .is_some_and(|p| !p.as_os_str().is_empty());
        if !package_mount && (exposes_forbidden(src, inputs) || exposes_forbidden(dest, inputs)) {
            bail!("codex confinement: runtime mount would expose a forbidden directory");
        }
    }
    for (target, link) in &inputs.runtime_symlinks {
        path_utf8(link, "runtime symlink")?;
        if target.as_os_str().is_empty() {
            bail!("codex confinement: empty runtime symlink target");
        }
        if exposes_forbidden(link, inputs) {
            bail!("codex confinement: runtime symlink lies in a forbidden directory");
        }
    }
    for sys in &inputs.system_paths {
        path_utf8(sys, "system")?;
        if !OPTIONAL_SYSTEM_PATHS.iter().any(|p| Path::new(p) == sys) {
            bail!("codex confinement: unexpected system path mount");
        }
    }
    if exposes_forbidden(&inputs.mcp_proxy_exe, inputs) {
        bail!("codex confinement: mcp proxy path overlaps a forbidden directory");
    }

    // Workspace argv must bind W with exactly the access level matching `writable`.
    let (want, wrong) = if inputs.writable {
        ("--bind", "--ro-bind")
    } else {
        ("--ro-bind", "--bind")
    };
    let ws = inputs.workspace.as_os_str();
    let binds = |flag: &str| {
        inputs
            .workspace_args
            .windows(3)
            .any(|w| w[0] == flag && w[1] == ws && w[2] == ws)
    };
    if !binds(want) {
        bail!("codex confinement: workspace arguments do not bind the workspace as `{want}`");
    }
    if binds(wrong) {
        bail!("codex confinement: workspace is bound with conflicting access modes");
    }
    // The workspace arguments must never carry host-wide or network-widening flags.
    if inputs
        .workspace_args
        .iter()
        .any(|a| a == "--unshare-net" || a == "--unshare-all" || a == "--dev-bind")
    {
        bail!("codex confinement: workspace arguments contain a forbidden flag");
    }
    if inputs.workspace_args.windows(3).any(|w| {
        (w[0] == "--bind" || w[0] == "--ro-bind")
            && w[1] == OsStr::new("/")
            && w[2] == OsStr::new("/")
    }) {
        bail!("codex confinement: workspace arguments bind the host root");
    }
    Ok(())
}

/// Builds the confined launch plan from validated inputs. Pure: no filesystem access.
///
/// The wrapper is built from `plan.label_program`/`plan.label_args` (the program as requested),
/// so any wrapper already present in `plan.program`/`plan.args` (strict account isolation prefix)
/// is replaced rather than nested.
pub(super) fn build_codex_plan(
    plan: LaunchPlan,
    inputs: &CodexSandboxInputs,
) -> anyhow::Result<LaunchPlan> {
    validate_inputs(inputs)?;
    if plan.label_program.trim().is_empty() {
        bail!("codex confinement: empty adapter program");
    }
    if plan.label_program == "bwrap" || plan.label_program.ends_with("/bwrap") {
        bail!("codex confinement: refusing to wrap a bwrap program label");
    }

    let u = &inputs.home;
    let c = &inputs.codex_home;

    let mut argv: Vec<OsString> = [
        "--die-with-parent",
        "--new-session",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
    ]
    .into_iter()
    .map(os)
    .collect();
    push3(&mut argv, "--ro-bind", Path::new("/usr"), Path::new("/usr"));
    for sys in &inputs.system_paths {
        push3(&mut argv, "--ro-bind-try", sys, sys);
    }
    push2(&mut argv, "--dev", Path::new("/dev"));
    push2(&mut argv, "--proc", Path::new("/proc"));
    push2(&mut argv, "--tmpfs", Path::new("/tmp"));
    push2(&mut argv, "--tmpfs", u);
    let mut runtime_dirs = [".local", ".local/bin", ".local/lib"]
        .map(|dir| u.join(dir))
        .to_vec();
    for (_, dest) in &inputs.runtime_mounts {
        if codex_package_subpath(dest, u, &inputs.accounts_root).is_some() {
            runtime_dirs.extend(
                dest.ancestors()
                    .skip(1)
                    .take_while(|p| *p != u.as_path() && p.parent().is_some())
                    .map(Path::to_path_buf),
            );
        }
    }
    runtime_dirs.sort_unstable();
    runtime_dirs.dedup();
    for dir in runtime_dirs {
        push2(&mut argv, "--dir", &dir);
    }
    for (src, dest) in &inputs.runtime_mounts {
        push3(&mut argv, "--ro-bind", src, dest);
    }
    for (target, link) in &inputs.runtime_symlinks {
        push3(&mut argv, "--symlink", target, link);
    }
    push3(
        &mut argv,
        "--ro-bind",
        &inputs.mcp_proxy_exe,
        &inputs.mcp_proxy_exe,
    );
    // Workspace bind plus protections (supplied by the caller, already ordered).
    argv.extend(inputs.workspace_args.iter().cloned());
    // The selected profile is the sole exception and comes last so nothing masks it.
    push3(&mut argv, "--bind", c, c);
    push2(&mut argv, "--chdir", &inputs.workspace);
    argv.push(os("--"));
    argv.push(inputs.adapter.as_os_str().to_owned());
    argv.extend(plan.label_args.iter().map(OsString::from));

    let args: Vec<String> = argv
        .into_iter()
        .map(|a| {
            a.into_string()
                .map_err(|_| anyhow::anyhow!("codex confinement: argument is not valid UTF-8"))
        })
        .collect::<anyhow::Result<_>>()?;

    // Environment allowlist.
    let mut env_set: Vec<(String, String)> = vec![
        ("HOME".into(), path_utf8(u, "HOME")?),
        ("CODEX_HOME".into(), path_utf8(c, "codex home")?),
        ("PATH".into(), inputs.path_env.clone()),
        ("TMPDIR".into(), "/tmp".into()),
        ("XDG_CACHE_HOME".into(), "/tmp/.cache".into()),
        ("XDG_CONFIG_HOME".into(), "/tmp/.config".into()),
        ("XDG_DATA_HOME".into(), "/tmp/.local/share".into()),
        ("XDG_STATE_HOME".into(), "/tmp/.local/state".into()),
    ];
    env_set.extend(inputs.locale_env.iter().cloned());
    if let Some((_, name)) = plan.env_set.iter().find(|(k, _)| k == "MH_ACCOUNT") {
        if !valid_account_name(name) {
            bail!("codex confinement: invalid account name in environment");
        }
        env_set.push(("MH_ACCOUNT".into(), name.clone()));
    }
    // Provider credentials never reach the adapter, whatever the allowlist above carried.
    env_set.retain(|(k, _)| !NAMED_ENV_REMOVE.contains(&k.as_str()));

    Ok(LaunchPlan {
        program: path_utf8(&inputs.bwrap, "bubblewrap")?,
        args,
        label_program: plan.label_program,
        label_args: plan.label_args,
        env_set,
        env_remove: NAMED_ENV_REMOVE.to_vec(),
    })
}

// ---------------------------------------------------------------------------------------------
// Host probing
// ---------------------------------------------------------------------------------------------

/// Confines a Codex launch plan under bwrap. Fails closed: never returns an unconfined plan.
///
/// Under `cfg!(test)` host probing is skipped and the plan is returned unchanged; the pure
/// planner is exercised through [`build_codex_plan`] with synthetic inputs instead.
pub(crate) async fn confine_codex(
    plan: LaunchPlan,
    guard: &WorkspaceGuard,
    permission: PermissionMode,
) -> anyhow::Result<LaunchPlan> {
    if cfg!(test) {
        return Ok(plan);
    }
    if !harness_core::tools::shell::bwrap_caps().await.available {
        bail!("Codex confinement requires working bubblewrap (bwrap)");
    }
    let writable = permission == PermissionMode::AutoAll;
    let workspace_args = harness_core::tools::shell::confined_workspace_args(guard, writable)
        .context("Codex confinement could not derive workspace protections")?;
    let workspace = guard.root().to_path_buf();
    let label_program = plan.label_program.clone();
    let env_set = plan.env_set.clone();
    let inputs = tokio::task::spawn_blocking(move || {
        gather_inputs(
            &label_program,
            &env_set,
            workspace,
            writable,
            workspace_args,
        )
    })
    .await
    .context("Codex confinement probe failed")??;
    build_codex_plan(plan, &inputs)
}

fn gather_inputs(
    label_program: &str,
    env_set: &[(String, String)],
    workspace: PathBuf,
    writable: bool,
    workspace_args: Vec<OsString>,
) -> anyhow::Result<CodexSandboxInputs> {
    let bwrap = std::env::split_paths(OsStr::new(SYSTEM_PATH))
        .map(|dir| dir.join("bwrap"))
        .find(|path| crate::backends::is_executable_file(path))
        .context("Codex confinement requires bwrap in a system binary directory")?;
    let home_raw = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .context("Codex confinement requires HOME")?;
    let home = std::fs::canonicalize(&home_raw).context("cannot canonicalize HOME")?;
    let accounts_raw =
        harness_core::paths::accounts_dir().context("cannot determine accounts directory")?;
    let accounts_root = std::fs::canonicalize(&accounts_raw).unwrap_or(accounts_raw);

    // Named account -> its codex dir; unnamed -> HOME/.codex (inherited CODEX_HOME is ignored).
    let codex_home = match env_set.iter().find(|(k, _)| k == "CODEX_HOME") {
        Some((_, value)) => {
            let canon = std::fs::canonicalize(value)
                .context("account codex directory is missing or unreadable")?;
            let rel = canon
                .strip_prefix(&accounts_root)
                .context("account codex directory is outside the accounts root")?;
            let parts: Vec<_> = rel.components().collect();
            if parts.len() != 2 || parts[1].as_os_str() != "codex" {
                bail!("account codex directory has an unexpected location");
            }
            canon
        }
        None => {
            let dir = home.join(".codex");
            if !dir.exists() {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&dir)
                    .context("cannot create ~/.codex")?;
            }
            std::fs::canonicalize(&dir).context("cannot canonicalize ~/.codex")?
        }
    };
    check_private_owned_dir(&codex_home, &home)?;

    let path_var = std::env::var_os("PATH");
    let adapter = resolve_program(label_program, path_var.as_deref(), &home)?;
    let mut mounts = Vec::new();
    let mut symlinks = Vec::new();
    let mut mount_runtime = |exe: &Path| {
        mount_runtime_file(
            exe,
            &home,
            &accounts_root,
            &codex_home,
            &mut mounts,
            &mut symlinks,
        )
    };
    mount_runtime(&adapter)?;
    if let Some(interp) = shebang_interpreter(&adapter)
        && let Ok(path) = resolve_program(&interp, path_var.as_deref(), &home)
    {
        mount_runtime(&path)?;
    }
    let codex_bin = home.join(".local/bin/codex");
    if std::fs::symlink_metadata(&codex_bin).is_ok() {
        mount_runtime(&codex_bin)?;
    }

    let exe =
        std::env::current_exe().context("failed to resolve current mini_harness executable")?;
    let mcp_proxy_exe = std::fs::canonicalize(&exe).unwrap_or(exe);

    let system_paths = OPTIONAL_SYSTEM_PATHS
        .iter()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect();
    let locale_env = LOCALE_VARS
        .iter()
        .filter_map(|k| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.is_empty())
                .map(|v| ((*k).to_string(), v))
        })
        .collect();
    let path_env = format!("{}/.local/bin:{SYSTEM_PATH}", home.display());

    Ok(CodexSandboxInputs {
        home,
        workspace,
        accounts_root,
        codex_home,
        writable,
        bwrap,
        adapter,
        runtime_mounts: mounts,
        runtime_symlinks: symlinks,
        system_paths,
        mcp_proxy_exe,
        workspace_args,
        path_env,
        locale_env,
    })
}

/// Fails unless `dir` is a real directory owned by the same user as `home` and private.
fn check_private_owned_dir(dir: &Path, home: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = std::fs::symlink_metadata(dir).context("codex directory is not accessible")?;
    if !meta.file_type().is_dir() {
        bail!("codex directory must be a real directory");
    }
    let home_meta = std::fs::metadata(home).context("cannot inspect HOME")?;
    if meta.uid() != home_meta.uid() {
        bail!("codex directory is not owned by the current user");
    }
    if meta.permissions().mode() & 0o077 != 0 {
        bail!("codex directory must be private (no group/other access)");
    }
    Ok(())
}

/// Resolves `program` to an absolute path (absolute as given, else searched on `path` and
/// `~/.local/bin`).
fn resolve_program(program: &str, path: Option<&OsStr>, home: &Path) -> anyhow::Result<PathBuf> {
    let direct = Path::new(program);
    if direct.is_absolute() {
        if crate::backends::is_executable_file(direct) {
            return Ok(direct.to_path_buf());
        }
        bail!("codex adapter `{program}` is not an executable file");
    }
    if program.contains('/') {
        bail!("codex adapter must be an absolute path or a bare command name");
    }
    path.into_iter()
        .flat_map(std::env::split_paths)
        .chain(std::iter::once(home.join(".local/bin")))
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|p| crate::backends::is_executable_file(p))
        .with_context(|| format!("codex adapter `{program}` not found"))
}

/// Interpreter named by a `#!` line (`/usr/bin/env node` -> `node`), if any.
fn shebang_interpreter(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut buf = [0u8; 256];
    let n = std::fs::File::open(path).ok()?.read(&mut buf).ok()?;
    let text = std::str::from_utf8(&buf[..n]).ok()?;
    let line = text.lines().next()?.strip_prefix("#!")?;
    let mut parts = line.split_whitespace();
    let first = parts.next()?;
    let name = if Path::new(first).file_name()? == "env" {
        parts.find(|p| !p.starts_with('-'))?
    } else {
        first
    };
    Some(Path::new(name).file_name()?.to_string_lossy().into_owned())
}

/// Returns the part of a canonical path beneath a host or named Codex packages directory.
fn codex_package_subpath<'a>(
    path: &'a Path,
    home: &Path,
    accounts_root: &Path,
) -> Option<&'a Path> {
    if let Ok(relative) = path.strip_prefix(accounts_root) {
        let mut parts = relative.components();
        let Component::Normal(name) = parts.next()? else {
            return None;
        };
        if !valid_account_name(name.to_str()?) {
            return None;
        }
        return parts.as_path().strip_prefix("codex/packages").ok();
    }
    path.strip_prefix(home.join(".codex/packages")).ok()
}

/// A standalone release is the nearest directory containing an ancestor `bin/` of the executable.
fn codex_release_dir<'a>(target: &'a Path, home: &Path, accounts_root: &Path) -> Option<&'a Path> {
    let bin = target
        .ancestors()
        .skip(1)
        .find(|dir| dir.file_name() == Some(OsStr::new("bin")))?;
    let release = bin.parent()?;
    let relative = codex_package_subpath(release, home, accounts_root)?;
    (!relative.as_os_str().is_empty()).then_some(release)
}

/// Adds the read-only mounts and aliases that make an executable available inside the sandbox.
fn mount_runtime_file(
    exe: &Path,
    home: &Path,
    accounts_root: &Path,
    codex_home: &Path,
    mounts: &mut Vec<(PathBuf, PathBuf)>,
    symlinks: &mut Vec<(PathBuf, PathBuf)>,
) -> anyhow::Result<()> {
    let target = std::fs::canonicalize(exe)
        .with_context(|| format!("cannot resolve runtime path `{}`", exe.display()))?;
    if target.starts_with(home) || target.starts_with(accounts_root) {
        let lib = home.join(".local/lib");
        let src = if let Some(release) = codex_release_dir(&target, home, accounts_root) {
            release.to_path_buf()
        } else if target.starts_with(accounts_root) {
            bail!(
                "runtime `{}` is outside a Codex package release",
                target.display()
            );
        } else if target.starts_with(&lib) {
            package_dir(&target, &lib)
                .with_context(|| format!("cannot determine package of `{}`", target.display()))?
        } else if target.parent() == Some(home.join(".local/bin").as_path()) {
            target.clone()
        } else {
            bail!(
                "runtime `{}` lives in an unsupported HOME location (expected ~/.local/bin, ~/.local/lib, or a Codex package release)",
                target.display()
            );
        };
        // The final profile bind already includes its packages.
        if !src.starts_with(codex_home) && !mounts.iter().any(|(s, _)| src.starts_with(s)) {
            mounts.push((src.clone(), src));
        }
    }
    // Preserve executable aliases in HOME that are outside the mounted directories.
    if exe != target
        && exe.starts_with(home)
        && !exe.starts_with(codex_home)
        && !mounts.iter().any(|(s, _)| exe.starts_with(s))
        && !symlinks.iter().any(|(_, l)| l == exe)
    {
        symlinks.push((target, exe.to_path_buf()));
    }
    Ok(())
}

/// Package directory of `target` inside `lib`: nearest ancestor with a `package.json`, else the
/// direct child of `lib`.
fn package_dir(target: &Path, lib: &Path) -> Option<PathBuf> {
    let mut direct_child = None;
    for anc in target.ancestors().skip(1) {
        if anc == lib || !anc.starts_with(lib) {
            break;
        }
        if anc.parent() == Some(lib) {
            direct_child = Some(anc.to_path_buf());
        }
        if anc.join("package.json").is_file() {
            return Some(anc.to_path_buf());
        }
    }
    direct_child
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic(writable: bool) -> CodexSandboxInputs {
        let w = PathBuf::from("/home/u/work/ws");
        let flag = if writable { "--bind" } else { "--ro-bind" };
        CodexSandboxInputs {
            home: PathBuf::from("/home/u"),
            workspace: w.clone(),
            accounts_root: PathBuf::from("/home/u/.local/share/mini_harness/accounts"),
            codex_home: PathBuf::from("/home/u/.local/share/mini_harness/accounts/a1/codex"),
            writable,
            bwrap: PathBuf::from("/usr/bin/bwrap"),
            adapter: PathBuf::from("/home/u/.local/bin/codex-acp"),
            runtime_mounts: vec![(
                PathBuf::from("/home/u/.local/lib/codex-acp"),
                PathBuf::from("/home/u/.local/lib/codex-acp"),
            )],
            runtime_symlinks: vec![(
                PathBuf::from("/home/u/.local/lib/codex-acp/bin/codex-acp"),
                PathBuf::from("/home/u/.local/bin/codex-acp"),
            )],
            system_paths: vec![PathBuf::from("/bin"), PathBuf::from("/etc/ssl")],
            mcp_proxy_exe: PathBuf::from("/opt/mh/mini_harness"),
            workspace_args: vec![os(flag), w.as_os_str().to_owned(), w.as_os_str().to_owned()],
            path_env: "/home/u/.local/bin:/usr/bin".into(),
            locale_env: vec![("LANG".into(), "C.UTF-8".into())],
        }
    }

    fn base_plan() -> LaunchPlan {
        LaunchPlan {
            program: "codex-acp".into(),
            args: vec!["--flag".into()],
            label_program: "codex-acp".into(),
            label_args: vec!["--flag".into()],
            env_set: vec![
                ("CODEX_HOME".into(), "/elsewhere".into()),
                ("MH_ACCOUNT".into(), "a1".into()),
                ("OPENAI_API_KEY".into(), "sk-leak".into()),
            ],
            env_remove: Vec::new(),
        }
    }

    fn strs(plan: &LaunchPlan) -> Vec<&str> {
        plan.args.iter().map(String::as_str).collect()
    }

    fn pos(args: &[&str], needle: &[&str]) -> usize {
        args.windows(needle.len())
            .position(|w| w == needle)
            .unwrap_or_else(|| panic!("missing {needle:?} in {args:?}"))
    }

    #[test]
    fn argv_order_and_tail() {
        let plan = build_codex_plan(base_plan(), &synthetic(true)).unwrap();
        assert_eq!(plan.program, "/usr/bin/bwrap");
        let a = strs(&plan);
        assert_eq!(a[0], "--die-with-parent");
        let usr = pos(&a, &["--ro-bind", "/usr", "/usr"]);
        let dev = pos(&a, &["--dev", "/dev"]);
        let tmp = pos(&a, &["--tmpfs", "/tmp"]);
        let home = pos(&a, &["--tmpfs", "/home/u"]);
        let rt = pos(
            &a,
            &[
                "--ro-bind",
                "/home/u/.local/lib/codex-acp",
                "/home/u/.local/lib/codex-acp",
            ],
        );
        let ws = pos(&a, &["--bind", "/home/u/work/ws", "/home/u/work/ws"]);
        let codex_dir = "/home/u/.local/share/mini_harness/accounts/a1/codex";
        let codex = pos(&a, &["--bind", codex_dir, codex_dir]);
        let chdir = pos(&a, &["--chdir", "/home/u/work/ws"]);
        assert!(usr < dev && dev < tmp && tmp < home && home < rt && rt < ws);
        assert!(ws < codex && codex < chdir);
        assert_eq!(
            &a[a.len() - 3..],
            ["--", "/home/u/.local/bin/codex-acp", "--flag"]
        );
        // Exactly two read-write binds: workspace and the selected profile.
        assert_eq!(a.iter().filter(|s| **s == "--bind").count(), 2);
        assert!(a.contains(&"--symlink"));
    }

    #[test]
    fn no_forbidden_mounts_or_flags() {
        let plan = build_codex_plan(base_plan(), &synthetic(true)).unwrap();
        let a = strs(&plan);
        for bad in ["--unshare-net", "--unshare-all", "--dev-bind"] {
            assert!(!a.contains(&bad), "{bad}");
        }
        assert!(
            a.windows(3)
                .all(|w| !(w[0].ends_with("bind") && w[1] == "/" && w[2] == "/"))
        );
        for forbidden in ["/home", "/run", "/tmp", "/home/u/.ssh", "/home/u/.config"] {
            assert!(
                !a.windows(2)
                    .any(|w| w[0].contains("bind") && w[1] == forbidden),
                "{forbidden}"
            );
        }
        // The accounts root itself is never mounted; only the selected profile beneath it.
        assert!(!a.contains(&"/home/u/.local/share/mini_harness/accounts"));
    }

    #[test]
    fn writable_vs_read_only_workspace() {
        let rw = build_codex_plan(base_plan(), &synthetic(true)).unwrap();
        let ro = build_codex_plan(base_plan(), &synthetic(false)).unwrap();
        let (rw, ro) = (strs(&rw).join(" "), strs(&ro).join(" "));
        assert!(rw.contains("--bind /home/u/work/ws /home/u/work/ws"));
        assert!(!rw.contains("--ro-bind /home/u/work/ws"));
        assert!(ro.contains("--ro-bind /home/u/work/ws /home/u/work/ws"));
        assert!(!ro.contains(" --bind /home/u/work/ws"));

        // Mismatched workspace args fail closed.
        let mut bad = synthetic(false);
        bad.workspace_args = synthetic(true).workspace_args;
        assert!(build_codex_plan(base_plan(), &bad).is_err());
    }

    #[test]
    fn environment_is_allowlisted_and_scrubbed() {
        let plan = build_codex_plan(base_plan(), &synthetic(false)).unwrap();
        let get = |k: &str| {
            plan.env_set
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("HOME"), Some("/home/u"));
        assert_eq!(
            get("CODEX_HOME"),
            Some("/home/u/.local/share/mini_harness/accounts/a1/codex")
        );
        assert_eq!(get("TMPDIR"), Some("/tmp"));
        assert_eq!(get("MH_ACCOUNT"), Some("a1"));
        assert_eq!(get("LANG"), Some("C.UTF-8"));
        assert_eq!(get("OPENAI_API_KEY"), None);
        for (k, _) in &plan.env_set {
            assert!(!NAMED_ENV_REMOVE.contains(&k.as_str()), "{k}");
        }
        assert_eq!(plan.env_remove, NAMED_ENV_REMOVE);
        // Credentials never reach argv.
        assert!(!strs(&plan).join(" ").contains("sk-leak"));

        let mut evil = base_plan();
        evil.env_set.retain(|(k, _)| k != "MH_ACCOUNT");
        evil.env_set.push(("MH_ACCOUNT".into(), "../x".into()));
        assert!(build_codex_plan(evil, &synthetic(false)).is_err());
    }

    #[test]
    fn exactly_one_wrapper_strict_prefix_replaced() {
        let mut plan = base_plan();
        plan.program = "bwrap".into();
        plan.args = [
            "--die-with-parent",
            "--unshare-pid",
            "--bind",
            "/",
            "/",
            "--tmpfs",
            "/home/u/.local/share/mini_harness/accounts",
            "--",
            "codex-acp",
            "--flag",
        ]
        .map(String::from)
        .to_vec();
        let out = build_codex_plan(plan, &synthetic(true)).unwrap();
        let a = strs(&out);
        assert_eq!(out.program, "/usr/bin/bwrap");
        assert_eq!(a.iter().filter(|s| **s == "--die-with-parent").count(), 1);
        assert_eq!(a.iter().filter(|s| **s == "--").count(), 1);
        assert!(!a.contains(&"codex-acp"));
        assert_eq!(out.label_program, "codex-acp");
        assert_eq!(out.label_args, vec!["--flag".to_string()]);

        let mut nested = base_plan();
        nested.label_program = "bwrap".into();
        assert!(build_codex_plan(nested, &synthetic(true)).is_err());
    }

    #[test]
    fn rejects_unsafe_inputs() {
        let mut i = synthetic(true);
        i.runtime_mounts
            .push((PathBuf::from("/home/u/.ssh"), PathBuf::from("/home/u/.ssh")));
        assert!(build_codex_plan(base_plan(), &i).is_err());

        let mut i = synthetic(true);
        i.runtime_mounts
            .push((PathBuf::from("/home/u"), PathBuf::from("/home/u")));
        assert!(build_codex_plan(base_plan(), &i).is_err());

        let mut i = synthetic(true);
        i.runtime_mounts.push((
            PathBuf::from("/home/u/.config/x"),
            PathBuf::from("/home/u/.config/x"),
        ));
        assert!(build_codex_plan(base_plan(), &i).is_err());

        let mut i = synthetic(true);
        i.workspace = PathBuf::from("/home/u");
        assert!(build_codex_plan(base_plan(), &i).is_err());

        let mut i = synthetic(true);
        i.adapter = PathBuf::from("codex-acp");
        assert!(build_codex_plan(base_plan(), &i).is_err());

        let mut i = synthetic(true);
        i.workspace_args.extend(["--bind", "/", "/"].map(os));
        assert!(build_codex_plan(base_plan(), &i).is_err());
    }

    #[test]
    fn unnamed_account_uses_home_codex() {
        let mut i = synthetic(false);
        i.codex_home = PathBuf::from("/home/u/.codex");
        let mut plan = base_plan();
        plan.env_set.clear();
        let out = build_codex_plan(plan, &i).unwrap();
        let a = strs(&out);
        pos(&a, &["--bind", "/home/u/.codex", "/home/u/.codex"]);
        assert!(!out.env_set.iter().any(|(k, _)| k == "MH_ACCOUNT"));
    }

    #[test]
    fn resolves_codex_release_directories() {
        let home = Path::new("/home/u");
        let accounts = Path::new("/data/accounts");
        for release in [
            "/home/u/.codex/packages/standalone/releases/0.177.4-x86_64-unknown-linux-musl",
            "/data/accounts/a1/codex/packages/standalone/releases/v1",
            "/data/accounts/a2/codex/packages/standalone/releases/v2",
        ] {
            let release = Path::new(release);
            assert_eq!(
                codex_release_dir(&release.join("bin/codex"), home, accounts),
                Some(release)
            );
        }

        for target in [
            "/home/u/.codex/auth.json",
            "/home/u/.codex/bin/codex",
            "/home/u/.codex/packages/bin/codex",
            "/home/u/.codex/packages/releases/v1/codex",
            "/data/accounts/a1/codex/auth.json",
            "/data/accounts/a1/other/packages/v1/bin/codex",
            "/data/accounts/.hidden/codex/packages/v1/bin/codex",
            "/data/accounts-backup/a1/codex/packages/v1/bin/codex",
        ] {
            assert_eq!(codex_release_dir(Path::new(target), home, accounts), None);
        }
    }

    #[test]
    fn codex_release_mount_creates_parents_without_binding_profile() {
        let mut inputs = synthetic(false);
        for (release, parents) in [
            (
                "/home/u/.codex/packages/standalone/releases/v1",
                [
                    "/home/u/.codex",
                    "/home/u/.codex/packages",
                    "/home/u/.codex/packages/standalone",
                    "/home/u/.codex/packages/standalone/releases",
                ],
            ),
            (
                "/home/u/.local/share/mini_harness/accounts/a2/codex/packages/standalone/releases/v1",
                [
                    "/home/u/.local/share/mini_harness/accounts/a2/codex",
                    "/home/u/.local/share/mini_harness/accounts/a2/codex/packages",
                    "/home/u/.local/share/mini_harness/accounts/a2/codex/packages/standalone",
                    "/home/u/.local/share/mini_harness/accounts/a2/codex/packages/standalone/releases",
                ],
            ),
        ] {
            inputs
                .runtime_mounts
                .push((PathBuf::from(release), PathBuf::from(release)));
            let plan = build_codex_plan(base_plan(), &inputs).unwrap();
            let args = strs(&plan);
            let bind = pos(&args, &["--ro-bind", release, release]);
            let mut previous = pos(&args, &["--tmpfs", "/home/u"]);
            for parent in parents {
                let dir = pos(&args, &["--dir", parent]);
                assert!(previous < dir && dir < bind);
                assert!(
                    !args
                        .windows(2)
                        .any(|w| w[0] == "--ro-bind" && w[1] == parent)
                );
                previous = dir;
            }
        }
    }

    #[test]
    fn package_dir_prefers_package_json() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        let pkg = lib.join("node_modules/@scope/codex-acp");
        std::fs::create_dir_all(pkg.join("bin")).unwrap();
        std::fs::write(pkg.join("package.json"), b"{}").unwrap();
        std::fs::write(pkg.join("bin/run"), b"").unwrap();
        assert_eq!(package_dir(&pkg.join("bin/run"), &lib), Some(pkg.clone()));

        let flat = lib.join("codex-acp");
        std::fs::create_dir_all(flat.join("bin")).unwrap();
        assert_eq!(package_dir(&flat.join("bin/run"), &lib), Some(flat));
        assert_eq!(package_dir(&tmp.path().join("x/y"), &lib), None);
    }

    #[tokio::test]
    async fn chatgpt_build_plan_dotfiles_and_strict_feed_confine_codex_cleanly() {
        use crate::accounts::{AccountBackend, AccountStore, family_for, launch_plan};
        use crate::settings::{AccountIsolationMode, isolation_prefix};

        fn env_get<'a>(plan: &'a LaunchPlan, key: &str) -> Option<&'a str> {
            plan.env_set
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        }

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let workspace = home.join("work/ws");
        let accounts_root = home.join(".local/share/mini_harness/accounts");
        let store = AccountStore::open(accounts_root.clone());
        let account = store
            .add("a1", AccountBackend::Chatgpt, Default::default())
            .unwrap();
        let account_home = store.home(&account.name);
        let codex_home = account_home.join("codex");
        let codex_str = codex_home.to_str().unwrap();
        let accounts_str = accounts_root.to_str().unwrap();

        let dotfiles_plan = launch_plan(
            &store,
            Some(&account),
            "codex-acp".to_string(),
            vec!["--flag".to_string()],
        )
        .await
        .unwrap();
        assert_eq!(dotfiles_plan.program, "codex-acp");
        assert_eq!(dotfiles_plan.args, vec!["--flag".to_string()]);
        assert_eq!(dotfiles_plan.label_program, "codex-acp");
        assert_eq!(dotfiles_plan.label_args, vec!["--flag".to_string()]);
        assert_eq!(env_get(&dotfiles_plan, "CODEX_HOME"), Some(codex_str));
        assert_eq!(
            env_get(&dotfiles_plan, "MH_ACCOUNT"),
            Some(account.name.as_str())
        );
        assert_eq!(dotfiles_plan.env_remove, NAMED_ENV_REMOVE);

        // `accounts::isolation::build_plan` is `pub(super)` inside `accounts`, so construct the
        // strict-wrapped plan via the public `isolation_prefix` helper without changing visibility.
        let mut strict_args = isolation_prefix(
            AccountIsolationMode::Strict,
            Some(family_for(AccountBackend::Chatgpt).spec().isolation),
            store.root(),
            Some(account_home.as_path()),
            Some(home.as_path()),
            true,
            true,
        )
        .unwrap()
        .expect("strict Codex isolation must produce a bwrap prefix");
        strict_args.push("--".to_string());
        strict_args.push(dotfiles_plan.label_program.clone());
        strict_args.extend(dotfiles_plan.label_args.iter().cloned());
        let strict_plan = LaunchPlan {
            program: "bwrap".to_string(),
            args: strict_args,
            label_program: dotfiles_plan.label_program.clone(),
            label_args: dotfiles_plan.label_args.clone(),
            env_set: dotfiles_plan.env_set.clone(),
            env_remove: dotfiles_plan.env_remove.clone(),
        };
        assert_eq!(strict_plan.program, "bwrap");
        assert!(strict_plan.args.iter().any(|s| s == accounts_str));

        let adapter = home.join(".local/bin/codex-acp");
        let runtime_pkg = home.join(".local/lib/codex-acp");
        let runtime_bin = runtime_pkg.join("bin/codex-acp");
        let inputs = CodexSandboxInputs {
            home: home.clone(),
            workspace: workspace.clone(),
            accounts_root: accounts_root.clone(),
            codex_home: codex_home.clone(),
            writable: false,
            bwrap: PathBuf::from("/usr/bin/bwrap"),
            adapter: adapter.clone(),
            runtime_mounts: vec![(runtime_pkg.clone(), runtime_pkg)],
            runtime_symlinks: vec![(runtime_bin, adapter.clone())],
            system_paths: vec![PathBuf::from("/bin"), PathBuf::from("/etc/ssl")],
            mcp_proxy_exe: PathBuf::from("/opt/mh/mini_harness"),
            workspace_args: vec![
                os("--ro-bind"),
                workspace.as_os_str().to_owned(),
                workspace.as_os_str().to_owned(),
            ],
            path_env: format!("{}/.local/bin:/usr/bin", home.display()),
            locale_env: vec![("LANG".into(), "C.UTF-8".into())],
        };

        for (mode, plan) in [("dotfiles", dotfiles_plan), ("strict", strict_plan)] {
            let out = build_codex_plan(plan, &inputs).unwrap();
            let a = strs(&out);
            assert_eq!(out.program, "/usr/bin/bwrap", "{mode}");
            assert_eq!(out.label_program, "codex-acp", "{mode}");
            assert_eq!(out.label_args, vec!["--flag".to_string()], "{mode}");
            assert_eq!(env_get(&out, "CODEX_HOME"), Some(codex_str), "{mode}");
            assert_eq!(
                env_get(&out, "MH_ACCOUNT"),
                Some(account.name.as_str()),
                "{mode}"
            );
            assert_eq!(
                a.iter().filter(|s| **s == "--die-with-parent").count(),
                1,
                "{mode}: expected single outer bwrap wrapper"
            );
            assert_eq!(a.iter().filter(|s| **s == "--").count(), 1, "{mode}");
            assert!(
                !a.iter().any(|s| *s == "bwrap" || s.ends_with("/bwrap")),
                "{mode}: unexpected nested bwrap in {a:?}"
            );
            assert_eq!(
                &a[a.len() - 3..],
                ["--", adapter.to_str().unwrap(), "--flag"],
                "{mode}"
            );
            pos(&a, &["--bind", codex_str, codex_str]);
            assert!(!a.contains(&accounts_str), "{mode}");
            for (k, _) in &out.env_set {
                assert!(!NAMED_ENV_REMOVE.contains(&k.as_str()), "{mode}: {k}");
            }
            assert_eq!(out.env_remove, NAMED_ENV_REMOVE, "{mode}");
        }
    }
}
