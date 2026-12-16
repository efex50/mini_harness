//! Small JSON persistence shared by the RMM stores: owner-only files, atomic replace.

use std::path::{Path, PathBuf};

use anyhow::Context;
use harness_core::fleet::proto::random_hex;
use harness_core::private_file::{
    RenameMode, WriteStage, create_private_dir_all, write_private_atomic,
};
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
        create_private_dir_all(dir)?;
    }
    let mut tmp = path.with_extension("tmp");
    if tmp.as_path() == path {
        tmp = path.with_extension(format!("tmp.{}", random_hex(8)));
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
    write_private_atomic(path, &tmp, &bytes, RenameMode::KeepOpen).map_err(|(stage, err)| {
        match stage {
            WriteStage::Rename => {
                anyhow::Error::new(err).context(format!("failed to replace {}", path.display()))
            }
            _ => err.into(),
        }
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;

    #[test]
    fn skips_serialization_without_a_path() {
        let value = BTreeMap::from([((1, 2), 3)]);
        assert!(serde_json::to_vec(&value).is_err());

        save(None, &value).unwrap();
        assert!(load::<Vec<u8>>(None).unwrap().is_empty());
    }

    #[test]
    fn removes_stale_temp_and_writes_compact_json() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state.json");
        let tmp = path.with_extension("tmp");
        save(Some(&tmp), &"stale").unwrap();

        save(Some(&path), &[1, 2]).unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"[1,2]");
        assert!(!tmp.try_exists().unwrap());
    }

    #[test]
    fn rename_error_leaves_the_temp_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state.json");
        create_private_dir_all(&path.join("entry")).unwrap();

        let err = save(Some(&path), &[1, 2]).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("failed to replace {}", path.display())
        );
        assert!(err.downcast_ref::<std::io::Error>().is_some());
        assert_eq!(fs::read(path.with_extension("tmp")).unwrap(), b"[1,2]");
        assert!(path.join("entry").is_dir());
    }

    #[test]
    fn tmp_target_preserves_unrelated_sibling() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state.tmp");
        let sibling = path.with_extension("tmp.tmp");
        save(Some(&path), &"previous").unwrap();
        save(Some(&sibling), &"unrelated").unwrap();

        save(Some(&path), &[1, 2]).unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"[1,2]");
        assert_eq!(fs::read(&sibling).unwrap(), br#""unrelated""#);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }
}
