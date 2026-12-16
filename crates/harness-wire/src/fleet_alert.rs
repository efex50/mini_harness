//! Public projection of one fleet alert: the data of the `event: alert` SSE frame on
//! `/api/events`.
//!
//! The server builds a [`FleetAlert`] from its internal fleet events after scope/level filtering
//! and id sanitising. It is a *display* projection: it never carries commands, file paths,
//! stdout/stderr, prompt text, token secrets, peer IPs or pairing codes — only a short title/body
//! sentence, a de-duplication `tag` and (when the alert concerns one worker) a sanitised worker id.
//!
//! - `kind` stays a free `String`. The nine well-known kinds live in [`kinds`]; the server also
//!   passes unknown RMM event names through (sanitised), so `kind` is its own "Unknown" fallback and
//!   a newer server never breaks an older client. Use [`FleetAlert::is_known_kind`] to branch.
//! - `ts_ms` is absent for `provision.requested` (the underlying event carries no timestamp).
//! - `worker_id` is absent for kinds without a worker (`token.expiring`, `provision.requested`,
//!   `pairing.pending`, and `task.failed` / unknown alerts that do not name one).
//!
//! Decoding is lenient: every field defaults, unknown fields are ignored.

use serde::{Deserialize, Serialize};

/// Well-known alert kinds (the `kind` field of [`FleetAlert`]).
pub mod kinds {
    pub const WORKER_OFFLINE: &str = "worker.offline";
    pub const DISK_HIGH: &str = "disk.high";
    pub const TASK_FAILED: &str = "task.failed";
    pub const TASK_INTERRUPTED: &str = "task.interrupted";
    pub const TOKEN_EXPIRING: &str = "token.expiring";
    pub const APPROVAL_REQUESTED: &str = "approval.requested";
    pub const ENROLLMENT_PENDING: &str = "enrollment.pending";
    pub const PROVISION_REQUESTED: &str = "provision.requested";
    pub const PAIRING_PENDING: &str = "pairing.pending";
}

/// All well-known kinds from [`kinds`].
pub const KNOWN_KINDS: &[&str] = &[
    kinds::WORKER_OFFLINE,
    kinds::DISK_HIGH,
    kinds::TASK_FAILED,
    kinds::TASK_INTERRUPTED,
    kinds::TOKEN_EXPIRING,
    kinds::APPROVAL_REQUESTED,
    kinds::ENROLLMENT_PENDING,
    kinds::PROVISION_REQUESTED,
    kinds::PAIRING_PENDING,
];

/// Public projection of one fleet alert (SSE `event: alert` data on `/api/events`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FleetAlert {
    pub kind: String,
    pub title: String,
    pub body: String,
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts_ms: Option<u64>,
}

impl FleetAlert {
    /// `true` when `kind` is one of [`KNOWN_KINDS`].
    pub fn is_known_kind(&self) -> bool {
        KNOWN_KINDS.contains(&self.kind.as_str())
    }
}
