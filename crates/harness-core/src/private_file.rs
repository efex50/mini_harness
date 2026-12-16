//! Owner-only directory creation and atomic file replacement.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

/// File handle lifetime and durability after the file itself is synced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameMode {
    /// Keep the file open through rename.
    KeepOpen,
    /// Close the file before rename.
    CloseFirst,
    /// Keep the file open through rename and parent directory sync.
    SyncParent,
}

/// Stage at which an atomic write failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteStage {
    Open,
    Write,
    Sync,
    Rename,
    /// Opening or syncing the parent failed after the rename succeeded.
    SyncParent,
}

/// Recursively creates missing directories with mode `0700` on Unix.
/// Existing directories retain their permissions.
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)
}

/// Exclusively creates `tmp` with mode `0600` on Unix, writes and syncs it,
/// then atomically renames it to `path`.
///
/// Both paths must name distinct entries with the same lexical parent. The
/// parent must already exist, and the caller owns any cleanup of `tmp`.
pub fn write_private_atomic(
    path: &Path,
    tmp: &Path,
    bytes: &[u8],
    mode: RenameMode,
) -> Result<(), (WriteStage, io::Error)> {
    let Some(parent) = file_parent(path)
        .filter(|&parent| file_parent(tmp) == Some(parent) && path.file_name() != tmp.file_name())
    else {
        return Err((
            WriteStage::Open,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "destination and temporary file must be distinct siblings",
            ),
        ));
    };

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
        if mode == RenameMode::SyncParent {
            options.custom_flags(libc::O_NOFOLLOW);
        }
    }
    let mut file = options.open(tmp).map_err(|err| (WriteStage::Open, err))?;
    file.write_all(bytes)
        .map_err(|err| (WriteStage::Write, err))?;
    file.sync_all().map_err(|err| (WriteStage::Sync, err))?;
    if mode == RenameMode::CloseFirst {
        drop(file);
    }
    fs::rename(tmp, path).map_err(|err| (WriteStage::Rename, err))?;
    if mode == RenameMode::SyncParent {
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|err| (WriteStage::SyncParent, err))?;
    }
    Ok(())
}

fn file_parent(path: &Path) -> Option<&Path> {
    path.file_name()?;
    let parent = path.parent()?;
    if parent.as_os_str().is_empty() {
        Some(Path::new("."))
    } else {
        Some(parent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::io::Read;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn creates_private_nested_directories() {
        let root = tempfile::tempdir().unwrap();
        let outer = root.path().join("outer");
        let inner = outer.join("inner");
        let root_permissions = fs::metadata(root.path()).unwrap().permissions();

        create_private_dir_all(&inner).unwrap();
        create_private_dir_all(&inner).unwrap();

        assert!(inner.is_dir());
        assert_eq!(
            fs::metadata(root.path()).unwrap().permissions(),
            root_permissions
        );
        #[cfg(unix)]
        for path in [&outer, &inner] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn atomically_replaces_existing_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state");
        let tmp = root.path().join("state.tmp");

        for mode in [
            RenameMode::KeepOpen,
            RenameMode::CloseFirst,
            #[cfg(unix)]
            RenameMode::SyncParent,
        ] {
            write_private_atomic(&path, &tmp, b"previous contents", RenameMode::CloseFirst)
                .unwrap();
            #[cfg(unix)]
            let mut prior_reader = {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
                File::open(&path).unwrap()
            };

            write_private_atomic(&path, &tmp, b"new", mode).unwrap();

            assert_eq!(fs::read(&path).unwrap(), b"new");
            assert!(!tmp.try_exists().unwrap());
            #[cfg(unix)]
            {
                let mut prior_bytes = Vec::new();
                prior_reader.read_to_end(&mut prior_bytes).unwrap();
                assert_eq!(prior_bytes, b"previous contents");
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
    }

    #[test]
    fn leaves_existing_temporary_file_untouched() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state");
        let tmp = root.path().join("state.tmp");
        let other_tmp = root.path().join("other.tmp");
        write_private_atomic(&tmp, &other_tmp, b"other writer", RenameMode::CloseFirst).unwrap();

        let (stage, err) =
            write_private_atomic(&path, &tmp, b"new", RenameMode::KeepOpen).unwrap_err();

        assert_eq!(stage, WriteStage::Open);
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&tmp).unwrap(), b"other writer");
        assert!(!path.try_exists().unwrap());
    }

    #[test]
    fn leaves_temporary_file_private_after_rename_failure() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state");
        let tmp = root.path().join("state.tmp");
        let entry = path.join("entry");
        create_private_dir_all(&entry).unwrap();

        let (stage, _) =
            write_private_atomic(&path, &tmp, b"complete", RenameMode::KeepOpen).unwrap_err();

        assert_eq!(stage, WriteStage::Rename);
        assert_eq!(fs::read(&tmp).unwrap(), b"complete");
        assert!(entry.is_dir());
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&tmp).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn normalizes_empty_parent_to_current_directory() {
        assert_eq!(file_parent(Path::new("state")), Some(Path::new(".")));
        assert_eq!(file_parent(Path::new("./state.tmp")), Some(Path::new(".")));
    }

    #[test]
    fn rejects_identical_paths_and_different_parents() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state");
        let other = root.path().join("other");
        create_private_dir_all(&other).unwrap();
        let other_tmp = other.join("state.tmp");

        for tmp in [&path, &other_tmp] {
            let (stage, err) =
                write_private_atomic(&path, tmp, b"new", RenameMode::KeepOpen).unwrap_err();
            assert_eq!(stage, WriteStage::Open);
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert!(!tmp.try_exists().unwrap());
        }
    }

    #[test]
    fn rejects_missing_parent_without_creating_it() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");
        let path = missing.join("state");
        let tmp = missing.join("state.tmp");

        for mode in [
            RenameMode::KeepOpen,
            RenameMode::CloseFirst,
            #[cfg(unix)]
            RenameMode::SyncParent,
        ] {
            let (stage, err) = write_private_atomic(&path, &tmp, b"new", mode).unwrap_err();
            assert_eq!(stage, WriteStage::Open);
            assert_eq!(err.kind(), io::ErrorKind::NotFound);
            assert!(!missing.try_exists().unwrap());
            assert!(!path.try_exists().unwrap());
            assert!(!tmp.try_exists().unwrap());
        }
    }
}
