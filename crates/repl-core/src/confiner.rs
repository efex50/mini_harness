//! Canonicalizes paths requested by `/open`, `/diff` and `gf` against the workspace root.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// Largest file a frontend may open.
pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;

/// A canonical regular file. Outside paths need user confirmation and must open read-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfinedPath {
    InsideWorkspace(PathBuf),
    OutsideWorkspace(PathBuf),
}

#[derive(Debug)]
pub enum ConfineError {
    Io { path: PathBuf, source: io::Error },
    NotRegularFile(PathBuf),
    TooLarge { path: PathBuf, size: u64 },
}

impl fmt::Display for ConfineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "cannot open {}: {source}", path.display()),
            Self::NotRegularFile(path) => write!(
                f,
                "{} is not a regular file; choose a file, not a directory or device",
                path.display()
            ),
            Self::TooLarge { path, size } => write!(
                f,
                "{} is {size} bytes, over the {MAX_FILE_BYTES} byte limit; use /read with an offset",
                path.display()
            ),
        }
    }
}

impl std::error::Error for ConfineError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PathConfiner {
    root: PathBuf,
}

fn canonicalize(path: &Path) -> Result<PathBuf, ConfineError> {
    std::fs::canonicalize(path).map_err(|source| ConfineError::Io {
        path: path.to_path_buf(),
        source,
    })
}

impl PathConfiner {
    pub fn new(workspace_root: impl AsRef<Path>) -> Result<Self, ConfineError> {
        Ok(Self {
            root: canonicalize(workspace_root.as_ref())?,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolves symlinks and `..`; relative paths are taken from the workspace root.
    /// The result is a check at this instant, not a handle, so open it promptly.
    pub fn resolve(&self, path: &str) -> Result<ConfinedPath, ConfineError> {
        // An empty path would otherwise resolve to the root itself.
        let canonical = canonicalize(&self.root.join(path))?;
        let meta = std::fs::metadata(&canonical).map_err(|source| ConfineError::Io {
            path: canonical.clone(),
            source,
        })?;
        if !meta.is_file() {
            return Err(ConfineError::NotRegularFile(canonical));
        }
        if meta.len() > MAX_FILE_BYTES {
            return Err(ConfineError::TooLarge {
                path: canonical,
                size: meta.len(),
            });
        }
        Ok(if canonical.starts_with(&self.root) {
            ConfinedPath::InsideWorkspace(canonical)
        } else {
            ConfinedPath::OutsideWorkspace(canonical)
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    use super::*;

    fn setup() -> (tempfile::TempDir, PathConfiner, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(base.join("ws/sub")).unwrap();
        fs::write(base.join("ws/sub/a.txt"), "a").unwrap();
        fs::write(base.join("secret.txt"), "s").unwrap();
        let confiner = PathConfiner::new(base.join("ws")).unwrap();
        (tmp, confiner, base)
    }

    #[test]
    fn classifies_inside_outside_and_symlink_escape() {
        let (_tmp, confiner, base) = setup();
        let inside = ConfinedPath::InsideWorkspace(base.join("ws/sub/a.txt"));
        let outside = ConfinedPath::OutsideWorkspace(base.join("secret.txt"));
        assert_eq!(confiner.resolve("sub/a.txt").unwrap(), inside);
        assert_eq!(confiner.resolve("sub/../sub/a.txt").unwrap(), inside);
        assert_eq!(confiner.resolve("../secret.txt").unwrap(), outside);
        assert_eq!(
            confiner
                .resolve(base.join("secret.txt").to_str().unwrap())
                .unwrap(),
            outside
        );
        symlink(base.join("secret.txt"), base.join("ws/escape")).unwrap();
        assert_eq!(confiner.resolve("escape").unwrap(), outside);
        symlink(&base, base.join("ws/updir")).unwrap();
        assert_eq!(confiner.resolve("updir/secret.txt").unwrap(), outside);
        // A sibling sharing the root's name prefix is outside.
        fs::write(base.join("ws-evil"), "x").unwrap();
        assert!(matches!(
            confiner.resolve("../ws-evil").unwrap(),
            ConfinedPath::OutsideWorkspace(_)
        ));
        assert!(matches!(
            confiner.resolve("missing"),
            Err(ConfineError::Io { .. })
        ));
    }

    #[test]
    fn rejects_non_regular_files() {
        let (_tmp, confiner, base) = setup();
        let fifo = base.join("ws/pipe");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated string.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let _socket = std::os::unix::net::UnixListener::bind(base.join("ws/sock")).unwrap();
        for path in ["pipe", "sock", "sub", "", "/dev/null"] {
            assert!(
                matches!(confiner.resolve(path), Err(ConfineError::NotRegularFile(_))),
                "{path:?}"
            );
        }
    }

    #[test]
    fn enforces_size_cap() {
        let (_tmp, confiner, base) = setup();
        let file = fs::File::create(base.join("ws/big")).unwrap();
        file.set_len(MAX_FILE_BYTES).unwrap();
        assert!(confiner.resolve("big").is_ok());
        file.set_len(MAX_FILE_BYTES + 1).unwrap();
        assert!(matches!(
            confiner.resolve("big"),
            Err(ConfineError::TooLarge { .. })
        ));
    }
}
