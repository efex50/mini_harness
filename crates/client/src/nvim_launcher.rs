//! Extracts the embedded Neovim runtime and launches an isolated `nvim`.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};

use crate::fleet::proto::random_hex_secure;
use crate::nvim_bridge::BridgeArgs;

pub const APPNAME: &str = "mini-harness";

/// Subdirectories of the runtime, parents first.
const RUNTIME_DIRS: [&str; 2] = ["lua", "lua/mini_harness"];

const RUNTIME_FILES: [(&str, &str); 14] = [
    ("init.lua", include_str!("../nvim/init.lua")),
    ("rpc.lua", include_str!("../nvim/rpc.lua")),
    ("panels.lua", include_str!("../nvim/panels.lua")),
    ("diff.lua", include_str!("../nvim/diff.lua")),
    ("chat.lua", include_str!("../nvim/chat.lua")),
    ("prompt.lua", include_str!("../nvim/prompt.lua")),
    ("picker.lua", include_str!("../nvim/picker.lua")),
    ("debug.lua", include_str!("../nvim/debug.lua")),
    ("sidebar.lua", include_str!("../nvim/sidebar.lua")),
    ("cast.lua", include_str!("../nvim/cast.lua")),
    ("shell.lua", include_str!("../nvim/shell.lua")),
    ("health.lua", include_str!("../nvim/health.lua")),
    ("logger.lua", include_str!("../nvim/logger.lua")),
    (
        "lua/mini_harness/health.lua",
        include_str!("../nvim/lua/mini_harness/health.lua"),
    ),
];

/// First 16 hex digits of the SHA-256 over every embedded file name and content.
pub fn bundle_hash() -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for (name, content) in RUNTIME_FILES {
        for part in [name, content] {
            ctx.update(&(part.len() as u64).to_be_bytes());
            ctx.update(part.as_bytes());
        }
    }
    ctx.finish().as_ref()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn default_cache_base() -> anyhow::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from)
        && dir.is_absolute()
    {
        return Ok(dir);
    }
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .context("neither XDG_CACHE_HOME nor HOME is set; set one of them")?;
    Ok(PathBuf::from(home).join(".cache"))
}

/// Creates `dir` as a private (0700) directory, refusing symlinks and foreign owners.
fn private_dir(dir: &Path) -> anyhow::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("cannot create {}", dir.display())),
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        bail!(
            "{} is a symlink or not a directory; remove it and retry",
            dir.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: geteuid has no preconditions.
        if meta.uid() != unsafe { libc::geteuid() } {
            bail!(
                "{} is owned by another user; remove it or set XDG_CACHE_HOME",
                dir.display()
            );
        }
        if meta.mode() & 0o077 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

fn is_current(path: &Path, content: &str) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
        && fs::read(path).is_ok_and(|b| b == content.as_bytes())
}

/// Writes via an exclusive temp file and rename; a planted symlink is replaced, not followed.
fn write_atomic(dir: &Path, name: &str, content: &str) -> anyhow::Result<()> {
    let target = dir.join(name);
    let parent = target.parent().unwrap_or(dir);
    let tmp = parent.join(format!(".tmp-{}", random_hex_secure(8)?));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let result = (|| {
        let mut file = opts.open(&tmp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, &target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("failed to write {}", target.display()))
}

/// Materializes the runtime below `cache_base` and returns its directory. Existing files
/// are compared byte for byte and rewritten when they differ.
pub fn extract_runtime(cache_base: &Path) -> anyhow::Result<PathBuf> {
    fs::create_dir_all(cache_base)
        .with_context(|| format!("cannot create {}", cache_base.display()))?;
    let leaf = format!("{}-{}", env!("CARGO_PKG_VERSION"), bundle_hash());
    let mut dir = cache_base.to_path_buf();
    for part in [APPNAME, "nvim-rt", leaf.as_str()] {
        dir.push(part);
        private_dir(&dir)?;
    }
    for sub in RUNTIME_DIRS {
        private_dir(&dir.join(sub))?;
    }
    for (name, content) in RUNTIME_FILES {
        if !is_current(&dir.join(name), content) {
            write_atomic(&dir, name, content)?;
        }
    }
    #[cfg(unix)]
    for sub in RUNTIME_DIRS.iter().rev().copied().chain([""]) {
        fs::File::open(dir.join(sub))?.sync_all()?;
    }
    Ok(dir)
}

/// Escapes a path for use as one item of a comma-separated `:set` option.
fn escape_set_value(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '\\' | ' ' | ',' | '|' | '"') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Builds the `nvim` invocation. `--clean` keeps user config and plugins out.
pub fn nvim_command(
    runtime: &Path,
    harness_bin: &Path,
    bridge_args: &[String],
    nvim_args: &[String],
) -> anyhow::Result<Command> {
    let rt = runtime
        .to_str()
        .context("runtime path is not UTF-8; set XDG_CACHE_HOME")?;
    let mut cmd = Command::new("nvim");
    cmd.arg("--clean")
        .arg("-u")
        .arg(runtime.join("init.lua"))
        .args(["-i", "NONE", "--cmd", "set noexrc nomodeline"])
        .arg("--cmd")
        .arg(format!("set rtp^={}", escape_set_value(rt)))
        .args(nvim_args)
        .env("NVIM_APPNAME", APPNAME)
        .env("MINI_HARNESS_BIN", harness_bin)
        .env(
            "MINI_HARNESS_BRIDGE_ARGS",
            serde_json::to_string(bridge_args)?,
        );
    Ok(cmd)
}

/// clap consumes a `--` that directly follows the subcommand; put it back so that
/// `ui -- <nvim args>` is not parsed as bridge options.
fn restore_separator(
    args: &[String],
    raw: impl IntoIterator<Item = std::ffi::OsString>,
) -> Vec<String> {
    let mut raw = raw.into_iter().skip_while(|a| a != "ui").skip(1);
    let leading = raw.next().is_some_and(|a| a == "--");
    leading
        .then(|| "--".to_string())
        .into_iter()
        .chain(args.iter().cloned())
        .collect()
}

/// Entry point of the `ui` subcommand: `ui [bridge options] [-- nvim args]`.
pub fn run_ui(args: &[String]) -> anyhow::Result<()> {
    let args = restore_separator(args, std::env::args_os());
    let split = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let bridge_args = &args[..split];
    let nvim_args = args.get(split + 1..).unwrap_or_default();
    // Report bad options here rather than inside the editor.
    let parsed = BridgeArgs::parse_args(bridge_args).unwrap_or_else(|e| e.exit());
    if parsed.shell.is_some() {
        bail!("--shell belongs to `nvim-bridge`, not `ui`");
    }
    parsed.into_config()?;

    let runtime = extract_runtime(&default_cache_base()?)?;
    let exe = std::env::current_exe().context("failed to resolve current executable")?;
    let status = nvim_command(&runtime, &exe, bridge_args, nvim_args)?
        .status()
        .context("failed to start `nvim`; install Neovim 0.11+ and make sure it is on PATH")?;
    if !status.success() {
        bail!("nvim exited with {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leading_separator_is_restored() {
        let raw = |v: &[&str]| v.iter().map(Into::into).collect::<Vec<_>>();
        let args = vec!["--headless".to_string()];
        assert_eq!(
            restore_separator(&args, raw(&["bin", "ui", "--", "--headless"])),
            ["--", "--headless"]
        );
        assert_eq!(
            restore_separator(&args, raw(&["bin", "ui", "--headless"])),
            ["--headless"]
        );
    }

    #[test]
    fn hash_is_deterministic() {
        assert_eq!(bundle_hash(), bundle_hash());
        assert_eq!(bundle_hash().len(), 16);
    }

    #[test]
    fn extraction_writes_all_files_and_repairs_tampering() {
        let base = tempfile::tempdir().unwrap();
        let dir = extract_runtime(base.path()).unwrap();
        assert!(dir.ends_with(format!(
            "mini-harness/nvim-rt/{}-{}",
            env!("CARGO_PKG_VERSION"),
            bundle_hash()
        )));
        for (name, content) in RUNTIME_FILES {
            assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), content);
        }
        fs::write(dir.join("rpc.lua"), "evil").unwrap();
        assert_eq!(extract_runtime(base.path()).unwrap(), dir);
        assert_eq!(
            fs::read_to_string(dir.join("rpc.lua")).unwrap(),
            RUNTIME_FILES[1].1
        );
        // No stray temp files anywhere in the tree.
        fn count_files(dir: &Path) -> usize {
            fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .map(|p| if p.is_dir() { count_files(&p) } else { 1 })
                .sum()
        }
        assert_eq!(RUNTIME_FILES.len(), 14);
        assert_eq!(count_files(&dir), RUNTIME_FILES.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for sub in RUNTIME_DIRS {
                let mode = fs::metadata(dir.join(sub)).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o700, "{sub}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn directories_are_private_and_symlinks_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let base = tempfile::tempdir().unwrap();
        let loose = base.path().join(APPNAME);
        fs::create_dir(&loose).unwrap();
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
        let dir = extract_runtime(base.path()).unwrap();
        for d in [dir.as_path(), dir.parent().unwrap(), loose.as_path()] {
            assert_eq!(fs::metadata(d).unwrap().permissions().mode() & 0o777, 0o700);
        }
        let mode = fs::metadata(dir.join("init.lua"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        // A symlinked file is replaced without touching its target.
        let victim = base.path().join("victim");
        fs::write(&victim, "keep").unwrap();
        fs::remove_file(dir.join("diff.lua")).unwrap();
        symlink(&victim, dir.join("diff.lua")).unwrap();
        extract_runtime(base.path()).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        assert!(
            fs::symlink_metadata(dir.join("diff.lua"))
                .unwrap()
                .is_file()
        );

        let other = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        symlink(elsewhere.path(), other.path().join(APPNAME)).unwrap();
        assert!(extract_runtime(other.path()).is_err());
    }

    /// Loads the extracted runtime in a real headless Neovim; skipped if nvim is missing.
    #[test]
    fn headless_nvim_loads_runtime() {
        if Command::new("nvim").arg("--version").output().is_err() {
            eprintln!("nvim not installed; skipping");
            return;
        }
        let base = tempfile::tempdir().unwrap();
        let dir = extract_runtime(base.path()).unwrap();
        let check = "lua assert(vim.v.errmsg == '', vim.v.errmsg); \
                     assert(_G.mini_harness, 'init.lua did not finish'); \
                     io.stdout:write('MH-OK')";
        let out = nvim_command(
            &dir,
            Path::new("/nonexistent/mini-harness"),
            &[],
            &[
                "--headless".into(),
                "-c".into(),
                check.into(),
                "-c".into(),
                "qa!".into(),
            ],
        )
        .unwrap()
        .env("MINI_HARNESS_NO_BRIDGE", "1")
        // Keep the UI log out of the real user's state directory.
        .env("XDG_STATE_HOME", base.path())
        .output()
        .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("MH-OK"),
            "stderr: {stderr}"
        );
    }
}
