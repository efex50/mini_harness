//! Small JSON persistence shared by the RMM stores: owner-only files, atomic replace.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// `<dir of tokens.json>/<name>`; `None` for memory-only servers.
pub fn sibling(token_store: Option<&Path>, name: &str) -> Option<PathBuf> {
    token_store.map(|p| {
        p.parent()
            .filter(|d| !d.as_os_str().is_empty())
            .map(|d| d.join(name))
            .unwrap_or_else(|| PathBuf::from(name))
    })
}

/// Loads `path`, returning the default when there is no path or no file yet. A corrupt file
/// is an error so it is never silently overwritten.
pub fn load<T: DeserializeOwned + Default>(path: Option<&Path>) -> anyhow::Result<T> {
    let Some(path) = path else {
        return Ok(T::default());
    };
    match std::fs::read(path) {
        Ok(bytes) if bytes.iter().all(u8::is_ascii_whitespace) => Ok(T::default()),
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("failed to parse {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// Atomically writes `value` with mode 0600 (these files can hold secrets). No-op without a path.
pub fn save<T: Serialize>(path: Option<&Path>, value: &T) -> anyhow::Result<()> {
    let Some(path) = path else {
        return Ok(());
    };
    let bytes = serde_json::to_vec(value)?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("failed to replace {}", path.display()))
}

/// [`save`] that only logs failures (the in-memory state stays authoritative).
pub fn save_logged<T: Serialize>(path: Option<&Path>, value: &T) {
    if let Err(err) = save(path, value) {
        eprintln!("[fleet] persist failed: {err:#}");
    }
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
