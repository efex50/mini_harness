//! Advisory `flock` preventing two frontends from writing the same session.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::approval::sha256_hex;

/// Frontend name recorded by [`SessionLock::try_acquire`].
pub const DEFAULT_FRONTEND: &str = "terminal";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockHolder {
    pub pid: u32,
    pub frontend: String,
}

#[derive(Debug)]
pub enum LockError {
    AlreadyLocked {
        path: PathBuf,
        /// `None` if the holder has not finished writing its details.
        holder: Option<LockHolder>,
    },
    /// Neither `XDG_RUNTIME_DIR` nor `HOME` is set.
    NoLockDir,
    Unsupported,
    Io {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyLocked { holder, .. } => {
                write!(f, "session is already open")?;
                if let Some(h) = holder {
                    write!(f, " in a {} frontend (pid {})", h.frontend, h.pid)?;
                }
                write!(
                    f,
                    "; switch to it, or start a new session with /session new"
                )
            }
            Self::NoLockDir => write!(f, "cannot place session locks; set XDG_RUNTIME_DIR or HOME"),
            Self::Unsupported => write!(f, "session locks need a Unix system"),
            Self::Io { path, source } => {
                write!(f, "session lock {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Held until dropped. The lock file is deliberately never unlinked: removing it would let a
/// third process lock a new inode while a second still holds the old one.
#[derive(Debug)]
pub struct SessionLock {
    _file: std::fs::File,
    path: PathBuf,
}

fn lock_dir() -> Result<PathBuf, LockError> {
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    if let Some(runtime) = absolute("XDG_RUNTIME_DIR") {
        return Ok(runtime.join("mini_harness/locks"));
    }
    absolute("HOME")
        .map(|home| home.join(".mini_harness/locks"))
        .ok_or(LockError::NoLockDir)
}

fn lock_file_name(server_url: &str, session_id: &str) -> String {
    // NUL cannot occur in either part, so distinct pairs never share a key input.
    let key = sha256_hex(format!("{server_url}\0{session_id}").as_bytes());
    format!("{}.lock", &key[..16])
}

impl SessionLock {
    pub fn try_acquire(server_url: &str, session_id: &str) -> Result<Self, LockError> {
        Self::try_acquire_as(server_url, session_id, DEFAULT_FRONTEND)
    }

    /// Like [`Self::try_acquire`], recording which frontend holds the lock.
    pub fn try_acquire_as(
        server_url: &str,
        session_id: &str,
        frontend: &str,
    ) -> Result<Self, LockError> {
        Self::try_acquire_in(&lock_dir()?, server_url, session_id, frontend)
    }

    /// Like [`Self::try_acquire_as`] with an explicit lock directory.
    #[cfg(unix)]
    pub fn try_acquire_in(
        dir: &Path,
        server_url: &str,
        session_id: &str,
        frontend: &str,
    ) -> Result<Self, LockError> {
        use std::fs::{DirBuilder, OpenOptions, Permissions};
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

        let dir_err = |source| LockError::Io {
            path: dir.to_path_buf(),
            source,
        };
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(dir_err)?;
        let meta = std::fs::symlink_metadata(dir).map_err(dir_err)?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } {
            return Err(dir_err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "must be a real directory owned by the current user",
            )));
        }
        std::fs::set_permissions(dir, Permissions::from_mode(0o700)).map_err(dir_err)?;

        let path = dir.join(lock_file_name(server_url, session_id));
        let io_err = |source| LockError::Io {
            path: path.clone(),
            source,
        };
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(&path)
            .map_err(io_err)?;
        if !file.metadata().map_err(io_err)?.is_file() {
            return Err(io_err(io::Error::other("not a regular file")));
        }

        // SAFETY: the descriptor is owned by `file` and open for the duration of the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::WouldBlock {
                return Err(io_err(error));
            }
            let mut text = String::new();
            let holder = match (&mut file).take(4096).read_to_string(&mut text) {
                Ok(_) => match serde_json::from_str(&text) {
                    Ok(holder) => Some(holder),
                    Err(err) => {
                        if text.trim().is_empty() {
                            tracing::debug!(
                                target: "mh::lock",
                                path = %path.display(),
                                error = %err,
                                "session lock holder metadata is empty or incomplete"
                            );
                        } else {
                            tracing::warn!(
                                target: "mh::lock",
                                path = %path.display(),
                                error = %err,
                                "failed to parse session lock holder metadata"
                            );
                        }
                        None
                    }
                },
                Err(err) => {
                    tracing::warn!(
                        target: "mh::lock",
                        path = %path.display(),
                        error = %err,
                        "failed to read session lock holder metadata"
                    );
                    None
                }
            };
            return Err(LockError::AlreadyLocked { path, holder });
        }

        file.set_permissions(Permissions::from_mode(0o600))
            .map_err(io_err)?;
        let holder = LockHolder {
            pid: std::process::id(),
            frontend: frontend.to_string(),
        };
        let json = serde_json::to_vec(&holder).map_err(|e| io_err(e.into()))?;
        file.set_len(0).map_err(io_err)?;
        file.write_all(&json).map_err(io_err)?;
        Ok(Self { _file: file, path })
    }

    #[cfg(not(unix))]
    pub fn try_acquire_in(
        _dir: &Path,
        _server_url: &str,
        _session_id: &str,
        _frontend: &str,
    ) -> Result<Self, LockError> {
        Err(LockError::Unsupported)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn acquire(dir: &Path, session: &str, frontend: &str) -> Result<SessionLock, LockError> {
        SessionLock::try_acquire_in(dir, "tcp://host:1", session, frontend)
    }

    #[test]
    fn contention_is_detected_and_drop_releases_without_unlinking() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("mini_harness/locks");
        let first = acquire(&dir, "s1", "nvim").unwrap();
        match acquire(&dir, "s1", "terminal") {
            Err(LockError::AlreadyLocked { holder, .. }) => assert_eq!(
                holder,
                Some(LockHolder {
                    pid: std::process::id(),
                    frontend: "nvim".into()
                })
            ),
            other => panic!("expected AlreadyLocked, got {other:?}"),
        }
        let other = acquire(&dir, "s2", "terminal").unwrap();
        assert_ne!(other.path(), first.path());

        let path = first.path().to_path_buf();
        drop(first);
        assert!(path.exists());
        let again = acquire(&dir, "s1", "terminal").unwrap();
        assert_eq!(again.path(), path);
    }

    #[test]
    fn names_modes_and_symlink_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("locks");
        let lock = acquire(&dir, "s1", "terminal").unwrap();
        let name = lock.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(name.len(), 16 + ".lock".len());
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(lock.path()), 0o600);

        let target = tmp.path().join("victim");
        std::fs::write(&target, "keep").unwrap();
        let link = dir.join(lock_file_name("tcp://host:1", "s3"));
        std::os::unix::fs::symlink(&target, link).unwrap();
        assert!(matches!(
            acquire(&dir, "s3", "terminal"),
            Err(LockError::Io { .. })
        ));
        assert_eq!(std::fs::read_to_string(target).unwrap(), "keep");
    }

    #[test]
    fn corrupt_holder_metadata_yields_none_holder() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("locks");
        std::fs::create_dir_all(&dir).unwrap();
        let lock_path = dir.join(lock_file_name("tcp://host:1", "s-corrupt"));
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&lock_path)
            .unwrap();
        // SAFETY: `held` is an open file descriptor owned by this test.
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
        std::io::Write::write_all(&mut &held, b"{not json").unwrap();

        match acquire(&dir, "s-corrupt", "terminal") {
            Err(LockError::AlreadyLocked { path, holder }) => {
                assert_eq!(path, lock_path);
                assert_eq!(holder, None);
            }
            other => panic!("expected AlreadyLocked, got {other:?}"),
        }
    }
}
