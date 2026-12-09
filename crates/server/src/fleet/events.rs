//! Internal broadcast events for fleet alerts, approvals, and worker enrollments.
//!
//! Consumed by decoupled subscribers (e.g. the Telegram Bot bridge) alongside `WebhookStore`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Broadcast channel capacity for [`FleetEvent`].
pub const FLEET_EVENT_CHANNEL_CAP: usize = 256;

/// Fleet lifecycle and alert event emitted by `FleetState` and `Rmm`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FleetEvent {
    /// Emitted alongside `WebhookStore::emit` (`worker.offline`, `task.failed`,
    /// `disk.high`, `token.expiring`, `task.interrupted`).
    RmmAlert {
        event: String,
        data: Value,
        ts_ms: u64,
    },
    /// A connected worker requested human approval for a tool/command (`ap-*`).
    WorkerApprovalRequested {
        approval_id: String,
        worker_id: String,
        task_id: Option<String>,
        owner: String,
        title: String,
        created_ms: u64,
    },
    /// A pending remote worker approval was resolved (web, ctl, telegram, or timeout).
    WorkerApprovalResolved {
        approval_id: String,
        worker_id: String,
        allowed: bool,
        by: String,
        source: String,
    },
    /// An unapproved worker attempted to join and is awaiting admin enrollment approval.
    EnrollmentPending {
        worker_id: String,
        hostname: String,
        os: String,
        arch: String,
        peer: String,
        tags: Vec<String>,
        ts_ms: u64,
    },
    /// An agent or operator asked to provision a worker; a human must decide.
    ProvisionRequested {
        id: String,
        name: String,
        #[serde(rename = "request")]
        kind: crate::provision::ProvisionKind,
        origin: String,
        note: String,
        params_hash: String,
        expires_at: u64,
    },
    /// A provision request was approved, denied or cancelled.
    ProvisionResolved {
        id: String,
        approved: bool,
        by: String,
        source: String,
    },
    /// A pending worker enrollment was approved or rejected.
    EnrollmentResolved {
        worker_id: String,
        approved: bool,
        by: String,
    },
    /// A worker connected in `pair` mode and is awaiting admin approval with a pairing code.
    PairingPending {
        pair_id: String,
        pair_code: String,
        fingerprint: String,
        worker_name: Option<String>,
        hostname: String,
        os: String,
        arch: String,
        peer: String,
        tags: Vec<String>,
        expires_at: u64,
        ts_ms: u64,
    },
    /// A pending pairing request was approved, denied, cancelled, or expired.
    PairingResolved {
        pair_id: String,
        worker_id: Option<String>,
        approved: bool,
        by: String,
        source: String,
    },
}
