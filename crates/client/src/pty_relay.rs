//! Local/remote PTY relay for interactive /shell splits in Neovim.
//!
//! On Unix the relay spawns a shell on a real pseudo-terminal, strips any
//! Neovim or mini-harness UI environment variables from the child, filters all
//! output through AnsiFilter and optionally records a live asciinema v2 file.
//! Non-Unix builds expose the same API but return an unsupported error.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyEvent {
    /// Sanitized terminal output ready for nvim_open_term.
    Output(Vec<u8>),
    /// The child exited with this status code.
    Exit(i32),
}

#[cfg(unix)]
mod platform {
    use std::fs::File;
    use std::io::BufWriter;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, TryRecvError};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    use anyhow::{Context, bail};
    use harness_core::cast::{
        CastEventKind, CastHeader, CastWriter, DEFAULT_MAX_CAST_BYTES, round_elapsed,
    };

    use crate::ansi_filter::AnsiFilter;

    use super::PtyEvent;

    const MAX_PTY_DIMENSION: u16 = 1000;

    type Recorder = Arc<Mutex<Option<CastWriter<BufWriter<File>>>>>;

    /// A shell attached to a pseudo-terminal master.
    pub struct PtyRelay {
        master: OwnedFd,
        pgid: i32,
        rx: Mutex<Receiver<PtyEvent>>,
        exited: AtomicBool,
        reaped: Arc<AtomicBool>,
        recorder: Recorder,
        record_start: Instant,
        record_input: Arc<AtomicBool>,
        _reader: JoinHandle<()>,
    }

    fn winsize(cols: u16, rows: u16) -> libc::winsize {
        libc::winsize {
            ws_row: rows.clamp(1, MAX_PTY_DIMENSION),
            ws_col: cols.clamp(1, MAX_PTY_DIMENSION),
            ws_xpixel: 0,
            ws_ypixel: 0,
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
        let flags = cvt(unsafe { libc::fcntl(fd, libc::F_GETFD) })?;
        cvt(unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) })?;
        Ok(())
    }

    /// Removes Neovim RPC and mini-harness UI variables from a child command.
    pub fn scrub_env(cmd: &mut Command) {
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if name.starts_with("NVIM") || name.starts_with("MINI_HARNESS_UI") {
                cmd.env_remove(&key);
            }
        }
    }

    fn record_event(recorder: &Recorder, start: Instant, kind: CastEventKind, data: &str) {
        if data.is_empty() {
            return;
        }
        let Ok(mut guard) = recorder.lock() else {
            return;
        };
        let Some(writer) = guard.as_mut() else {
            return;
        };
        writer.write_event(round_elapsed(start.elapsed()), kind, data);
        writer.flush();
    }

    impl PtyRelay {
        /// Spawns cmd (through /bin/sh -c) or an interactive shell on a new PTY.
        pub fn spawn(
            cmd: Option<&str>,
            cwd: &Path,
            cols: u16,
            rows: u16,
            record_cast: Option<&Path>,
        ) -> anyhow::Result<Self> {
            let window = winsize(cols, rows);
            let mut master_fd: libc::c_int = -1;
            let mut slave_fd: libc::c_int = -1;
            cvt(unsafe {
                libc::openpty(
                    &mut master_fd,
                    &mut slave_fd,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    &window,
                )
            })
            .context("openpty failed")?;
            // SAFETY: openpty succeeded, so both descriptors are owned by us.
            let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
            let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
            set_cloexec(master.as_raw_fd()).context("failed to set master CLOEXEC")?;
            set_cloexec(slave.as_raw_fd()).context("failed to set slave CLOEXEC")?;

            let recorder: Recorder = match record_cast {
                Some(path) => {
                    let file = std::fs::OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .open(path)
                        .with_context(|| {
                            format!("failed to create cast recording {}", path.display())
                        })?;
                    let header = CastHeader::new(window.ws_col, window.ws_row);
                    let mut writer =
                        CastWriter::new(BufWriter::new(file), &header, DEFAULT_MAX_CAST_BYTES)
                            .context("failed to write cast header")?;
                    writer.write_event(
                        0.0,
                        CastEventKind::Resize,
                        &format!("{}x{}", window.ws_col, window.ws_row),
                    );
                    writer.flush();
                    Arc::new(Mutex::new(Some(writer)))
                }
                None => Arc::new(Mutex::new(None)),
            };

            let mut command = match cmd {
                Some(line) => {
                    let mut command = Command::new("/bin/sh");
                    command.arg("-c").arg(line);
                    command
                }
                None => {
                    let shell = std::env::var_os("SHELL")
                        .filter(|value| !value.is_empty())
                        .unwrap_or_else(|| std::ffi::OsString::from("/bin/sh"));
                    let mut command = Command::new(shell);
                    command.arg("-i");
                    command
                }
            };
            command.current_dir(cwd);
            if std::env::var_os("TERM").is_none() {
                command.env("TERM", "xterm-256color");
            }
            scrub_env(&mut command);

            let stdin = slave
                .try_clone()
                .context("failed to duplicate PTY slave for stdin")?;
            let stdout = slave
                .try_clone()
                .context("failed to duplicate PTY slave for stdout")?;
            command
                .stdin(Stdio::from(stdin))
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::from(slave));
            // SAFETY: only async-signal-safe calls between fork and exec.
            unsafe {
                command.pre_exec(|| {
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

            let child = command.spawn().with_context(|| {
                format!("failed to spawn PTY shell in {}", cwd.display())
            })?;
            drop(command);
            let pgid = child.id() as i32;
            let read_master = master
                .try_clone()
                .context("failed to duplicate PTY master for reader")?;

            // Bounded: a flooding child blocks instead of growing memory without limit.
            let (tx, rx) = mpsc::sync_channel(256);
            let record_start = Instant::now();
            let reaped = Arc::new(AtomicBool::new(false));
            let thread_reaped = Arc::clone(&reaped);
            let thread_recorder = Arc::clone(&recorder);
            let reader = thread::Builder::new()
                .name("mh-pty-reader".to_string())
                .spawn(move || {
                    let mut child = child;
                    let mut filter = AnsiFilter::new();
                    let mut buffer = [0u8; 8192];
                    loop {
                        // SAFETY: buffer is valid for its length and read_master is open.
                        let read = unsafe {
                            libc::read(
                                read_master.as_raw_fd(),
                                buffer.as_mut_ptr().cast(),
                                buffer.len(),
                            )
                        };
                        if read > 0 {
                            let data = filter.push(&buffer[..read as usize]);
                            if !data.is_empty() {
                                record_event(
                                    &thread_recorder,
                                    record_start,
                                    CastEventKind::Output,
                                    String::from_utf8_lossy(&data).as_ref(),
                                );
                                if tx.send(PtyEvent::Output(data)).is_err() {
                                    break;
                                }
                            }
                        } else if read == 0 {
                            break;
                        } else {
                            let error = std::io::Error::last_os_error();
                            if error.kind() == std::io::ErrorKind::Interrupted {
                                continue;
                            }
                            break;
                        }
                    }
                    let code = match child.wait() {
                        Ok(status) => status
                            .code()
                            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
                        Err(_) => -1,
                    };
                    thread_reaped.store(true, Ordering::SeqCst);
                    let _ = tx.send(PtyEvent::Exit(code));
                })
                .context("failed to start PTY reader thread")?;

            Ok(Self {
                master,
                pgid,
                rx: Mutex::new(rx),
                exited: AtomicBool::new(false),
                reaped,
                recorder,
                record_start,
                record_input: Arc::new(AtomicBool::new(false)),
                _reader: reader,
            })
        }

        /// Writes keyboard input to the PTY.
        pub fn write_input(&self, data: &[u8]) -> anyhow::Result<()> {
            let mut written = 0usize;
            while written < data.len() {
                // SAFETY: data slice is valid and master is an open PTY descriptor.
                let count = unsafe {
                    libc::write(
                        self.master.as_raw_fd(),
                        data[written..].as_ptr().cast(),
                        data.len() - written,
                    )
                };
                if count < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error.into());
                }
                if count == 0 {
                    bail!("PTY write returned zero bytes");
                }
                written += count as usize;
            }

            if self.record_input.load(Ordering::SeqCst) && !data.is_empty() {
                record_event(
                    &self.recorder,
                    self.record_start,
                    CastEventKind::Input,
                    String::from_utf8_lossy(data).as_ref(),
                );
            }
            Ok(())
        }

        /// Changes the PTY window size and records an r event when recording.
        pub fn resize(&self, cols: u16, rows: u16) -> anyhow::Result<()> {
            let window = winsize(cols, rows);
            #[allow(clippy::useless_conversion)]
            cvt(unsafe {
                libc::ioctl(
                    self.master.as_raw_fd(),
                    libc::TIOCSWINSZ.into(),
                    &window,
                )
            })
            .context("TIOCSWINSZ failed")?;
            record_event(
                &self.recorder,
                self.record_start,
                CastEventKind::Resize,
                &format!("{}x{}", window.ws_col, window.ws_row),
            );
            Ok(())
        }

        /// Blocks until the next output chunk or the final Exit event.
        pub fn next_output(&self) -> Option<PtyEvent> {
            if self.exited.load(Ordering::SeqCst) {
                return None;
            }
            let rx = match self.rx.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            match rx.recv() {
                Ok(event) => {
                    if matches!(&event, PtyEvent::Exit(_)) {
                        self.exited.store(true, Ordering::SeqCst);
                    }
                    Some(event)
                }
                Err(_) => {
                    if self.exited.swap(true, Ordering::SeqCst) {
                        None
                    } else {
                        Some(PtyEvent::Exit(-1))
                    }
                }
            }
        }

        /// Non-blocking variant for event-loop integrations.
        pub fn try_next_output(&self) -> Option<PtyEvent> {
            if self.exited.load(Ordering::SeqCst) {
                return None;
            }
            let rx = match self.rx.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            match rx.try_recv() {
                Ok(event) => {
                    if matches!(&event, PtyEvent::Exit(_)) {
                        self.exited.store(true, Ordering::SeqCst);
                    }
                    Some(event)
                }
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    if self.exited.swap(true, Ordering::SeqCst) {
                        None
                    } else {
                        Some(PtyEvent::Exit(-1))
                    }
                }
            }
        }

        /// Enables or disables input event recording (off by default).
        pub fn set_record_input(&self, enabled: bool) {
            self.record_input.store(enabled, Ordering::SeqCst);
        }

        pub fn record_input(&self) -> bool {
            self.record_input.load(Ordering::SeqCst)
        }

        pub fn pid(&self) -> u32 {
            self.pgid as u32
        }

        /// Kills the child's process group unless the child has already been reaped.
        pub fn terminate(&self) {
            if !self.reaped.load(Ordering::SeqCst) {
                // SAFETY: signalling the process group created by setsid.
                unsafe {
                    libc::killpg(self.pgid, libc::SIGHUP);
                    libc::killpg(self.pgid, libc::SIGKILL);
                }
            }
        }

        pub fn is_exited(&self) -> bool {
            self.exited.load(Ordering::SeqCst)
        }
    }

    impl Drop for PtyRelay {
        fn drop(&mut self) {
            self.terminate();
            let Ok(mut guard) = self.recorder.lock() else {
                return;
            };
            if let Some(writer) = guard.as_mut() {
                writer.flush();
            }
        }
    }
}

#[cfg(unix)]
pub use platform::{PtyRelay, scrub_env};

#[cfg(not(unix))]
mod platform {
    use std::path::Path;

    use anyhow::bail;

    use super::PtyEvent;

    /// Non-Unix stub so the workspace still compiles.
    pub struct PtyRelay {
        _private: (),
    }

    impl PtyRelay {
        pub fn spawn(
            _cmd: Option<&str>,
            _cwd: &Path,
            _cols: u16,
            _rows: u16,
            _record_cast: Option<&Path>,
        ) -> anyhow::Result<Self> {
            bail!("interactive PTY shells are only supported on Unix")
        }

        pub fn write_input(&self, _data: &[u8]) -> anyhow::Result<()> {
            bail!("interactive PTY shells are only supported on Unix")
        }

        pub fn resize(&self, _cols: u16, _rows: u16) -> anyhow::Result<()> {
            bail!("interactive PTY shells are only supported on Unix")
        }

        pub fn next_output(&self) -> Option<PtyEvent> {
            None
        }

        pub fn try_next_output(&self) -> Option<PtyEvent> {
            None
        }

        pub fn terminate(&self) {}

        pub fn set_record_input(&self, _enabled: bool) {}

        pub fn record_input(&self) -> bool {
            false
        }

        pub fn pid(&self) -> u32 {
            0
        }

        pub fn is_exited(&self) -> bool {
            true
        }
    }
}

#[cfg(not(unix))]
pub use platform::PtyRelay;

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Mutex;

    use super::PtyEvent;
    use super::PtyRelay;
    use harness_core::cast::{CastEventKind, CastLimits, CastReader};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn read_until_exit(relay: &PtyRelay) -> (Vec<u8>, i32) {
        let mut output = Vec::new();
        loop {
            match relay.next_output() {
                Some(PtyEvent::Output(data)) => output.extend_from_slice(&data),
                Some(PtyEvent::Exit(code)) => return (output, code),
                None => return (output, -1),
            }
        }
    }

    #[test]
    fn relay_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<PtyRelay>();
    }

    #[test]
    fn runs_command_and_exits_zero() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let directory = tempfile::tempdir().expect("tempdir");
        let relay = PtyRelay::spawn(
            Some("echo hello_pty"),
            directory.path(),
            80,
            24,
            None,
        )
        .expect("spawn pty");
        let (output, code) = read_until_exit(&relay);
        let text = String::from_utf8_lossy(&output);
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("hello_pty"), "{text}");
    }

    #[test]
    fn scrubs_nvim_and_ui_environment() {
        let _guard = ENV_LOCK.lock().expect("env lock");
        // SAFETY: serialized by ENV_LOCK and restored after the child exits.
        unsafe {
            std::env::set_var("NVIM", "leak_nvim");
            std::env::set_var("NVIM_LISTEN_ADDRESS", "leak_address");
            std::env::set_var("MINI_HARNESS_UI_TAB", "leak_ui");
        }
        let directory = tempfile::tempdir().expect("tempdir");
        let relay = PtyRelay::spawn(
            Some("echo N=$NVIM A=$NVIM_LISTEN_ADDRESS U=$MINI_HARNESS_UI_TAB"),
            directory.path(),
            80,
            24,
            None,
        )
        .expect("spawn pty");
        let (output, code) = read_until_exit(&relay);
        // SAFETY: restoring the variables set above.
        unsafe {
            std::env::remove_var("NVIM");
            std::env::remove_var("NVIM_LISTEN_ADDRESS");
            std::env::remove_var("MINI_HARNESS_UI_TAB");
        }
        let text = String::from_utf8_lossy(&output);
        assert_eq!(code, 0, "{text}");
        assert!(!text.contains("leak_nvim"), "{text}");
        assert!(!text.contains("leak_address"), "{text}");
        assert!(!text.contains("leak_ui"), "{text}");
        assert!(text.contains("N= A= U="), "{text}");
    }

    #[test]
    fn resizes_without_error_and_updates_stty() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let directory = tempfile::tempdir().expect("tempdir");
        let relay = PtyRelay::spawn(
            Some("read line; stty size; echo RESIZED"),
            directory.path(),
            80,
            24,
            None,
        )
        .expect("spawn pty");
        relay.resize(100, 30).expect("first resize");
        relay.resize(120, 40).expect("second resize");
        relay.write_input(b"\n").expect("write newline");
        let (output, code) = read_until_exit(&relay);
        let text = String::from_utf8_lossy(&output);
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("40 120"), "{text}");
    }

    #[test]
    fn sanitizes_hostile_terminal_output() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let directory = tempfile::tempdir().expect("tempdir");
        let command = "printf 'A\\033]52;c;ZXZpbA==\\007B\\033[?1000h\\033[6nC\\033Pdcs\\033\\\\D\\n'";
        let relay = PtyRelay::spawn(Some(command), directory.path(), 80, 24, None)
            .expect("spawn pty");
        let (output, code) = read_until_exit(&relay);
        let text = String::from_utf8_lossy(&output);
        assert_eq!(code, 0, "{text}");
        assert!(text.contains('A'), "{text}");
        assert!(text.contains('B'), "{text}");
        assert!(text.contains('C'), "{text}");
        assert!(text.contains('D'), "{text}");
        assert!(!text.contains("ZXZpbA"), "{text}");
        assert!(!text.contains("?1000h"), "{text}");
        assert!(!text.contains("[6n"), "{text}");
        assert!(!text.contains("dcs"), "{text}");
    }

    #[test]
    fn records_a_valid_v2_cast_without_input_events() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("session.cast");
        {
            let relay = PtyRelay::spawn(
                Some("echo hello_cast"),
                directory.path(),
                90,
                30,
                Some(&path),
            )
            .expect("spawn pty");
            let (_output, code) = read_until_exit(&relay);
            assert_eq!(code, 0);
        }

        let data = std::fs::read(&path).expect("read cast");
        let mut reader = CastReader::new(data.as_slice(), CastLimits::default())
            .expect("parse cast header");
        assert_eq!(reader.header().version, 2);
        assert_eq!(reader.header().width, 90);
        assert_eq!(reader.header().height, 30);

        let events: Vec<_> = reader
            .by_ref()
            .map(|event| event.expect("parse cast event"))
            .collect();
        assert!(
            events
                .iter()
                .any(|event| event.kind == CastEventKind::Resize),
            "expected a resize event"
        );
        assert!(
            events
                .iter()
                .all(|event| event.kind != CastEventKind::Input),
            "input events must be off by default"
        );
        let output: String = events
            .iter()
            .filter(|event| event.kind == CastEventKind::Output)
            .map(|event| event.data.clone())
            .collect();
        assert!(output.contains("hello_cast"), "{output}");
    }
}
