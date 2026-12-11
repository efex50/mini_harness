//! `<data>/main_agent/`: owner-only, symlink-refusing storage for the Main Agent's history,
//! memory, handoff ledger and design artifacts.

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, bail};
use harness_core::fleet::redact::redact_secrets;
use serde::{Deserialize, Serialize};
use workflow_core::ArtifactKey;

use crate::history::HistoryStore;

pub const MEMORY_TOTAL_MAX_BYTES: usize = 64 * 1024;
pub const MEMORY_ENTRY_MAX_BYTES: usize = 4 * 1024;
const READ_MAX_BYTES: u64 = 4 * 1024 * 1024;
const MEMORY_INDEX: &str = "MEMORY.md";
const ACP_SESSION_FILE: &str = "acp_session.json";

/// Persisted ACP session metadata for restarting the Main Agent via `session/load`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAcpSession {
    pub session_id: String,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

pub struct MainAgentStore {
    root: PathBuf,
    memory_lock: Mutex<()>,
}

/// `[a-z0-9_-]{1,64}`: safe as a single path component.
pub fn valid_slug(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn private_dir(path: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => bail!("{} is not a plain directory", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(path)
                .with_context(|| format!("failed to create {}", path.display()))?;
        }
        Err(e) => return Err(e.into()),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn refuse_symlink(path: &Path) -> anyhow::Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("refusing to follow symlink {}", path.display());
    }
    Ok(())
}

impl MainAgentStore {
    /// Nothing is created until the first write.
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            memory_lock: Mutex::new(()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Creates `root/rel` one component at a time with mode 0700.
    pub fn dir(&self, rel: &str) -> anyhow::Result<PathBuf> {
        if let Some(parent) = self.root.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut path = self.root.clone();
        private_dir(&path)?;
        for part in Path::new(rel).components() {
            let Component::Normal(name) = part else {
                bail!("invalid store path `{rel}`");
            };
            path.push(name);
            private_dir(&path)?;
        }
        Ok(path)
    }

    fn file_path(&self, rel: &str) -> anyhow::Result<PathBuf> {
        let rel_path = Path::new(rel);
        let name = rel_path
            .file_name()
            .context("store path has no file name")?;
        let parent = rel_path.parent().and_then(Path::to_str).unwrap_or("");
        Ok(self.dir(parent)?.join(name))
    }

    /// Atomic 0600 replace.
    pub fn write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let path = self.file_path(rel)?;
        refuse_symlink(&path)?;
        let mut tmp = path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let _ = std::fs::remove_file(&tmp);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("failed to replace {}", path.display()))
    }

    /// `Ok(None)` when the file does not exist.
    pub fn read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let path = self.root.join(rel);
        refuse_symlink(&path)?;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let file = match opts.open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut out = Vec::new();
        file.take(READ_MAX_BYTES).read_to_end(&mut out)?;
        Ok(Some(out))
    }

    /// Plain file names directly under `rel`, sorted.
    pub fn list(&self, rel: &str) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.root.join(rel)) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| !t.is_symlink()))
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        names
    }

    /// The Main Agent's private history, never the user-global store.
    pub fn history(&self) -> anyhow::Result<HistoryStore> {
        Ok(HistoryStore::new(self.dir("history")?))
    }

    /// History files are appended by `HistoryStore`; tighten their mode afterwards.
    pub fn restrict_history(&self, history: &HistoryStore, session_id: &str) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                history.session_path(session_id),
                std::fs::Permissions::from_mode(0o600),
            );
        }
        #[cfg(not(unix))]
        let _ = (history, session_id);
    }

    fn memory_entries(&self) -> Vec<(String, String)> {
        self.list("memory")
            .into_iter()
            .filter_map(|file| {
                let name = file.strip_suffix(".md")?.to_string();
                let bytes = self.read(&format!("memory/{file}")).ok()??;
                Some((name, String::from_utf8_lossy(&bytes).into_owned()))
            })
            .collect()
    }

    fn write_index(&self) -> anyhow::Result<()> {
        let mut index = String::from("# Main Agent memory\n");
        for (name, body) in self.memory_entries() {
            let first: String = body
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(100)
                .collect();
            index.push_str(&format!("- [{name}](memory/{name}.md): {first}\n"));
        }
        self.write(MEMORY_INDEX, index.as_bytes())
    }

    /// Saves one redacted memory entry within the per-entry and total caps.
    pub fn memory_write(&self, name: &str, content: &str) -> anyhow::Result<()> {
        if !valid_slug(name) {
            bail!("memory name must match [a-z0-9_-]{{1,64}}");
        }
        let content = redact_secrets(content);
        if content.len() > MEMORY_ENTRY_MAX_BYTES {
            bail!("memory entry exceeds {MEMORY_ENTRY_MAX_BYTES} bytes");
        }
        let _guard = self.memory_lock.lock().expect("memory lock poisoned");
        let others: usize = self
            .memory_entries()
            .iter()
            .filter(|(n, _)| n != name)
            .map(|(_, body)| body.len())
            .sum();
        if others + content.len() > MEMORY_TOTAL_MAX_BYTES {
            bail!("memory is full ({MEMORY_TOTAL_MAX_BYTES} bytes); delete entries first");
        }
        self.write(&format!("memory/{name}.md"), content.as_bytes())?;
        self.write_index()
    }

    pub fn memory_read(&self, name: &str) -> anyhow::Result<Option<String>> {
        if !valid_slug(name) {
            bail!("invalid memory name");
        }
        // A swapped-in `memory` symlink must not reach `skills/` or anything else.
        refuse_symlink(&self.root.join("memory"))?;
        Ok(self
            .read(&format!("memory/{name}.md"))?
            .map(|b| String::from_utf8_lossy(&b).into_owned()))
    }

    pub fn memory_delete(&self, name: &str) -> anyhow::Result<bool> {
        if !valid_slug(name) {
            bail!("invalid memory name");
        }
        let _guard = self.memory_lock.lock().expect("memory lock poisoned");
        refuse_symlink(&self.root.join("memory"))?;
        let path = self.root.join(format!("memory/{name}.md"));
        match std::fs::remove_file(path) {
            Ok(()) => {
                self.write_index()?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// `(name, content)` of every entry.
    pub fn memory_all(&self) -> Vec<(String, String)> {
        self.memory_entries()
    }

    /// Index plus entries, for injection as a data block.
    pub fn memory_snapshot(&self) -> String {
        let mut out = String::new();
        for (name, body) in self.memory_entries() {
            out.push_str(&format!("## {name}\n{body}\n"));
        }
        out
    }

    /// Atomically persists the active ACP session metadata with mode 0600.
    pub fn save_acp_session(&self, session: &PersistedAcpSession) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec_pretty(session)?;
        self.write(ACP_SESSION_FILE, &bytes)
    }

    /// Reads the persisted ACP session metadata, returning `Ok(None)` when absent.
    pub fn load_acp_session(&self) -> anyhow::Result<Option<PersistedAcpSession>> {
        let Some(bytes) = self.read(ACP_SESSION_FILE)? else {
            return Ok(None);
        };
        let session = serde_json::from_slice(&bytes)
            .with_context(|| format!("corrupt `{ACP_SESSION_FILE}`"))?;
        Ok(Some(session))
    }

    /// Returns the persisted ACP session only when it matches `(backend, account)`.
    pub fn load_matching_acp_session(
        &self,
        backend: &str,
        account: Option<&str>,
    ) -> Option<PersistedAcpSession> {
        let session = self.load_acp_session().ok()??;
        if session.session_id.is_empty()
            || session.backend != backend
            || session.account.as_deref() != account
        {
            return None;
        }
        Some(session)
    }

    /// Deletes any persisted ACP session metadata file.
    pub fn clear_acp_session(&self) {
        let path = self.root.join(ACP_SESSION_FILE);
        if refuse_symlink(&path).is_err() {
            return;
        }
        let _ = std::fs::remove_file(path);
    }

    /// Where a workflow artifact lives, relative to the store root.
    pub fn artifact_path(design_id: &str, key: &ArtifactKey) -> anyhow::Result<String> {
        if !valid_slug(design_id) {
            bail!("invalid design id");
        }
        let file = match key {
            ArtifactKey::Brief => "brief.md".to_string(),
            ArtifactKey::Draft(n) => format!("drafts/v{n}.md"),
            ArtifactKey::Ledger => "ledger.json".to_string(),
            ArtifactKey::Review { round, panelist } => {
                if !valid_slug(panelist) {
                    bail!("invalid panelist id");
                }
                format!("reviews/r{round}-{panelist}.json")
            }
            ArtifactKey::Final => "final/ARCHITECTURAL_PLAN.md".to_string(),
        };
        Ok(format!("designs/{design_id}/{file}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_is_capped_redacted_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = MainAgentStore::new(dir.path().join("main_agent"));
        let secret = format!("mht_{}", "a".repeat(40));
        store
            .memory_write("pref", &format!("token {secret}"))
            .unwrap();
        assert!(
            !store
                .memory_read("pref")
                .unwrap()
                .unwrap()
                .contains(&secret)
        );
        assert!(store.memory_write("../x", "y").is_err());
        assert!(
            store
                .memory_write("big", &"x".repeat(MEMORY_ENTRY_MAX_BYTES + 1))
                .is_err()
        );
        let chunk = "y ".repeat(MEMORY_ENTRY_MAX_BYTES / 2);
        let mut full = false;
        for i in 0..32 {
            full |= store.memory_write(&format!("e{i}"), &chunk).is_err();
        }
        assert!(full);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &str| {
                std::fs::metadata(store.root().join(p))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777
            };
            assert_eq!(mode(""), 0o700);
            assert_eq!(mode("memory/pref.md"), 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let store = MainAgentStore::new(dir.path().join("main_agent"));
        store.dir("").unwrap();
        std::os::unix::fs::symlink(&outside, store.root().join("designs")).unwrap();
        assert!(store.write("designs/x/brief.md", b"x").is_err());
        std::os::unix::fs::symlink(outside.join("f"), store.root().join("leak")).unwrap();
        assert!(store.write("leak", b"x").is_err());
        assert!(store.read("leak").is_err());
    }

    #[test]
    fn acp_session_roundtrip_permissions_and_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let store = MainAgentStore::new(dir.path().join("main_agent"));
        assert!(store.load_acp_session().unwrap().is_none());

        let saved = PersistedAcpSession {
            session_id: "sess-abc-123".to_string(),
            backend: "agy".to_string(),
            account: Some("work".to_string()),
        };
        store.save_acp_session(&saved).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.root().join(ACP_SESSION_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        assert_eq!(store.load_acp_session().unwrap(), Some(saved.clone()));
        assert_eq!(
            store.load_matching_acp_session("agy", Some("work")),
            Some(saved)
        );
        // Backend mismatch invalidates reuse.
        assert!(
            store
                .load_matching_acp_session("claude", Some("work"))
                .is_none()
        );
        // Account mismatch invalidates reuse.
        assert!(
            store
                .load_matching_acp_session("agy", Some("personal"))
                .is_none()
        );
        assert!(store.load_matching_acp_session("agy", None).is_none());

        store.clear_acp_session();
        assert!(store.load_acp_session().unwrap().is_none());
    }
}
