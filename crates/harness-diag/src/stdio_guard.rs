//! Keeps stray writes off the process's stdout/stderr by turning them into log events.
//!
//! Install the subscriber first (lines logged without one are lost), call [`take_stdout`] before
//! [`redirect_stdout_to_logger`], and do all of it before other threads start writing. Child
//! processes that inherit fd 1/2 write into the logger too. Output still in the pipe when the
//! process aborts or exits is not guaranteed to be logged.

use std::fs::{File, OpenOptions};
use std::io::{self, PipeReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use harness_core::fleet::redact::redact_secrets;

/// Longest line forwarded as one record; longer ones are split.
const MAX_LINE: usize = 8 * 1024;
/// Most bytes one process appends to the crash log.
const MAX_CRASH_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// Duplicates fd 1 (close-on-exec) so the caller keeps exclusive access to the real stdout.
pub fn take_stdout() -> io::Result<File> {
    // SAFETY: F_DUPFD_CLOEXEC takes an integer argument and touches no memory.
    let fd = unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by fcntl and is owned by nothing else.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Points fd 1 at a pipe whose lines are logged as `mh::stray_stdout` warnings.
pub fn redirect_stdout_to_logger() -> io::Result<()> {
    redirect(libc::STDOUT_FILENO, "mh-stray-stdout", |line| {
        tracing::warn!(target: "mh::stray_stdout", "{line}");
    })
}

/// Points fd 2 at a pipe whose lines are logged as `mh::stderr` warnings and, if `crash_log` is
/// given, appended (redacted) to that `0600` file.
pub fn redirect_stderr_to_logger(crash_log: Option<PathBuf>) -> io::Result<()> {
    let mut crash = crash_log.as_deref().map(open_crash_log).transpose()?;
    let mut written = 0u64;
    redirect(libc::STDERR_FILENO, "mh-stderr", move |line| {
        if let Some(ref mut file) = crash
            && written < MAX_CRASH_LOG_BYTES
        {
            let entry = format!("{}\n", redact_secrets(line));
            match file.write_all(entry.as_bytes()) {
                Ok(()) => written += entry.len() as u64,
                Err(err) => {
                    tracing::warn!(
                        target: "mh::stdio_guard",
                        error = %err,
                        "failed to write crash log; disabling further writes"
                    );
                    crash = None;
                }
            }
        }
        tracing::warn!(target: "mh::stderr", "{line}");
    })
}

/// Opens for append without following symlinks and forces mode `0600`.
fn open_crash_log(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "crash log `{}` is not a regular file (choose another path)",
            path.display()
        )));
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn redirect(
    target_fd: libc::c_int,
    thread_name: &str,
    sink: impl FnMut(&str) + Send + 'static,
) -> io::Result<()> {
    let (reader, writer) = io::pipe()?;
    // try_clone yields close-on-exec descriptors >= 3, even if a standard fd was closed.
    let (reader, writer) = (reader.try_clone()?, writer.try_clone()?);
    std::thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || forward_lines(reader, sink))?;
    // SAFETY: both descriptors are valid; dup2 atomically replaces `target_fd`.
    if unsafe { libc::dup2(writer.as_raw_fd(), target_fd) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Reads until every write end closes, passing bounded lines to `sink`.
fn forward_lines(mut reader: PipeReader, mut sink: impl FnMut(&str)) {
    let mut chunk = [0u8; 4096];
    let mut line = Vec::new();
    let mut in_private_key = false;
    let mut emit = |bytes: &[u8]| {
        let text = String::from_utf8_lossy(bytes);
        let text = text.trim_end_matches('\r');
        // Redaction is per record, so a multi-line private key has to be tracked here.
        if in_private_key {
            in_private_key = !text.contains("-----END");
            return;
        }
        if text.contains("-----BEGIN") && text.contains("PRIVATE KEY") {
            in_private_key = !text.contains("-----END");
            sink("[REDACTED]");
            return;
        }
        if !text.is_empty() {
            sink(text);
        }
    };
    loop {
        let read = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                tracing::warn!(
                    target: "mh::stdio_guard",
                    error = %err,
                    "stdio guard pipe read failed"
                );
                break;
            }
        };
        for &byte in &chunk[..read] {
            if byte == b'\n' {
                emit(&line);
                line.clear();
            } else {
                line.push(byte);
                if line.len() >= MAX_LINE {
                    emit(&line);
                    line.clear();
                }
            }
        }
    }
    emit(&line);
}
