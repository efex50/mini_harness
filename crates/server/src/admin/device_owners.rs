//! Device owner assignments and observations from worker inventory.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::fleet::store_util;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OwnerSource {
    Manual,
    Observed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceOwner {
    pub worker_id: String,
    pub user_sub: String,
    pub source: OwnerSource,
    pub last_seen: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct OwnerState {
    owners: BTreeMap<String, DeviceOwner>,
    /// Legacy subject-to-name mappings used to recognize users in worker inventory.
    users: BTreeMap<String, String>,
}

pub struct DeviceOwnerStore {
    path: Option<PathBuf>,
    state: Mutex<OwnerState>,
}

impl DeviceOwnerStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let state = store_util::load(path.as_deref())?;
        Ok(Self {
            path,
            state: Mutex::new(state),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, OwnerState> {
        self.state.lock().expect("device owner lock poisoned")
    }

    pub fn list(&self) -> Vec<DeviceOwner> {
        self.lock().owners.values().cloned().collect()
    }

    /// Manual assignment; an empty `user_sub` removes the mapping.
    pub fn set_manual(&self, worker_id: &str, user_sub: &str, now: u64) {
        let mut state = self.lock();
        if user_sub.is_empty() {
            state.owners.remove(worker_id);
        } else {
            state.owners.insert(
                worker_id.to_string(),
                DeviceOwner {
                    worker_id: worker_id.to_string(),
                    user_sub: user_sub.to_string(),
                    source: OwnerSource::Manual,
                    last_seen: now,
                },
            );
        }
        store_util::save_logged(self.path.as_deref(), &*state);
    }

    /// Derives an owner from the inventory's logged-in users; never overrides a manual one.
    /// This is informational only and grants no access.
    pub fn observe(&self, worker_id: &str, logged_in: &[String], now: u64) {
        let mut state = self.lock();
        if state
            .owners
            .get(worker_id)
            .is_some_and(|o| o.source == OwnerSource::Manual)
        {
            return;
        }
        let known = |name: &str| {
            state
                .users
                .iter()
                .find(|(_, upn)| {
                    upn.eq_ignore_ascii_case(name)
                        || upn
                            .split('@')
                            .next()
                            .is_some_and(|local| local.eq_ignore_ascii_case(name))
                })
                .map(|(sub, _)| sub.clone())
        };
        let humans = || logged_in.iter().filter(|u| u.as_str() != "root");
        let Some(user_sub) = humans()
            .find_map(|u| known(u))
            .or_else(|| humans().next().map(|u| format!("local:{u}")))
        else {
            return;
        };
        state.owners.insert(
            worker_id.to_string(),
            DeviceOwner {
                worker_id: worker_id.to_string(),
                user_sub,
                source: OwnerSource::Observed,
                last_seen: now,
            },
        );
        store_util::save_logged(self.path.as_deref(), &*state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_owner_mapping_prefers_manual() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("device_owners.json");
        std::fs::write(
            &path,
            r#"{"owners":{},"users":{"sub-ada":"ada@example.com"}}"#,
        )
        .unwrap();
        let store = DeviceOwnerStore::open(Some(path.clone())).unwrap();
        store.observe("w1", &["root".into(), "ada".into()], 1);
        assert_eq!(store.list()[0].user_sub, "sub-ada");
        assert_eq!(store.list()[0].source, OwnerSource::Observed);
        store.observe("w2", &["bob".into()], 1);
        assert_eq!(store.list()[1].user_sub, "local:bob");
        store.set_manual("w1", "sub-eve", 2);
        store.observe("w1", &["ada".into()], 3);
        assert_eq!(store.list()[0].user_sub, "sub-eve");
        store.set_manual("w1", "", 4);
        assert_eq!(store.list().len(), 1);

        let reopened = DeviceOwnerStore::open(Some(path)).unwrap();
        assert_eq!(reopened.list(), store.list());
        reopened.observe("w3", &["ada".into()], 5);
        assert_eq!(reopened.list()[1].user_sub, "sub-ada");
    }
}
