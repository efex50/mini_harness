//! Which agent each Telegram chat (or forum topic) talks to: the Main Agent or one project.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{bail, ensure};
use harness_core::sync::lock_or_recover;
use serde::{Deserialize, Serialize};

use crate::fleet::store_util::{self, now_unix};
use crate::projects::valid_project_id;

const MAX_ENTRIES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChatTarget {
    Main,
    Project { project_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatTargetEntry {
    pub target: ChatTarget,
    pub set_by: i64,
    pub set_at: u64,
}

type Entries = BTreeMap<String, ChatTargetEntry>;

pub struct ChatTargetStore {
    path: Option<PathBuf>,
    db: Option<Arc<crate::db::ServerDb>>,
    map: Mutex<Entries>,
}

fn key(chat_id: i64, thread_id: Option<i64>) -> String {
    match thread_id {
        Some(thread_id) => format!("{chat_id}:{thread_id}"),
        None => chat_id.to_string(),
    }
}

/// Accepts only the canonical form produced by [`key`] (no `+1`, `007` or `-0`).
pub(crate) fn parse_key(raw: &str) -> Option<(i64, Option<i64>)> {
    let (chat, thread) = match raw.split_once(':') {
        Some((chat, thread)) => (chat, Some(thread.parse().ok()?)),
        None => (raw, None),
    };
    let chat = chat.parse().ok()?;
    (key(chat, thread) == raw).then_some((chat, thread))
}

pub(crate) fn valid_target(target: &ChatTarget) -> bool {
    match target {
        ChatTarget::Main => true,
        ChatTarget::Project { project_id } => valid_project_id(project_id),
    }
}

impl ChatTargetStore {
    /// Loads `path`; `None` keeps everything in memory. Invalid contents are an error so the
    /// file is never silently overwritten.
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        if let Some(p) = path.as_deref()
            && let Some(db) = crate::db::ServerDb::existing_for_store_path(p)?
        {
            return Self::open_with_db(path, db);
        }
        let map: Entries = store_util::load(path.as_deref())?;
        Self::validate_and_build(path, None, map)
    }

    /// Opens a `ChatTargetStore` backed by `db`.
    pub fn open_with_db(
        path: Option<PathBuf>,
        db: Arc<crate::db::ServerDb>,
    ) -> anyhow::Result<Self> {
        let map = db.load_chat_targets()?;
        Self::validate_and_build(path, Some(db), map)
    }

    fn validate_and_build(
        path: Option<PathBuf>,
        db: Option<Arc<crate::db::ServerDb>>,
        map: Entries,
    ) -> anyhow::Result<Self> {
        ensure!(map.len() <= MAX_ENTRIES, "too many chat targets");
        for (raw, entry) in &map {
            if parse_key(raw).is_none() {
                bail!("invalid chat target key `{raw}`");
            }
            ensure!(
                valid_target(&entry.target),
                "invalid project id for chat target `{raw}`"
            );
        }
        Ok(Self {
            path,
            db,
            map: Mutex::new(map),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Entries> {
        lock_or_recover(&self.map, "chat_targets")
    }

    /// Persists `next` first; memory only changes when the write succeeded.
    fn commit(&self, current: &mut Entries, next: Entries) -> Result<(), String> {
        if let Some(ref db) = self.db {
            db.save_chat_targets(&next)
                .map_err(|e| format!("failed to persist chat targets: {e:#}"))?;
        } else {
            store_util::save(self.path.as_deref(), &next)
                .map_err(|e| format!("failed to persist chat targets: {e:#}"))?;
        }
        *current = next;
        Ok(())
    }

    /// Exact `(chat, thread)`, then the chat-wide entry, then [`ChatTarget::Main`].
    pub fn resolve(&self, chat_id: i64, thread_id: Option<i64>) -> ChatTarget {
        let map = self.lock();
        thread_id
            .and_then(|thread_id| map.get(&key(chat_id, Some(thread_id))))
            .or_else(|| map.get(&key(chat_id, None)))
            .map_or(ChatTarget::Main, |entry| entry.target.clone())
    }

    /// An explicit `Main` is stored so a topic can override its chat-wide project.
    pub fn set(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        target: ChatTarget,
        set_by: i64,
    ) -> Result<(), String> {
        if !valid_target(&target) {
            return Err("invalid project id".into());
        }
        let key = key(chat_id, thread_id);
        let mut map = self.lock();
        if !map.contains_key(&key) && map.len() >= MAX_ENTRIES {
            return Err("chat target limit reached".into());
        }
        let mut next = map.clone();
        next.insert(
            key,
            ChatTargetEntry {
                target,
                set_by,
                set_at: now_unix(),
            },
        );
        self.commit(&mut map, next)
    }

    /// Removes exactly this entry, returning whether it existed.
    pub fn clear(&self, chat_id: i64, thread_id: Option<i64>) -> Result<bool, String> {
        let mut map = self.lock();
        let mut next = map.clone();
        if next.remove(&key(chat_id, thread_id)).is_none() {
            return Ok(false);
        }
        self.commit(&mut map, next)?;
        Ok(true)
    }

    /// Removes every entry `keep` rejects and returns them. A failed write is logged, leaves
    /// the store unchanged and returns nothing.
    fn remove_where(
        &self,
        mut keep: impl FnMut(i64, Option<i64>, &ChatTarget) -> bool,
    ) -> Vec<(String, ChatTarget)> {
        let mut map = self.lock();
        let mut next = map.clone();
        let mut removed = Vec::new();
        next.retain(|raw, entry| {
            let kept = parse_key(raw)
                .is_some_and(|(chat_id, thread_id)| keep(chat_id, thread_id, &entry.target));
            if !kept {
                removed.push((raw.clone(), entry.target.clone()));
            }
            kept
        });
        if removed.is_empty() {
            return removed;
        }
        if let Err(err) = self.commit(&mut map, next) {
            eprintln!("[telegram] {err}");
            return Vec::new();
        }
        removed
    }

    /// Drops every mapping to `project_id`, returning the affected `(chat, thread)` pairs.
    pub fn purge_project(&self, project_id: &str) -> Vec<(i64, Option<i64>)> {
        self.remove_where(|_, _, target| {
            !matches!(target, ChatTarget::Project { project_id: p } if p == project_id)
        })
        .iter()
        .filter_map(|(raw, _)| parse_key(raw))
        .collect()
    }

    /// Drops the chat-wide and all topic entries of `chat_id`.
    pub fn purge_chat(&self, chat_id: i64) -> usize {
        self.remove_where(|chat, _, _| chat != chat_id).len()
    }

    /// Startup cleanup (archived projects, revoked chats). Returns `(key, project_id)` of the
    /// removed entries, with `main` for a Main Agent entry. `keep` runs under the store lock
    /// and must not call back into this store.
    pub fn prune_with<F>(&self, keep: F) -> Vec<(String, String)>
    where
        F: FnMut(i64, Option<i64>, &ChatTarget) -> bool,
    {
        self.remove_where(keep)
            .into_iter()
            .map(|(raw, target)| match target {
                ChatTarget::Main => (raw, "main".to_string()),
                ChatTarget::Project { project_id } => (raw, project_id),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(id: &str) -> ChatTarget {
        ChatTarget::Project {
            project_id: id.into(),
        }
    }

    fn memory() -> ChatTargetStore {
        ChatTargetStore::open(None).unwrap()
    }

    #[test]
    fn resolve_falls_back_from_thread_to_chat_to_main() {
        let store = memory();
        assert_eq!(store.resolve(-100, Some(7)), ChatTarget::Main);
        store.set(-100, None, project("alpha"), 1).unwrap();
        assert_eq!(store.resolve(-100, Some(7)), project("alpha"));
        store.set(-100, Some(7), project("beta"), 1).unwrap();
        assert_eq!(store.resolve(-100, Some(7)), project("beta"));
        assert_eq!(store.resolve(-100, Some(8)), project("alpha"));
        assert_eq!(store.resolve(-100, None), project("alpha"));
        store.set(-100, Some(7), ChatTarget::Main, 1).unwrap();
        assert_eq!(store.resolve(-100, Some(7)), ChatTarget::Main);
        assert_eq!(store.clear(-100, Some(7)), Ok(true));
        assert_eq!(store.clear(-100, Some(7)), Ok(false));
        assert_eq!(store.resolve(-100, Some(7)), project("alpha"));
    }

    #[test]
    fn dm_and_group_are_independent() {
        let store = memory();
        store.set(42, None, project("dm"), 42).unwrap();
        assert_eq!(store.resolve(-42, None), ChatTarget::Main);
        store.set(-42, None, project("group"), 42).unwrap();
        assert_eq!(store.resolve(42, None), project("dm"));
        assert_eq!(store.resolve(-42, None), project("group"));
    }

    #[test]
    fn purges_and_prunes() {
        let store = memory();
        store.set(1, None, project("alpha"), 1).unwrap();
        store.set(-2, Some(3), project("alpha"), 1).unwrap();
        store.set(-2, None, project("beta"), 1).unwrap();
        store.set(5, None, ChatTarget::Main, 1).unwrap();

        let mut purged = store.purge_project("alpha");
        purged.sort();
        assert_eq!(purged, vec![(-2, Some(3)), (1, None)]);
        assert_eq!(store.resolve(-2, Some(3)), project("beta"));

        store.set(-2, Some(3), ChatTarget::Main, 1).unwrap();
        assert_eq!(store.purge_chat(-2), 2);
        assert_eq!(store.purge_chat(-2), 0);

        store.set(1, None, project("alpha"), 1).unwrap();
        let removed = store.prune_with(|chat, _, _| chat != 5);
        assert_eq!(removed, vec![("5".to_string(), "main".to_string())]);
        let removed = store.prune_with(|_, _, target| *target != project("alpha"));
        assert_eq!(removed, vec![("1".to_string(), "alpha".to_string())]);
    }

    #[test]
    fn rejects_invalid_ids_and_enforces_the_cap() {
        let store = memory();
        assert!(store.set(1, None, project("../x"), 1).is_err());
        {
            let mut map = store.lock();
            for chat in 0..MAX_ENTRIES as i64 {
                map.insert(
                    key(chat, None),
                    ChatTargetEntry {
                        target: ChatTarget::Main,
                        set_by: 1,
                        set_at: 0,
                    },
                );
            }
        }
        assert!(store.set(-1, None, ChatTarget::Main, 1).is_err());
        assert!(store.set(0, None, project("alpha"), 1).is_ok());
    }

    #[test]
    fn persists_atomically_with_owner_only_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat_targets.json");
        let store = ChatTargetStore::open(Some(path.clone())).unwrap();
        store.set(-100, Some(7), project("alpha"), 9).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(!path.with_extension("tmp").exists());
        let reloaded = ChatTargetStore::open(Some(path)).unwrap();
        assert_eq!(reloaded.resolve(-100, Some(7)), project("alpha"));
    }

    #[test]
    fn failed_write_leaves_memory_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        let store = ChatTargetStore::open(Some(blocker.join("targets.json")));
        // The parent becomes a regular file after opening, so every write fails.
        let store = store.unwrap();
        std::fs::write(&blocker, b"x").unwrap();
        assert!(store.set(1, None, project("alpha"), 1).is_err());
        assert_eq!(store.resolve(1, None), ChatTarget::Main);
    }

    #[test]
    fn load_rejects_non_canonical_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat_targets.json");
        for bad in ["x", "+1", "007", "-0", "1:", "1:2:3", " 1"] {
            let json =
                format!(r#"{{"{bad}":{{"target":{{"kind":"main"}},"set_by":1,"set_at":1}}}}"#);
            std::fs::write(&path, json).unwrap();
            assert!(ChatTargetStore::open(Some(path.clone())).is_err(), "{bad}");
        }
    }
}
