//! Pending tool approvals, bound to the hash of what the user was shown.

use std::collections::VecDeque;
use std::fmt;

use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};

use crate::api::ApprovalDecision;

/// Lowercase hex SHA-256, used for `diff_hash` and lock keys.
pub fn sha256_hex(data: &[u8]) -> String {
    digest(&SHA256, data)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalView {
    pub id: u64,
    pub tool: String,
    pub summary: String,
    pub diff_hash: Option<String>,
    pub diff_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalError {
    Unknown {
        id: u64,
    },
    /// The decision refers to something other than the pending diff.
    StaleHash {
        id: u64,
    },
    /// An edited approval for a request that has no diff.
    NothingToEdit {
        id: u64,
    },
}

impl fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown { id } => write!(f, "approval #{id} is no longer pending"),
            Self::StaleHash { id } => write!(
                f,
                "approval #{id} changed since it was shown; review the new diff and decide again"
            ),
            Self::NothingToEdit { id } => write!(
                f,
                "approval #{id} has no diff to edit; use allow once, allow session or deny"
            ),
        }
    }
}

impl std::error::Error for ApprovalError {}

#[derive(Debug, Default)]
pub struct ApprovalQueue {
    pending: VecDeque<ApprovalView>,
}

impl ApprovalQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues a request. Re-using a pending id replaces that request in place.
    pub fn push(&mut self, view: ApprovalView) {
        match self.pending.iter_mut().find(|p| p.id == view.id) {
            Some(existing) => *existing = view,
            None => self.pending.push_back(view),
        }
    }

    pub fn get(&self, id: u64) -> Option<&ApprovalView> {
        self.pending.iter().find(|p| p.id == id)
    }

    pub fn pending(&self) -> impl Iterator<Item = &ApprovalView> {
        self.pending.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Removes and returns the request if `shown_hash` matches its current diff hash.
    pub fn decide(
        &mut self,
        id: u64,
        shown_hash: Option<&str>,
        decision: &ApprovalDecision,
    ) -> Result<ApprovalView, ApprovalError> {
        let unknown = ApprovalError::Unknown { id };
        let index = self
            .pending
            .iter()
            .position(|p| p.id == id)
            .ok_or_else(|| unknown.clone())?;
        let expected = self.pending[index].diff_hash.as_deref();
        if expected != shown_hash {
            return Err(ApprovalError::StaleHash { id });
        }
        if expected.is_none() && matches!(decision, ApprovalDecision::AllowEdited { .. }) {
            return Err(ApprovalError::NothingToEdit { id });
        }
        self.pending.remove(index).ok_or(unknown)
    }

    pub fn drain(&mut self) -> Vec<ApprovalView> {
        self.pending.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(id: u64, diff: Option<&str>) -> ApprovalView {
        ApprovalView {
            id,
            tool: "edit".into(),
            summary: "edit a.rs".into(),
            diff_hash: diff.map(|d| sha256_hex(d.as_bytes())),
            diff_path: diff.map(|_| "a.rs".into()),
        }
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn stale_hash_is_rejected_and_request_stays_pending() {
        let mut queue = ApprovalQueue::new();
        queue.push(view(1, Some("old")));
        let shown = queue.get(1).unwrap().diff_hash.clone();
        queue.push(view(1, Some("new")));
        for hash in [shown.as_deref(), None] {
            assert_eq!(
                queue.decide(1, hash, &ApprovalDecision::AllowOnce),
                Err(ApprovalError::StaleHash { id: 1 })
            );
        }
        let current = queue.get(1).unwrap().diff_hash.clone();
        assert!(
            queue
                .decide(1, current.as_deref(), &ApprovalDecision::AllowOnce)
                .is_ok()
        );
        assert_eq!(
            queue.decide(1, current.as_deref(), &ApprovalDecision::AllowOnce),
            Err(ApprovalError::Unknown { id: 1 })
        );
    }

    #[test]
    fn requests_without_diff_need_no_hash_and_cannot_be_edited() {
        let mut queue = ApprovalQueue::new();
        queue.push(view(2, None));
        let edited = ApprovalDecision::AllowEdited {
            content: "x".into(),
        };
        assert_eq!(
            queue.decide(2, None, &edited),
            Err(ApprovalError::NothingToEdit { id: 2 })
        );
        assert!(queue.decide(2, Some("h"), &ApprovalDecision::Deny).is_err());
        assert!(queue.decide(2, None, &ApprovalDecision::Deny).is_ok());
        assert!(queue.is_empty());
    }
}
