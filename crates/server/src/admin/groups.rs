//! R10: persisted group bindings (delegated RBAC over admin tags). The authorization rules
//! live in [`crate::admin::rbac`].
//!
//! A principal named by at least one binding is *scoped*: it only sees and touches workers
//! whose admin tags satisfy one of its bindings. Principals named by none keep their token
//! level fleet-wide.

use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::fleet::proto::random_hex_secure;
use crate::fleet::store_util;
use crate::fleet::tokens::AdminLevel;

const MAX_BINDINGS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupBinding {
    #[serde(default)]
    pub id: String,
    /// `user:<name|sub|email>`, `group:<oidc group>` or `token:<token id|name>`.
    pub subject: String,
    pub role: AdminLevel,
    /// Admin tags a worker must all carry, e.g. `dept:finance`, `loc:ist`.
    pub scope_tags: Vec<String>,
}

pub struct GroupStore {
    path: Option<PathBuf>,
    bindings: Mutex<Vec<GroupBinding>>,
}

impl GroupStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let bindings = store_util::load(path.as_deref())?;
        Ok(Self {
            path,
            bindings: Mutex::new(bindings),
        })
    }

    pub fn list(&self) -> Vec<GroupBinding> {
        self.bindings.lock().expect("groups lock poisoned").clone()
    }

    pub fn add(&self, mut binding: GroupBinding) -> Result<GroupBinding, String> {
        let valid_subject = ["user:", "group:", "token:"].iter().any(|p| {
            binding
                .subject
                .strip_prefix(p)
                .is_some_and(|rest| !rest.trim().is_empty())
        });
        if !valid_subject || binding.subject.len() > 256 {
            return Err("subject must be user:<x>, group:<x> or token:<x>".to_string());
        }
        if binding.scope_tags.is_empty() {
            return Err("scope_tags must not be empty".to_string());
        }
        binding.scope_tags = crate::fleet::inventory::normalize_tags(&binding.scope_tags)
            .map_err(|e| e.to_string())?;
        binding.id = format!("grp_{}", random_hex_secure(8).map_err(|e| e.to_string())?);
        let mut bindings = self.bindings.lock().expect("groups lock poisoned");
        if bindings.len() >= MAX_BINDINGS {
            return Err(format!("at most {MAX_BINDINGS} bindings"));
        }
        let mut next = bindings.clone();
        next.push(binding.clone());
        // A binding that is not durably stored would silently un-scope after a restart.
        store_util::save(self.path.as_deref(), &next).map_err(|e| format!("{e:#}"))?;
        *bindings = next;
        Ok(binding)
    }

    pub fn remove(&self, id: &str) -> bool {
        let mut bindings = self.bindings.lock().expect("groups lock poisoned");
        let before = bindings.len();
        bindings.retain(|b| b.id != id);
        let removed = bindings.len() != before;
        if removed {
            store_util::save_logged(self.path.as_deref(), &*bindings);
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_persists_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("groups.json");
        let store = GroupStore::open(Some(path.clone())).unwrap();
        let mk = |subject: &str, tags: Vec<String>| GroupBinding {
            id: String::new(),
            subject: subject.into(),
            role: AdminLevel::Viewer,
            scope_tags: tags,
        };
        assert!(store.add(mk("bob", vec!["a".into()])).is_err());
        assert!(store.add(mk("user:bob", vec![])).is_err());
        assert!(store.add(mk("user:bob", vec!["bad tag".into()])).is_err());
        let b = store.add(mk("user:bob", vec!["loc:ist".into()])).unwrap();
        assert_eq!(
            GroupStore::open(Some(path)).unwrap().list(),
            vec![b.clone()]
        );
        assert!(store.remove(&b.id));
        assert!(!store.remove(&b.id));
    }
}
