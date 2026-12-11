//! Extracts the embedded Neovim runtime and launches an isolated `nvim`.

use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};

use crate::admin_http::{ADMIN_AUTH_FILE_ENV, ADMIN_TOKEN_ENV};
use crate::fleet::proto::random_hex_secure;
use crate::main_client::{MAIN_AUTH_FILE_ENV, MAIN_TOKEN_ENV, main_token_from_env};
use crate::nvim_bridge::BridgeArgs;
use crate::nvim_bridge::SCREEN_RECORDED_ENV;

pub const APPNAME: &str = "mini-harness";

/// Subdirectories of the runtime, parents first.
const RUNTIME_DIRS: [&str; 7] = [
    "dashboard",
    "picker",
    "lua",
    "lua/mini_harness",
    "lua/volt",
    "lua/volt/ui",
    "lua/volt/ui/graphs",
];

const RUNTIME_FILES: [(&str, &str); 50] = [
    ("init.lua", include_str!("../nvim/init.lua")),
    ("rpc.lua", include_str!("../nvim/rpc.lua")),
    ("safe.lua", include_str!("../nvim/safe.lua")),
    ("store.lua", include_str!("../nvim/store.lua")),
    ("panels.lua", include_str!("../nvim/panels.lua")),
    ("diff.lua", include_str!("../nvim/diff.lua")),
    ("chat.lua", include_str!("../nvim/chat.lua")),
    ("file_link.lua", include_str!("../nvim/file_link.lua")),
    ("prompt.lua", include_str!("../nvim/prompt.lua")),
    ("picker.lua", include_str!("../nvim/picker.lua")),
    ("picker/init.lua", include_str!("../nvim/picker/init.lua")),
    ("picker/model.lua", include_str!("../nvim/picker/model.lua")),
    (
        "picker/render.lua",
        include_str!("../nvim/picker/render.lua"),
    ),
    ("picker/keys.lua", include_str!("../nvim/picker/keys.lua")),
    (
        "picker/preview.lua",
        include_str!("../nvim/picker/preview.lua"),
    ),
    ("float_term.lua", include_str!("../nvim/float_term.lua")),
    ("palette.lua", include_str!("../nvim/palette.lua")),
    ("debug.lua", include_str!("../nvim/debug.lua")),
    ("sidebar.lua", include_str!("../nvim/sidebar.lua")),
    ("cast.lua", include_str!("../nvim/cast.lua")),
    ("shell.lua", include_str!("../nvim/shell.lua")),
    ("health.lua", include_str!("../nvim/health.lua")),
    ("logger.lua", include_str!("../nvim/logger.lua")),
    (
        "volt_dashboard.lua",
        include_str!("../nvim/volt_dashboard.lua"),
    ),
    (
        "dashboard/util.lua",
        include_str!("../nvim/dashboard/util.lua"),
    ),
    (
        "dashboard/fleet.lua",
        include_str!("../nvim/dashboard/fleet.lua"),
    ),
    (
        "dashboard/main.lua",
        include_str!("../nvim/dashboard/main.lua"),
    ),
    (
        "dashboard/accounts.lua",
        include_str!("../nvim/dashboard/accounts.lua"),
    ),
    (
        "dashboard/security.lua",
        include_str!("../nvim/dashboard/security.lua"),
    ),
    (
        "dashboard/menu.lua",
        include_str!("../nvim/dashboard/menu.lua"),
    ),
    (
        "dashboard/settings.lua",
        include_str!("../nvim/dashboard/settings.lua"),
    ),
    (
        "dashboard/settings_model.lua",
        include_str!("../nvim/dashboard/settings_model.lua"),
    ),
    (
        "lua/mini_harness/health.lua",
        include_str!("../nvim/lua/mini_harness/health.lua"),
    ),
    (
        "lua/volt/color.lua",
        include_str!("../nvim/lua/volt/color.lua"),
    ),
    (
        "lua/volt/draw.lua",
        include_str!("../nvim/lua/volt/draw.lua"),
    ),
    (
        "lua/volt/events.lua",
        include_str!("../nvim/lua/volt/events.lua"),
    ),
    (
        "lua/volt/highlights.lua",
        include_str!("../nvim/lua/volt/highlights.lua"),
    ),
    (
        "lua/volt/init.lua",
        include_str!("../nvim/lua/volt/init.lua"),
    ),
    (
        "lua/volt/state.lua",
        include_str!("../nvim/lua/volt/state.lua"),
    ),
    (
        "lua/volt/utils.lua",
        include_str!("../nvim/lua/volt/utils.lua"),
    ),
    (
        "lua/volt/ui/components.lua",
        include_str!("../nvim/lua/volt/ui/components.lua"),
    ),
    (
        "lua/volt/ui/grid_col.lua",
        include_str!("../nvim/lua/volt/ui/grid_col.lua"),
    ),
    (
        "lua/volt/ui/init.lua",
        include_str!("../nvim/lua/volt/ui/init.lua"),
    ),
    (
        "lua/volt/ui/slider.lua",
        include_str!("../nvim/lua/volt/ui/slider.lua"),
    ),
    (
        "lua/volt/ui/table.lua",
        include_str!("../nvim/lua/volt/ui/table.lua"),
    ),
    (
        "lua/volt/ui/tabs.lua",
        include_str!("../nvim/lua/volt/ui/tabs.lua"),
    ),
    (
        "lua/volt/ui/graphs/bar.lua",
        include_str!("../nvim/lua/volt/ui/graphs/bar.lua"),
    ),
    (
        "lua/volt/ui/graphs/dot.lua",
        include_str!("../nvim/lua/volt/ui/graphs/dot.lua"),
    ),
    (
        "lua/volt/ui/graphs/init.lua",
        include_str!("../nvim/lua/volt/ui/graphs/init.lua"),
    ),
    (
        "lua/volt/ui/graphs/utils.lua",
        include_str!("../nvim/lua/volt/ui/graphs/utils.lua"),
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

/// Ephemeral `0o600` file holding an admin Bearer token for `nvim-bridge`.
/// Deleted on drop in case the child exits before consuming it.
pub struct TempAuthFile {
    path: PathBuf,
}

impl TempAuthFile {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempAuthFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Writes `token` into an exclusive (`O_EXCL`), `0o600` file inside `dir` (which is forced
/// `0o700`) named `admin_tok_<pid>_<rand>`.
pub fn write_ephemeral_admin_token(dir: &Path, token: &str) -> anyhow::Result<TempAuthFile> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        bail!("admin token is empty");
    }
    private_dir(dir)?;
    let name = format!("admin_tok_{}_{}", std::process::id(), random_hex_secure(8)?);
    let path = dir.join(name);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts
        .open(&path)
        .with_context(|| format!("failed to create admin auth file {}", path.display()))?;
    let res = (|| -> std::io::Result<()> {
        file.write_all(trimmed.as_bytes())?;
        file.sync_all()
    })();
    if let Err(err) = res {
        let _ = fs::remove_file(&path);
        return Err(err)
            .with_context(|| format!("failed to write admin auth file {}", path.display()));
    }
    Ok(TempAuthFile { path })
}

/// Builds the `nvim` invocation. `--clean` keeps user config and plugins out.
/// Always strips `MINI_HARNESS_ADMIN_TOKEN` from `nvim`'s environment so Lua never sees it.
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
        )
        .env_remove(ADMIN_TOKEN_ENV)
        .env_remove(MAIN_TOKEN_ENV)
        .env_remove(SCREEN_RECORDED_ENV);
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum DebugCinemaTarget {
    Default,
    Explicit(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedUiArgs {
    debug_cinema: Option<DebugCinemaTarget>,
    bridge_args: Vec<String>,
    nvim_args: Vec<String>,
}

/// Splits `ui` arguments at `--`, extracting `--debug-cinema` / `--debug-cinema=<path>`
/// before `--` so `nvim-bridge` does not reject an unknown flag.
fn parse_ui_args(args: &[String]) -> anyhow::Result<ParsedUiArgs> {
    let split = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let raw_bridge_args = &args[..split];
    let nvim_args = args.get(split + 1..).unwrap_or_default().to_vec();

    let mut debug_cinema = None;
    let mut bridge_args = Vec::with_capacity(raw_bridge_args.len());
    for arg in raw_bridge_args {
        if arg == "--debug-cinema" {
            debug_cinema = Some(DebugCinemaTarget::Default);
        } else if let Some(path) = arg.strip_prefix("--debug-cinema=") {
            if path.is_empty() {
                bail!("--debug-cinema= requires a non-empty path");
            }
            debug_cinema = Some(DebugCinemaTarget::Explicit(PathBuf::from(path)));
        } else {
            bridge_args.push(arg.clone());
        }
    }

    Ok(ParsedUiArgs {
        debug_cinema,
        bridge_args,
        nvim_args,
    })
}

#[cfg(unix)]
fn unix_secs_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(any(unix, test))]
fn default_cinema_path_from(
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
    unix_secs: u64,
) -> anyhow::Result<PathBuf> {
    let filename = format!("debug-cinema-{unix_secs}.cast");
    if let Some(dir) = xdg_state_home.map(PathBuf::from)
        && dir.is_absolute()
    {
        return Ok(dir.join("mini_harness").join(filename));
    }
    let home = home
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .context("neither XDG_STATE_HOME nor HOME is set; set one or pass --debug-cinema=<path>")?;
    Ok(home.join(".mini_harness").join("logs").join(filename))
}

#[cfg(unix)]
fn resolve_cinema_path(target: &DebugCinemaTarget) -> anyhow::Result<PathBuf> {
    match target {
        DebugCinemaTarget::Default => {
            let path = default_cinema_path_from(
                std::env::var_os("XDG_STATE_HOME").as_deref(),
                std::env::var_os("HOME").as_deref(),
                unix_secs_now(),
            )?;
            if let Some(parent) = path.parent() {
                if parent.file_name().is_some_and(|n| n == "logs") {
                    if let Some(mh_dir) = parent.parent() {
                        private_dir(mh_dir)?;
                    }
                    private_dir(parent)?;
                } else {
                    if let Some(xdg_base) = parent.parent() {
                        fs::create_dir_all(xdg_base)
                            .with_context(|| format!("cannot create {}", xdg_base.display()))?;
                    }
                    private_dir(parent)?;
                }
            }
            Ok(path)
        }
        DebugCinemaTarget::Explicit(path) => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                let mut builder = fs::DirBuilder::new();
                builder.recursive(true);
                std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
                builder.create(parent).with_context(|| {
                    format!("cannot create parent directory {}", parent.display())
                })?;
            }
            Ok(path.clone())
        }
    }
}

#[cfg(unix)]
mod cinema {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::{BufWriter, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::time::Instant;

    use anyhow::Context;
    use harness_core::cast::{
        CastEventKind, CastHeader, CastWriter, DEFAULT_MAX_CAST_BYTES, Utf8ChunkDecoder,
        round_elapsed,
    };

    static WINCH_NOTIFY_FD: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn handle_sigwinch(_sig: libc::c_int) {
        let fd = WINCH_NOTIFY_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let byte = [1u8; 1];
            // SAFETY: write(2) is async-signal-safe and fd is non-blocking.
            unsafe {
                libc::write(fd, byte.as_ptr().cast(), 1);
            }
        }
    }

    fn cvt(rc: libc::c_int) -> std::io::Result<libc::c_int> {
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(rc)
        }
    }

    fn set_cloexec(fd: RawFd) -> std::io::Result<()> {
        // SAFETY: fd is an open descriptor.
        let flags = cvt(unsafe { libc::fcntl(fd, libc::F_GETFD) })?;
        cvt(unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) })?;
        Ok(())
    }

    fn set_nonblock(fd: RawFd) -> std::io::Result<()> {
        // SAFETY: fd is an open descriptor.
        let flags = cvt(unsafe { libc::fcntl(fd, libc::F_GETFL) })?;
        cvt(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
        Ok(())
    }

    fn write_all_fd(fd: RawFd, data: &[u8]) -> std::io::Result<()> {
        let mut written = 0;
        while written < data.len() {
            // SAFETY: data slice is valid and fd is open.
            let n =
                unsafe { libc::write(fd, data[written..].as_ptr().cast(), data.len() - written) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "write returned zero bytes",
                ));
            }
            written += n as usize;
        }
        Ok(())
    }

    fn query_terminal_size() -> libc::winsize {
        for fd in [libc::STDOUT_FILENO, libc::STDIN_FILENO, libc::STDERR_FILENO] {
            // SAFETY: zeroed winsize is overwritten by TIOCGWINSZ on success.
            let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
            #[allow(clippy::useless_conversion)]
            let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ.into(), &mut ws) };
            if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
                return ws;
            }
        }
        libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }

    struct RawModeGuard {
        fd: RawFd,
        orig: Option<libc::termios>,
    }

    impl RawModeGuard {
        fn enter(fd: RawFd) -> Self {
            // SAFETY: zeroed termios is overwritten by tcgetattr on success.
            let mut orig: libc::termios = unsafe { std::mem::zeroed() };
            if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
                return Self { fd, orig: None };
            }
            let mut raw = orig;
            // SAFETY: raw is a valid termios struct.
            unsafe {
                libc::cfmakeraw(&mut raw);
                if libc::tcsetattr(fd, libc::TCSANOW, &raw) != 0 {
                    return Self { fd, orig: None };
                }
            }
            Self {
                fd,
                orig: Some(orig),
            }
        }

        fn restore(&mut self) {
            if let Some(orig) = self.orig.take() {
                // SAFETY: orig was obtained from tcgetattr on fd.
                unsafe {
                    libc::tcsetattr(self.fd, libc::TCSANOW, &orig);
                }
            }
        }
    }

    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            self.restore();
        }
    }

    struct SigwinchGuard {
        read_fd: Option<OwnedFd>,
        _write_fd: Option<OwnedFd>,
        old_action: Option<libc::sigaction>,
    }

    impl SigwinchGuard {
        fn empty() -> Self {
            Self {
                read_fd: None,
                _write_fd: None,
                old_action: None,
            }
        }

        fn install() -> Self {
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: fds points to a 2-element array.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Self::empty();
            }
            // SAFETY: pipe succeeded so both descriptors are owned by us.
            let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
            for fd in [read_fd.as_raw_fd(), write_fd.as_raw_fd()] {
                if set_cloexec(fd).is_err() || set_nonblock(fd).is_err() {
                    return Self::empty();
                }
            }
            if WINCH_NOTIFY_FD
                .compare_exchange(-1, write_fd.as_raw_fd(), Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return Self::empty();
            }
            // SAFETY: zeroed sigaction is initialized before calling sigaction(2).
            let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
            sa.sa_sigaction = handle_sigwinch as *const () as libc::sighandler_t;
            sa.sa_flags = libc::SA_RESTART;
            // SAFETY: sa.sa_mask is a valid sigset_t.
            unsafe { libc::sigemptyset(&mut sa.sa_mask) };
            let mut old_action: libc::sigaction = unsafe { std::mem::zeroed() };
            if unsafe { libc::sigaction(libc::SIGWINCH, &sa, &mut old_action) } != 0 {
                WINCH_NOTIFY_FD.store(-1, Ordering::SeqCst);
                return Self::empty();
            }
            Self {
                read_fd: Some(read_fd),
                _write_fd: Some(write_fd),
                old_action: Some(old_action),
            }
        }

        fn read_fd(&self) -> Option<RawFd> {
            self.read_fd.as_ref().map(AsRawFd::as_raw_fd)
        }
    }

    impl Drop for SigwinchGuard {
        fn drop(&mut self) {
            WINCH_NOTIFY_FD.store(-1, Ordering::SeqCst);
            if let Some(old) = self.old_action.take() {
                // SAFETY: old was populated by sigaction(2).
                unsafe {
                    libc::sigaction(libc::SIGWINCH, &old, std::ptr::null_mut());
                }
            }
        }
    }

    /// Runs `cmd` inside a fresh PTY, relaying terminal I/O and recording an asciinema v2 `.cast`.
    pub(super) fn record_pty_command(
        mut cmd: Command,
        cast_path: &Path,
        forward_stdin: bool,
        mut stdout_sink: impl Write,
    ) -> anyhow::Result<ExitStatus> {
        let initial_ws = query_terminal_size();
        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        // SAFETY: out-pointers and initial_ws are valid; name/termios may be null.
        cvt(unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null(),
                &initial_ws,
            )
        })
        .context("openpty failed")?;
        // SAFETY: openpty succeeded, so both descriptors are owned by us.
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
        set_cloexec(master.as_raw_fd()).context("failed to set PTY master CLOEXEC")?;
        set_cloexec(slave.as_raw_fd()).context("failed to set PTY slave CLOEXEC")?;

        let mut opts = fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true).mode(0o600);
        let file = opts.open(cast_path).with_context(|| {
            format!("failed to create debug cinema file {}", cast_path.display())
        })?;
        fs::set_permissions(cast_path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to set permissions on {}", cast_path.display()))?;

        let mut header = CastHeader::new(initial_ws.ws_col.max(1), initial_ws.ws_row.max(1));
        header.timestamp = Some(super::unix_secs_now());
        if let Ok(term) = std::env::var("TERM")
            && !term.is_empty()
        {
            header.env = Some(BTreeMap::from([("TERM".into(), term)]));
        }
        let mut writer = CastWriter::new(BufWriter::new(file), &header, DEFAULT_MAX_CAST_BYTES)
            .context("failed to write asciicast header")?;

        let slave_in = slave
            .try_clone()
            .context("failed to duplicate PTY slave for stdin")?;
        let slave_out = slave
            .try_clone()
            .context("failed to duplicate PTY slave for stdout")?;
        cmd.stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave));
        // SAFETY: only async-signal-safe syscalls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                #[allow(clippy::useless_conversion)]
                if libc::ioctl(0, libc::TIOCSCTTY.into(), 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child = cmd
            .spawn()
            .context("failed to spawn child process on PTY")?;
        // Drop parent copies of the slave fd so master sees EOF/POLLHUP when the child exits.
        drop(cmd);

        let mut raw_guard = forward_stdin.then(|| RawModeGuard::enter(libc::STDIN_FILENO));
        let sigwinch = if forward_stdin {
            SigwinchGuard::install()
        } else {
            SigwinchGuard::empty()
        };

        let start = Instant::now();
        let mut output_decoder = Utf8ChunkDecoder::new();
        let mut input_decoder = Utf8ChunkDecoder::new();
        let mut last_size = (initial_ws.ws_col, initial_ws.ws_row);
        let mut stdin_open = forward_stdin;
        let mut buf = [0u8; 8192];

        loop {
            let mut fds = Vec::with_capacity(3);
            let master_idx = 0;
            fds.push(libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            let stdin_idx = if stdin_open {
                let idx = fds.len();
                fds.push(libc::pollfd {
                    fd: libc::STDIN_FILENO,
                    events: libc::POLLIN,
                    revents: 0,
                });
                Some(idx)
            } else {
                None
            };
            let winch_idx = sigwinch.read_fd().map(|fd| {
                let idx = fds.len();
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                idx
            });

            // SAFETY: fds points to a valid slice of pollfd structs.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
            if ready < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err).context("poll failed in debug cinema PTY loop");
            }

            if let Some(idx) = winch_idx
                && fds[idx].revents & libc::POLLIN != 0
            {
                let mut drain = [0u8; 64];
                // SAFETY: drain buffer is valid and winch pipe fd is open and non-blocking.
                while unsafe { libc::read(fds[idx].fd, drain.as_mut_ptr().cast(), drain.len()) } > 0
                {
                }
                let ws = query_terminal_size();
                #[allow(clippy::useless_conversion)]
                // SAFETY: master is an open PTY master fd and ws is a valid winsize.
                let _ = unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ.into(), &ws) };
                if (ws.ws_col, ws.ws_row) != last_size && ws.ws_col > 0 && ws.ws_row > 0 {
                    last_size = (ws.ws_col, ws.ws_row);
                    writer.write_event(
                        round_elapsed(start.elapsed()),
                        CastEventKind::Resize,
                        &format!("{}x{}", ws.ws_col, ws.ws_row),
                    );
                    writer.flush();
                }
            }

            if let Some(idx) = stdin_idx {
                let revents = fds[idx].revents;
                if revents & libc::POLLIN != 0 {
                    // SAFETY: buf is valid and STDIN_FILENO is open.
                    let n = unsafe {
                        libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len())
                    };
                    if n > 0 {
                        let chunk = &buf[..n as usize];
                        if write_all_fd(master.as_raw_fd(), chunk).is_err() {
                            stdin_open = false;
                        } else {
                            let text = input_decoder.push(chunk);
                            if !text.is_empty() {
                                writer.write_event(
                                    round_elapsed(start.elapsed()),
                                    CastEventKind::Input,
                                    &text,
                                );
                                writer.flush();
                            }
                        }
                    } else if n == 0 {
                        stdin_open = false;
                    } else {
                        let err = std::io::Error::last_os_error();
                        if err.kind() != std::io::ErrorKind::Interrupted {
                            stdin_open = false;
                        }
                    }
                } else if revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    stdin_open = false;
                }
            }

            let master_revents = fds[master_idx].revents;
            if master_revents & libc::POLLIN != 0 {
                // SAFETY: buf is valid and master is an open PTY descriptor.
                let n =
                    unsafe { libc::read(master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    let chunk = &buf[..n as usize];
                    let _ = stdout_sink.write_all(chunk);
                    let _ = stdout_sink.flush();
                    let text = output_decoder.push(chunk);
                    if !text.is_empty() {
                        writer.write_event(
                            round_elapsed(start.elapsed()),
                            CastEventKind::Output,
                            &text,
                        );
                        writer.flush();
                    }
                } else if n == 0 {
                    break;
                } else {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    if err.raw_os_error() == Some(libc::EIO) {
                        break;
                    }
                    return Err(err).context("PTY master read failed");
                }
            } else if master_revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                break;
            }
        }

        let in_tail = input_decoder.finish();
        if !in_tail.is_empty() {
            writer.write_event(
                round_elapsed(start.elapsed()),
                CastEventKind::Input,
                &in_tail,
            );
        }
        let out_tail = output_decoder.finish();
        if !out_tail.is_empty() {
            writer.write_event(
                round_elapsed(start.elapsed()),
                CastEventKind::Output,
                &out_tail,
            );
        }
        writer.flush();

        drop(sigwinch);
        if let Some(guard) = raw_guard.as_mut() {
            guard.restore();
        }
        drop(raw_guard);

        child.wait().context("failed to wait for child process")
    }
}

const UI_USAGE: &str = "\
Usage: mini_harness ui [BRIDGE_OPTIONS] [--debug-cinema[=PATH]] [-- NVIM_ARGS...]

Launch the Neovim UI backed by the harness bridge.

Options:
  --main <PATH>          Main workspace/project to open
  --connect <HOST[:PORT]>  Connect to a running server
  --admin-url <URL>      Admin HTTP API base URL
  --tls-ca <PATH>        CA certificate for TLS connections
  --debug-cinema[=PATH]  Record a terminal cast (default path under XDG state/logs)
  -h, --help             Print this help and exit

Arguments after `--` are passed through to Neovim.
";

/// `true` when `-h` / `--help` appears before the `--` separator.
fn ui_help_requested(args: &[String]) -> bool {
    args.iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| a == "-h" || a == "--help")
}

/// Entry point of the `ui` subcommand: `ui [bridge options] [-- nvim args]`.
pub fn run_ui(args: &[String]) -> anyhow::Result<()> {
    let args = restore_separator(args, std::env::args_os());
    if ui_help_requested(&args) {
        print!("{UI_USAGE}");
        return Ok(());
    }
    let parsed_ui = parse_ui_args(&args)?;
    // Report bad options here rather than inside the editor.
    let parsed = BridgeArgs::parse_args(&parsed_ui.bridge_args).unwrap_or_else(|e| e.exit());
    if parsed.shell.is_some() {
        bail!("--shell belongs to `nvim-bridge`, not `ui`");
    }
    parsed.validate_for_launch()?;

    let cache_base = default_cache_base()?;
    let runtime = extract_runtime(&cache_base)?;
    let exe = std::env::current_exe().context("failed to resolve current executable")?;
    let mut cmd = nvim_command(&runtime, &exe, &parsed_ui.bridge_args, &parsed_ui.nvim_args)?;

    // Hand the admin Bearer token to `nvim-bridge` via a 0600 ephemeral file rather than
    // argv or `MINI_HARNESS_ADMIN_TOKEN` (which `nvim_command` strips from nvim's env).
    let _admin_auth_file = match std::env::var(ADMIN_TOKEN_ENV) {
        Ok(tok) if !tok.trim().is_empty() => {
            let auth_dir = cache_base.join(APPNAME);
            let file = write_ephemeral_admin_token(&auth_dir, &tok)?;
            cmd.env(ADMIN_AUTH_FILE_ENV, file.path());
            Some(file)
        }
        _ => None,
    };

    // The same handoff for the `main` token used by `--main`.
    let _main_auth_file = match parsed.main {
        Some(_) => {
            let token = main_token_from_env()
                .with_context(|| format!("--main needs a `main` token in {MAIN_TOKEN_ENV}"))?;
            let file = write_ephemeral_admin_token(&cache_base.join(APPNAME), &token)?;
            cmd.env(MAIN_AUTH_FILE_ENV, file.path());
            Some(file)
        }
        None => None,
    };
    if parsed_ui.debug_cinema.is_some() {
        cmd.env(SCREEN_RECORDED_ENV, "1");
    }

    let status = match parsed_ui.debug_cinema {
        None => cmd
            .status()
            .context("failed to start `nvim`; install Neovim 0.11+ and make sure it is on PATH")?,
        Some(target) => {
            #[cfg(not(unix))]
            {
                let _ = (target, &mut cmd);
                bail!("--debug-cinema requires Unix PTY support");
            }
            #[cfg(unix)]
            {
                let cast_path = resolve_cinema_path(&target)?;
                let status = cinema::record_pty_command(cmd, &cast_path, true, std::io::stdout())
                    .context(
                        "failed to start `nvim` with --debug-cinema; install Neovim 0.11+ and make sure it is on PATH",
                    )?;
                eprintln!(
                    "mini_harness: debug cinema saved to {}",
                    cast_path.display()
                );
                status
            }
        }
    };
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
        assert_eq!(RUNTIME_FILES.len(), 50);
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
                     assert(require('volt'), 'volt did not load'); \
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

    #[test]
    fn parses_and_strips_debug_cinema_flags() {
        let bare = parse_ui_args(&[
            "--backend".into(),
            "codex".into(),
            "--debug-cinema".into(),
            "--model".into(),
            "gpt-5".into(),
            "--".into(),
            "--headless".into(),
            "-c".into(),
            "qa!".into(),
        ])
        .unwrap();
        assert_eq!(bare.debug_cinema, Some(DebugCinemaTarget::Default));
        assert_eq!(bare.bridge_args, ["--backend", "codex", "--model", "gpt-5"]);
        assert_eq!(bare.nvim_args, ["--headless", "-c", "qa!"]);

        let explicit = parse_ui_args(&[
            "--debug-cinema=/tmp/foo.cast".into(),
            "--backend".into(),
            "claude".into(),
            "--model".into(),
            "sonnet".into(),
            "--".into(),
            "-u".into(),
            "NONE".into(),
        ])
        .unwrap();
        assert_eq!(
            explicit.debug_cinema,
            Some(DebugCinemaTarget::Explicit(PathBuf::from("/tmp/foo.cast")))
        );
        assert_eq!(
            explicit.bridge_args,
            ["--backend", "claude", "--model", "sonnet"]
        );
        assert_eq!(explicit.nvim_args, ["-u", "NONE"]);

        // Flags after `--` belong to nvim and must not be stripped.
        let after_sep = parse_ui_args(&[
            "--backend".into(),
            "codex".into(),
            "--".into(),
            "--debug-cinema".into(),
        ])
        .unwrap();
        assert_eq!(after_sep.debug_cinema, None);
        assert_eq!(after_sep.bridge_args, ["--backend", "codex"]);
        assert_eq!(after_sep.nvim_args, ["--debug-cinema"]);

        assert!(parse_ui_args(&["--debug-cinema=".into()]).is_err());
    }

    #[test]
    fn default_cinema_path_prefers_xdg_state_home_else_home_logs() {
        assert_eq!(
            default_cinema_path_from(
                Some(OsStr::new("/tmp/xdg-state")),
                Some(OsStr::new("/home/user")),
                1_700_000_000,
            )
            .unwrap(),
            PathBuf::from("/tmp/xdg-state/mini_harness/debug-cinema-1700000000.cast")
        );
        assert_eq!(
            default_cinema_path_from(None, Some(OsStr::new("/home/user")), 1_700_000_000).unwrap(),
            PathBuf::from("/home/user/.mini_harness/logs/debug-cinema-1700000000.cast")
        );
        assert_eq!(
            default_cinema_path_from(
                Some(OsStr::new("relative/state")),
                Some(OsStr::new("/home/user")),
                42,
            )
            .unwrap(),
            PathBuf::from("/home/user/.mini_harness/logs/debug-cinema-42.cast")
        );
    }

    #[cfg(unix)]
    #[test]
    fn pty_recorder_writes_valid_v2_cast_with_0600_perms() {
        use harness_core::cast::{CastEventKind, CastLimits, CastReader};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let cast_path = dir.path().join("debug.cast");
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("printf hi_cinema");

        let status = cinema::record_pty_command(cmd, &cast_path, false, std::io::sink()).unwrap();
        assert!(status.success(), "exit status: {status}");

        let mode = fs::metadata(&cast_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let data = fs::read(&cast_path).unwrap();
        let mut reader = CastReader::new(data.as_slice(), CastLimits::default()).unwrap();
        assert_eq!(reader.header().version, 2);

        let output: String = reader
            .by_ref()
            .map(Result::unwrap)
            .filter(|e| e.kind == CastEventKind::Output)
            .map(|e| e.data)
            .collect();
        assert!(output.contains("hi_cinema"), "output was: {output:?}");
    }

    #[test]
    fn ui_args_forward_toolset_and_tools_to_bridge() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = dir.path().to_string_lossy().into_owned();

        let parsed_ui = parse_ui_args(&[
            "--cwd".into(),
            cwd.clone(),
            "--toolset".into(),
            "read-only".into(),
            "--".into(),
            "--headless".into(),
        ])
        .unwrap();
        assert_eq!(
            parsed_ui.bridge_args,
            ["--cwd", &cwd, "--toolset", "read-only"]
        );
        let bridge = BridgeArgs::parse_args(&parsed_ui.bridge_args).unwrap();
        let cfg = bridge.into_config().unwrap();
        assert_eq!(
            cfg.session.unwrap().config.allowed_tools,
            Some(vec!["ls".into(), "read".into(), "search".into()])
        );

        let parsed_ui = parse_ui_args(&[
            "--cwd".into(),
            cwd.clone(),
            "--tools".into(),
            "workspace-read,exec".into(),
        ])
        .unwrap();
        assert_eq!(
            parsed_ui.bridge_args,
            ["--cwd", &cwd, "--tools", "workspace-read,exec"]
        );
        let bridge = BridgeArgs::parse_args(&parsed_ui.bridge_args).unwrap();
        let cfg = bridge.into_config().unwrap();
        assert_eq!(
            cfg.session.unwrap().config.allowed_tools,
            Some(vec![
                "ls".into(),
                "read".into(),
                "shell".into(),
                "search".into(),
            ])
        );
    }

    #[test]
    fn admin_token_hygiene_and_flags() {
        // BridgeArgs must NEVER accept --admin-token on argv.
        assert!(
            BridgeArgs::parse_args(&[
                "--admin-url".into(),
                "http://127.0.0.1:8080".into(),
                "--admin-token".into(),
                "secret".into(),
            ])
            .is_err()
        );

        let parsed_ui = parse_ui_args(&[
            "--admin-url".into(),
            "https://127.0.0.1:8443".into(),
            "--tls-ca".into(),
            "/tmp/ca.pem".into(),
            "--tls-server-name".into(),
            "admin.local".into(),
            "--admin-insecure".into(),
            "--no-connect".into(),
        ])
        .unwrap();
        let bridge = BridgeArgs::parse_args(&parsed_ui.bridge_args).unwrap();
        bridge.validate_for_launch().unwrap();
        assert_eq!(bridge.admin_url.as_deref(), Some("https://127.0.0.1:8443"));
        assert_eq!(bridge.tls_ca, Some(PathBuf::from("/tmp/ca.pem")));
        assert_eq!(bridge.tls_server_name.as_deref(), Some("admin.local"));
        assert!(bridge.admin_insecure);

        // Ephemeral auth file has 0o600 permissions inside a 0o700 dir and is removed on Drop.
        let dir = tempfile::tempdir().unwrap();
        let auth_dir = dir.path().join("priv");
        let auth_path = {
            let tmp = write_ephemeral_admin_token(&auth_dir, "mh_adm_TOP_SECRET").unwrap();
            let path = tmp.path().to_path_buf();
            assert!(
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("admin_tok_")
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), "mh_adm_TOP_SECRET");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(&auth_dir).unwrap().permissions().mode() & 0o777,
                    0o700
                );
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
            path
        };
        assert!(!auth_path.exists(), "TempAuthFile must unlink on Drop");

        // nvim_command strips MINI_HARNESS_ADMIN_TOKEN and keeps bridge_args free of tokens.
        let rt = extract_runtime(dir.path()).unwrap();
        let cmd = nvim_command(
            &rt,
            Path::new("/bin/mini_harness"),
            &parsed_ui.bridge_args,
            &[],
        )
        .unwrap();
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(OsStr::new(ADMIN_TOKEN_ENV)),
            Some(&None),
            "nvim_command must explicitly remove MINI_HARNESS_ADMIN_TOKEN"
        );
        let bridge_args_env = envs
            .get(OsStr::new("MINI_HARNESS_BRIDGE_ARGS"))
            .and_then(|v| *v)
            .unwrap()
            .to_string_lossy();
        assert!(!bridge_args_env.contains("TOP_SECRET"));
        for name in [MAIN_TOKEN_ENV, SCREEN_RECORDED_ENV] {
            assert_eq!(envs.get(OsStr::new(name)), Some(&None), "{name}");
        }
    }

    #[test]
    fn remote_and_main_flags() {
        let parse = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(ToString::to_string).collect();
            BridgeArgs::parse_args(&args)
        };
        let remote = parse(&["--connect", "host", "--tls", "--tls-insecure"]).unwrap();
        assert_eq!(remote.connect.as_deref(), Some("host"));
        assert!(remote.tls && remote.tls_insecure);
        assert!(parse(&["--connect", "a", "--server", "b"]).is_err());
        assert!(parse(&["--connect", "a", "--no-connect"]).is_err());
        // A CA for the remote connection must not break a plain-HTTP admin URL.
        parse(&[
            "--connect",
            "host",
            "--tls-ca",
            "/tmp/ca.pem",
            "--admin-url",
            "http://127.0.0.1:8080",
        ])
        .unwrap()
        .validate_for_launch()
        .unwrap();
        assert_eq!(
            parse(&["--main", "host"]).unwrap().main.as_deref(),
            Some("host")
        );
        assert!(parse(&["--main", "host", "--main-token", "x"]).is_err());
    }
}
