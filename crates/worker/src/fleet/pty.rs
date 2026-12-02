//! Pseudo-terminal process for remote interactive shells (Faz 2b, feature `shell-pty`).
//!
//! The shell runs under the same sandbox policy as the `shell` tool (see
//! [`crate::tools::shell::build_interactive_shell_command`]): bwrap on confined workers (fail
//! closed when bwrap is missing), with a cleared environment. The spawned process (bwrap or the
//! shell itself) becomes a session leader with the PTY slave as its controlling terminal
//! (`setsid` + `TIOCSCTTY` in `pre_exec`; bwrap's `--new-session` is deliberately not used since
//! it would detach the controlling terminal). Closing kills the whole process group.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::Stdio;

use anyhow::{Context, bail};
use tokio::io::unix::AsyncFd;
use tokio::process::Child;

use crate::tools::WorkspaceGuard;
use crate::tools::shell::build_interactive_shell_command;

/// A running shell attached to a PTY master.
pub struct PtyProcess {
    master: AsyncFd<OwnedFd>,
    child: Child,
    /// Process group id (= pid of the session leader).
    pgid: i32,
    /// Sandbox description (`bwrap (net=off)`, `off`, ...).
    pub sandbox: &'static str,
    /// Leader reaped and session cleaned up: the pid may be reused, never signal it again.
    reaped: bool,
}

fn cvt(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows.clamp(1, 1000),
        ws_col: cols.clamp(1, 1000),
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on an fd we own.
    let flags = cvt(unsafe { libc::fcntl(fd, libc::F_GETFD) })?;
    cvt(unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) })?;
    Ok(())
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on an fd we own.
    let flags = cvt(unsafe { libc::fcntl(fd, libc::F_GETFL) })?;
    cvt(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
    Ok(())
}

/// SIGKILLs every process whose session id is `sid` (job-control shells move background
/// jobs into their own process groups, so `killpg` alone is not enough). Linux only; elsewhere
/// only the leader's process group is killed.
fn kill_session(sid: i32) {
    // SAFETY: signalling our own child's process group.
    unsafe {
        libc::killpg(sid, libc::SIGKILL);
    }
    #[cfg(target_os = "linux")]
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<i32>().ok())
            else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            // Fields after the parenthesised comm: state ppid pgrp session ...
            let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else {
                continue;
            };
            let session = rest
                .split_whitespace()
                .nth(3)
                .and_then(|v| v.parse::<i32>().ok());
            if session == Some(sid) {
                // SAFETY: the process belongs to the session we created.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

impl PtyProcess {
    /// Spawns the sandboxed interactive shell on a new PTY of `cols` x `rows`.
    pub async fn spawn(guard: &WorkspaceGuard, cols: u16, rows: u16) -> anyhow::Result<Self> {
        let Some((mut cmd, sandbox)) = build_interactive_shell_command(guard).await else {
            bail!(
                "remote shell refused: workspace confinement requires bubblewrap (bwrap), which is not available on this worker"
            );
        };

        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let ws = winsize(cols, rows);
        // SAFETY: out-pointers are valid; name/termios may be null.
        cvt(unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null(),
                &ws,
            )
        })
        .context("openpty failed")?;
        // SAFETY: openpty succeeded, so both fds are open and owned by us from here on.
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
        set_cloexec(master.as_raw_fd())?;
        set_cloexec(slave.as_raw_fd())?;

        let stdin = slave.try_clone()?;
        let stdout = slave.try_clone()?;
        let stderr = slave;
        cmd.stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .kill_on_drop(true);
        // SAFETY: only async-signal-safe calls (setsid, ioctl) between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                // fd 0 is the PTY slave (dup2'ed by Command): make it the controlling tty.
                #[allow(clippy::useless_conversion)]
                if libc::ioctl(0, libc::TIOCSCTTY.into(), 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().context("failed to spawn remote shell")?;
        // Parent copies of the slave were moved into `cmd`; drop it so EOF/EIO is seen on exit.
        drop(cmd);
        let pgid = child
            .id()
            .and_then(|p| i32::try_from(p).ok())
            .context("spawned shell has no pid")?;

        set_nonblocking(master.as_raw_fd())?;
        // SAFETY: `master` is an OwnedFd: it stays open and refers to the same PTY master for
        // the whole lifetime of the AsyncFd that owns it.
        let master = unsafe { AsyncFd::register(master) }
            .map_err(|e| anyhow::anyhow!("failed to register PTY master: {}", e))?;
        Ok(Self {
            master,
            child,
            pgid,
            sandbox,
            reaped: false,
        })
    }

    /// Reads PTY output. `Ok(0)` = the shell side is gone (EOF / EIO).
    pub async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut guard = self.master.readable().await?;
            let res = guard.try_io(|fd| {
                // SAFETY: buf is valid for buf.len() bytes; fd is our open master.
                let n = unsafe {
                    libc::read(fd.get_ref().as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
                };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match res {
                Ok(Ok(n)) => return Ok(n),
                // Linux reports EIO on the master once every slave fd is closed.
                Ok(Err(e)) if e.raw_os_error() == Some(libc::EIO) => return Ok(0),
                Ok(Err(e)) => return Err(e),
                Err(_would_block) => continue,
            }
        }
    }

    /// Writes all of `data` to the PTY (keyboard input).
    pub async fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let mut guard = self.master.writable().await?;
            let res = guard.try_io(|fd| {
                // SAFETY: data is valid for data.len() bytes; fd is our open master.
                let n = unsafe {
                    libc::write(fd.get_ref().as_raw_fd(), data.as_ptr().cast(), data.len())
                };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match res {
                Ok(Ok(0)) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(Ok(n)) => data = &data[n..],
                Ok(Err(e)) => return Err(e),
                Err(_would_block) => continue,
            }
        }
        Ok(())
    }

    /// Changes the terminal size (delivers SIGWINCH to the foreground process group).
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let ws = winsize(cols, rows);
        // SAFETY: TIOCSWINSZ with a valid winsize pointer on our master fd.
        #[allow(clippy::useless_conversion)]
        cvt(unsafe {
            libc::ioctl(
                self.master.get_ref().as_raw_fd(),
                libc::TIOCSWINSZ.into(),
                &ws,
            )
        })?;
        Ok(())
    }

    /// Kills the whole session (SIGHUP to the group, then SIGKILL to every session member)
    /// and reaps the leader.
    pub async fn kill(&mut self) -> Option<i32> {
        if self.reaped {
            return None;
        }
        // SAFETY: signalling our own child's process group.
        unsafe {
            libc::killpg(self.pgid, libc::SIGHUP);
        }
        let code =
            match tokio::time::timeout(std::time::Duration::from_millis(300), self.child.wait())
                .await
            {
                Ok(Ok(status)) => status.code(),
                _ => {
                    let _ = self.child.start_kill();
                    self.child.wait().await.ok().and_then(|s| s.code())
                }
            };
        // The leader is reaped but its pid cannot be reused before every session member that
        // still carries it as session id is gone, so sweeping right now is safe.
        kill_session(self.pgid);
        self.reaped = true;
        code
    }

    /// Waits for the shell to exit on its own; leftover session members are killed.
    pub async fn wait(&mut self) -> Option<i32> {
        if self.reaped {
            return None;
        }
        let code = self.child.wait().await.ok().and_then(|s| s.code());
        kill_session(self.pgid);
        self.reaped = true;
        code
    }

    pub fn pid(&self) -> i32 {
        self.pgid
    }
}

impl Drop for PtyProcess {
    fn drop(&mut self) {
        if !self.reaped {
            // Leader not reaped yet (kill_on_drop reaps later), so its pid is still ours.
            kill_session(self.pgid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn read_until(p: &PtyProcess, needle: &str, limit: Duration) -> String {
        let mut out = String::new();
        let mut buf = [0u8; 4096];
        let deadline = tokio::time::Instant::now() + limit;
        while !out.contains(needle) {
            let Ok(res) = tokio::time::timeout_at(deadline, p.read(&mut buf)).await else {
                break;
            };
            match res {
                Ok(0) | Err(_) => break,
                Ok(n) => out.push_str(&String::from_utf8_lossy(&buf[..n])),
            }
        }
        out
    }

    #[tokio::test]
    async fn pty_runs_interactive_shell_resizes_and_kills_group() {
        let dir = tempfile::tempdir().unwrap();
        // allow_outside=true so the test does not depend on bwrap being installed.
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), true).unwrap();
        let mut p = PtyProcess::spawn(&guard, 80, 24).await.unwrap();
        p.write_all(b"stty size; echo MARK_$((40+2))\n")
            .await
            .unwrap();
        let out = read_until(&p, "MARK_42", Duration::from_secs(10)).await;
        assert!(out.contains("MARK_42"), "{out}");
        assert!(out.contains("24 80"), "{out}");

        p.resize(100, 30).unwrap();
        p.write_all(b"stty size\n").await.unwrap();
        let out = read_until(&p, "30 100", Duration::from_secs(10)).await;
        assert!(out.contains("30 100"), "{out}");

        // A background job in the same session dies with the group.
        p.write_all(b"sleep 300 & echo \"B\"\"G_$!_E\"\"ND\"\n")
            .await
            .unwrap();
        let out = read_until(&p, "_END", Duration::from_secs(10)).await;
        let bg_pid: i32 = out
            .rsplit("BG_")
            .next()
            .and_then(|s| {
                s.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .ok()
            })
            .expect("bg pid");
        p.kill().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        // SAFETY: probing a pid with signal 0.
        let alive = unsafe { libc::kill(bg_pid, 0) } == 0;
        assert!(!alive, "background job {bg_pid} survived");
    }

    #[tokio::test]
    async fn pty_environment_is_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), true).unwrap();
        // SAFETY: test-only env mutation before spawning.
        unsafe { std::env::set_var("MH_SECRET_SHOULD_NOT_LEAK", "leak") };
        let mut p = PtyProcess::spawn(&guard, 80, 24).await.unwrap();
        p.write_all(b"echo \"V=${MH_SECRET_SHOULD_NOT_LEAK:-none}\"; exit 7\n")
            .await
            .unwrap();
        let out = read_until(&p, "V=none", Duration::from_secs(10)).await;
        assert!(out.contains("V=none"), "{out}");
        assert!(!out.contains("V=leak"));
        let code = tokio::time::timeout(Duration::from_secs(10), p.wait())
            .await
            .unwrap();
        assert_eq!(code, Some(7));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn confined_pty_uses_bwrap_or_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        match PtyProcess::spawn(&guard, 80, 24).await {
            Ok(p) => assert!(p.sandbox.starts_with("bwrap"), "{}", p.sandbox),
            Err(err) => assert!(format!("{err:#}").contains("bwrap"), "{err:#}"),
        }
    }
}
