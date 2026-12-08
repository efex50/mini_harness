//! Persistent poller offset (`telegram_state.json`), crash-replay deduplication ring,
//! and singleton `flock` guard (`telegram.lock`).

use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};

use crate::fleet::store_util;

pub const STATE_FILE_NAME: &str = "telegram_state.json";
pub const LOCK_FILE_NAME: &str = "telegram.lock";
pub const DEDUP_RING_CAPACITY: usize = 512;

/// Persisted Telegram poller state (`0600` atomic replace via `store_util`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramStateFile {
    #[serde(default)]
    pub last_update_id: Option<i64>,
}

/// Manages `last_update_id` persistence and in-memory crash-replay deduplication.
pub struct UpdateStateStore {
    path: Option<PathBuf>,
    state: TelegramStateFile,
    dedup: UpdateDedupRing,
}

impl UpdateStateStore {
    pub fn open(data_dir: Option<&Path>) -> anyhow::Result<Self> {
        let path = data_dir.map(|d| d.join(STATE_FILE_NAME));
        let state: TelegramStateFile = store_util::load(path.as_deref())?;
        Ok(Self {
            path,
            state,
            dedup: UpdateDedupRing::new(DEDUP_RING_CAPACITY),
        })
    }

    /// Next `offset` parameter to pass to `getUpdates` (`last_update_id + 1`).
    pub fn next_offset(&self) -> Option<i64> {
        self.state.last_update_id.map(|id| id.saturating_add(1))
    }

    pub fn last_update_id(&self) -> Option<i64> {
        self.state.last_update_id
    }

    /// Returns `true` if `update_id` has not been processed in this session AND is strictly
    /// newer than the persisted `last_update_id` (deduplicating crash replays).
    pub fn accept_update(&mut self, update_id: i64) -> bool {
        if self
            .state
            .last_update_id
            .is_some_and(|persisted| update_id <= persisted)
        {
            return false;
        }
        self.dedup.mark_if_new(update_id)
    }

    /// Advances `last_update_id` and persists it atomically to disk (`0600`).
    pub fn commit_update_id(&mut self, update_id: i64) -> anyhow::Result<()> {
        let next = match self.state.last_update_id {
            Some(prev) => prev.max(update_id),
            None => update_id,
        };
        if self.state.last_update_id != Some(next) {
            self.state.last_update_id = Some(next);
            store_util::save(self.path.as_deref(), &self.state)?;
        }
        Ok(())
    }
}

/// Bounded 512-entry deduplication ring for `update_id`s.
pub struct UpdateDedupRing {
    cap: usize,
    order: VecDeque<i64>,
    set: HashSet<i64>,
}

impl UpdateDedupRing {
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            order: VecDeque::with_capacity(cap),
            set: HashSet::with_capacity(cap),
        }
    }

    /// Inserts `id` and returns `true` if it was not already present.
    pub fn mark_if_new(&mut self, id: i64) -> bool {
        if !self.set.insert(id) {
            return false;
        }
        if self.order.len() >= self.cap
            && let Some(evicted) = self.order.pop_front()
        {
            self.set.remove(&evicted);
        }
        self.order.push_back(id);
        true
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
}

/// Exclusive non-blocking singleton lock on `<data>/telegram.lock` held for the lifetime of
/// `TelegramHub` in polling mode.
pub struct PollerLock {
    _file: File,
    path: PathBuf,
}

impl PollerLock {
    pub fn acquire(data_dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir).with_context(|| {
            format!(
                "failed to create telegram data directory {}",
                data_dir.display()
            )
        })?;
        let path = data_dir.join(LOCK_FILE_NAME);
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(&path)
            .with_context(|| format!("failed to open telegram lock {}", path.display()))?;

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    bail!(
                        "another Telegram poller instance already holds {}",
                        path.display()
                    );
                }
                return Err(err)
                    .with_context(|| format!("failed to acquire flock on {}", path.display()));
            }
        }

        Ok(Self { _file: file, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}
