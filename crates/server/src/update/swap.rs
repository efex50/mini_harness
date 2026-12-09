//! Atomic binary replacement with a one-step rollback copy.

use std::ffi::OsString;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// `<target>.bak`, the rollback copy.
pub fn backup_path(target: &Path) -> PathBuf {
    with_suffix(target, ".bak")
}

pub(super) fn fsync_dir(dir: &Path) -> anyhow::Result<()> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("failed to fsync {}", dir.display()))
}

/// Replaces `target` with `new_bin` (which must live on the same filesystem, normally a
/// `<target>.new` sibling) and keeps the previous binary as `<target>.bak`.
///
/// Steps: `new_bin` -> 0755 + fsync; existing target copied to `<target>.bak.new`, fsynced and
/// renamed to `<target>.bak`; `rename(new_bin, target)`; directory fsync. Returns the backup path
/// (which does not exist when `target` was absent).
pub fn atomic_swap_binary(new_bin: &Path, target: &Path) -> anyhow::Result<PathBuf> {
    let dir = target
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .ok_or_else(|| anyhow::anyhow!("target {} has no parent directory", target.display()))?;
    let new_meta = std::fs::symlink_metadata(new_bin)
        .with_context(|| format!("missing new binary {}", new_bin.display()))?;
    if !new_meta.is_file() {
        bail!("new binary {} is not a regular file", new_bin.display());
    }
    std::fs::set_permissions(new_bin, std::fs::Permissions::from_mode(0o755))?;
    File::open(new_bin)?.sync_all()?;

    let backup = backup_path(target);
    match std::fs::symlink_metadata(target) {
        Ok(meta) if meta.is_file() => {
            let staging = with_suffix(target, ".bak.new");
            let _ = std::fs::remove_file(&staging);
            let mut src = File::open(target)?;
            let mut dst = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o755)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&staging)
                .with_context(|| format!("failed to create {}", staging.display()))?;
            std::io::copy(&mut src, &mut dst)?;
            dst.flush()?;
            dst.sync_all()?;
            std::fs::rename(&staging, &backup)?;
        }
        Ok(_) => bail!("target {} is not a regular file", target.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    std::fs::rename(new_bin, target).with_context(|| {
        format!(
            "failed to rename {} over {}",
            new_bin.display(),
            target.display()
        )
    })?;
    fsync_dir(dir)?;
    Ok(backup)
}

/// Atomically restores `<target>.bak` over `target`.
pub fn rollback_binary(target: &Path) -> anyhow::Result<()> {
    let backup = backup_path(target);
    if !backup.is_file() {
        bail!("no backup at {}", backup.display());
    }
    std::fs::rename(&backup, target)
        .with_context(|| format!("failed to restore {}", backup.display()))?;
    if let Some(dir) = target.parent().filter(|d| !d.as_os_str().is_empty()) {
        fsync_dir(dir)?;
    }
    Ok(())
}
