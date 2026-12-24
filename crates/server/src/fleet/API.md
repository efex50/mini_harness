<!-- synced_at: 18a5c08 -->

### fleet

[Source](../../src/fleet/mod.rs)

→ [crates/harness-agent/API.md#fleet](../../../harness-agent/API.md#fleet-cratefleet)

`pub use events::FleetEvent`

`pub use server::AdminCore`

#### LeaseGrantRequest

Body of `POST /api/workers/:id/leases`. The owner is not client supplied.

```rust
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseGrantRequest {
    pub task_id: String,
    pub capability: String,
    pub ttl_secs: Option<u64>,
    pub max_uses: Option<u32>,
}
```

### fleet::audit

[Source](../../src/fleet/audit.rs)

```rust
pub const DEFAULT_AUDIT_MAX_BYTES: u64;
pub const DEFAULT_AUDIT_KEEP_FILES: usize = 5;
pub const AUDIT_RING_CAPACITY: usize = 2000;
pub const AUDIT_TEXT_MAX_CHARS: usize = 2000;
pub const DENIAL_BURST_LIMIT: u32 = 5;
pub const DENIAL_WINDOW: Duration;
pub const DENIAL_MAX_TRACKED_IPS: usize = 4096;
pub const DENIAL_GLOBAL_LIMIT: u32 = 60;
pub fn denial_key(ip: IpAddr) -> IpAddr;
pub fn truncate_detail(s: &str) -> String;
pub fn default_audit_path_for(token_store: &Path) -> PathBuf;
```

- `DEFAULT_AUDIT_MAX_BYTES` — Default maximum size of the active audit file before rotation (10 MiB).
- `DENIAL_BURST_LIMIT` — Individually recorded denials per peer IP per window before coalescing kicks in.

#### AuditOutcome

Outcome of an audited action.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditOutcome {
    Ok,
    Error,
    Denied,
}
```

#### AuditActor

Who performed an audited action.

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditActor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_level: Option<String>,
}
```

```rust
impl AuditActor {
    pub fn admin_level(mut self, level: impl Into<String>) -> Self;
    pub fn new(role: impl Into<String>) -> Self;
    pub fn token(mut self, id: impl Into<String>, name: impl Into<String>) -> Self;
    pub fn peer(mut self, peer: SocketAddr) -> Self;
    pub fn peer_str(mut self, peer: impl Into<String>) -> Self;
    pub fn system() -> Self;
}
```

#### AuditRecord

One audit log line.

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditRecord {
    pub seq: u64,
    pub ts_ms: u64,
    pub action: String,
    pub outcome: AuditOutcome,
    pub actor: AuditActor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub detail: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
```

#### AuditQuery

Query filter for `AuditLog::recent`.

```rust
#[derive(Debug, Clone, Default)]
pub struct AuditQuery {
    pub limit: usize,
    pub action_prefix: Option<String>,
    pub contains: Option<String>,
    pub outcome: Option<AuditOutcome>,
    pub before_seq: Option<u64>,
}
```

#### SuppressedDenials

Summary of denials that were suppressed for one peer IP in one window.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuppressedDenials {
    pub ip: IpAddr,
    pub global: bool,
    pub roles: Vec<String>,
    pub count: u64,
}
```

#### DenialCoalescer

Per-IP rate limiter for unauthenticated denial records (bounded, time injected by caller).  The first `limit` denials per IP per `window` are recorded normally; further ones are counted and later reported as a single `SuppressedDenials` summary.

```rust
pub struct DenialCoalescer { /* opaque */ }
```

```rust
impl DenialCoalescer {
    pub fn new(limit: u32, window: Duration, max_entries: usize) -> Self;
    pub fn with_global_limit(mut self, limit: u32) -> Self;
    pub fn window(&self) -> Duration;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn observe(&mut self, ip: IpAddr, role: &str, now: Instant) -> DenialDecision;
}
```

#### DenialDecision

Result of `DenialCoalescer::observe`.

```rust
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DenialDecision {
    pub record: bool,
    pub suppressed: Vec<SuppressedDenials>,
}
```

#### AuditLog

Thread-safe audit log. Cheap to share via `Arc`.

```rust
pub struct AuditLog { /* opaque */ }
```

```rust
impl AuditLog {
    pub fn open_with_db(path: impl Into<PathBuf>, db: Arc<ServerDb>) -> anyhow::Result<Self>;
    pub fn attach_db(&self, db: Arc<ServerDb>) -> anyhow::Result<usize>;
    pub fn sync_index_with_db(&self, db: &ServerDb) -> anyhow::Result<usize>;
    pub fn query_indexed(&self, q: &AuditQuery) -> anyhow::Result<Vec<AuditRecord>>;
    pub fn query_indexed_with_db( &self, db: &ServerDb, q: &AuditQuery, ) -> anyhow::Result<Vec<AuditRecord>>;
}
```

- `open_with_db` — Opens an append-only JSONL audit log at `path` and attaches `db` for `audit_index`.

```rust
impl std::fmt::Debug for AuditLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
```

```rust
impl AuditLog {
    pub fn memory() -> Self;
    pub fn open(path: impl Into<PathBuf>) -> anyhow::Result<Self>;
    pub fn open_with( path: impl Into<PathBuf>, max_bytes: u64, keep_files: usize, ) -> anyhow::Result<Self>;
    pub fn set_denial_coalescing(&self, limit: u32, window: Duration);
    pub fn prune_rotated(&self, max_age: Duration) -> usize;
    pub fn path(&self) -> Option<PathBuf>;
    pub fn write_errors(&self) -> u64;
    pub fn record( &self, action: &str, outcome: AuditOutcome, actor: AuditActor, target: Option<String>, detail: Value, error: Option<String>, ) -> AuditRecord;
    pub fn ok(&self, action: &str, actor: AuditActor, target: Option<String>, detail: Value);
    pub fn error( &self, action: &str, actor: AuditActor, target: Option<String>, detail: Value, error: impl Into<String>, );
    pub fn denied( &self, action: &str, actor: AuditActor, target: Option<String>, detail: Value, reason: impl Into<String>, );
    pub fn denied_coalesced( &self, action: &str, actor: AuditActor, ip: IpAddr, detail: Value, reason: impl Into<String>, );
    pub fn denied_coalesced_at( &self, action: &str, actor: AuditActor, ip: IpAddr, detail: Value, reason: impl Into<String>, now: Instant, );
    pub fn recent(&self, q: &AuditQuery) -> Vec<AuditRecord>;
}
```

- `memory` — In-memory only audit log (no persistence). Used by tests and when disabled.
- `prune_rotated` — Deletes rotated files (`<path>.N`) last written more than `max_age` ago; returns how many.
- `record` — Records one audit event and returns the stored record.
- `recent` — Returns matching records from the in-memory ring, newest first.

Related server types — [`ServerDb`](../db/API.md#serverdb).

### fleet::events

[Source](../../src/fleet/events.rs)

```rust
pub const FLEET_EVENT_CHANNEL_CAP: usize = 256;
```

#### FleetEvent

Fleet lifecycle and alert event emitted by `FleetState` and `Rmm`.

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FleetEvent {
    RmmAlert { event: String, data: Value, ts_ms: u64, },
    WorkerApprovalRequested { approval_id: String, worker_id: String, task_id: Option<String>, owner: String, title: String, created_ms: u64, },
    WorkerApprovalResolved { approval_id: String, worker_id: String, allowed: bool, by: String, source: String, },
    EnrollmentPending { worker_id: String, hostname: String, os: String, arch: String, peer: String, tags: Vec<String>, ts_ms: u64, },
    ProvisionRequested { id: String, name: String, #[serde(rename = "request")] kind: crate::provision::ProvisionKind, origin: String, note: String, params_hash: String, expires_at: u64, },
    ProvisionResolved { id: String, approved: bool, by: String, source: String, },
    EnrollmentResolved { worker_id: String, approved: bool, by: String, },
    PairingPending { pair_id: String, pair_code: String, fingerprint: String, worker_name: Option<String>, hostname: String, os: String, arch: String, peer: String, tags: Vec<String>, expires_at: u64, ts_ms: u64, },
    PairingResolved { pair_id: String, worker_id: Option<String>, approved: bool, by: String, source: String, },
}
```

Related server types — [`ProvisionKind`](../provision/API.md#provisionkind).

### fleet::httpc

[Source](../../src/fleet/httpc.rs)

→ [crates/harness-core/API.md#httpc](../../../harness-core/API.md#httpc)

### fleet::inventory

[Source](../../src/fleet/inventory.rs)

```rust
pub const MAX_NOTES_LEN: usize = 2000;
pub const MAX_TAGS: usize = 32;
pub const MAX_TAG_LEN: usize = 64;
pub const MAX_PENDING_WORKERS: usize = 200;
pub const MAX_INVENTORY_RECORDS: usize = 1000;
pub const MAX_INVENTORY_BYTES: usize;
pub const MAX_HOSTNAME_LEN: usize = 128;
pub fn effective_tags(hello: &[String], extra: &[String], removed: &[String]) -> Vec<String>;
pub fn normalize_tags(raw: &[String]) -> anyhow::Result<Vec<String>>;
pub fn default_inventory_path_for(token_store: &Path) -> PathBuf;
pub fn csv_cell(raw: &str) -> String;
pub fn inventory_csv(rows: &[(String, DetailedInventory)], software: bool) -> String;
```

#### IdentityStatus

Cryptographic identity status for an activated worker.

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityStatus {
    Active,
    Frozen,
    Revoked,
}
```

#### WorkerRecord

Persisted record of one worker id that has ever connected.

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerRecord {
    pub id: String,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub extra_tags: Vec<String>,
    #[serde(default)]
    pub removed_tags: Vec<String>,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub last_peer: String,
    #[serde(default)]
    pub first_seen: u64,
    #[serde(default)]
    pub last_seen: u64,
    #[serde(default)]
    pub total_connected_secs: u64,
    #[serde(default)]
    pub last_disconnect_reason: Option<String>,
    #[serde(default = "default_true")]
    pub approved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_since: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_pubkey: Option<String>,
    #[serde(default)]
    pub identity_status: IdentityStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated_by_token_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated_by_token_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_tags: Option<Vec<String>>,
}
```

```rust
impl WorkerRecord {
    pub fn effective_tags(&self) -> Vec<String>;
}
```

#### WorkerInventory

Thread-safe inventory of known workers with optional JSON persistence.

```rust
pub struct WorkerInventory { /* opaque */ }
```

```rust
impl WorkerInventory {
    pub fn memory() -> Self;
    pub fn open(path: impl Into<PathBuf>) -> anyhow::Result<Self>;
    pub fn is_persistent(&self) -> bool;
    pub fn ensure_activation_capacity(&self, will_be_pending: bool) -> anyhow::Result<()>;
    pub fn record_connect(&self, info: &WorkerInfo, now: u64) -> anyhow::Result<Vec<String>>;
    pub fn record_pending(&self, info: &WorkerInfo, now: u64) -> anyhow::Result<WorkerRecord>;
    pub fn is_approved(&self, id: &str) -> bool;
    pub fn has_identity(&self, id: &str) -> bool;
    pub fn is_identity_active(&self, id: &str) -> bool;
    pub fn register_activated_worker( &self, requested_name: Option<&str>, hostname: &str, os: &str, arch: &str, version: &str, peer: &str, pubkey_b64: &str, token_id: &str, token_name: &str, approved_tags: Vec<String>, hello_tags: Vec<String>, approved: bool, now: u64, ) -> anyhow::Result<WorkerRecord>;
    pub fn reactivate_worker_identity( &self, worker_id: &str, new_pubkey_b64: &str, token_id: &str, token_name: &str, now: u64, ) -> anyhow::Result<Option<WorkerRecord>>;
    pub fn rotate_worker_pubkey( &self, worker_id: &str, expected_old_pubkey: &str, new_pubkey_b64: &str, ) -> anyhow::Result<WorkerRecord>;
    pub fn set_identity_status( &self, worker_id: &str, new_status: IdentityStatus, ) -> anyhow::Result<Option<WorkerRecord>>;
    pub fn set_approved_tags( &self, worker_id: &str, approved_tags: Option<&[String]>, ) -> anyhow::Result<Option<WorkerRecord>>;
    pub fn approve(&self, id: &str) -> Option<WorkerRecord>;
    pub fn approve_pending(&self, id: &str) -> Option<(WorkerRecord, bool)>;
    pub fn touch(&self, id: &str, now: u64);
    pub fn record_disconnect(&self, id: &str, reason: &str, now: u64);
    pub fn get(&self, id: &str) -> Option<WorkerRecord>;
    pub fn list(&self) -> Vec<WorkerRecord>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn patch( &self, id: &str, extra_tags: Option<&[String]>, removed_tags: Option<&[String]>, notes: Option<&str>, ) -> anyhow::Result<Option<WorkerRecord>>;
    pub fn forget(&self, id: &str) -> bool;
    pub fn live_total_secs(rec: &WorkerRecord, now: u64) -> u64;
    pub fn save(&self);
}
```

- `ensure_activation_capacity` — Pre-checks that a brand-new activation (and, when it will need approval, a pending queue slot) would fit. Used before redeeming a single-use activation token so a `capacity` refusal does not burn the token (neon review; the authoritative check still runs inside `register_activated_worker` under the inventory lock).
- `record_connect` — Records a (re)connection and returns the effective tags for the live worker.  Fails (G10) when a brand-new worker id would exceed the inventory capacity.
- `record_pending` — Records or refreshes a pending-approval worker without marking it connected.  If an admin concurrently approved the worker before this call took the lock, the existing `approved = true` state is preserved. Fails (G10) when a brand-new pending worker would exceed the pending-queue or inventory capacity.
- `is_approved` — Returns `true` if `id` is present in the inventory and approved.
- `has_identity` — Returns `true` if `id` is present in the inventory and has a bound Ed25519 identity.
- `is_identity_active` — Returns `true` if `id` has a bound Ed25519 identity whose status is `Active`.
- `approve` — Approves a worker record, clearing `pending_since`. Returns `None` if unknown.
- `patch` — Updates admin-managed overrides. `None` leaves a field unchanged. Returns the new record.
- `forget` — Forgets a worker. Returns `true` if a record was removed.

#### WorkerInventoryView

Merged online/offline view of one known worker, as served by `GET /api/workers`.

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerInventoryView {
    pub id: String,
    pub status: String,
    pub online: bool,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub version_mismatch: bool,
    pub tags: Vec<String>,
    pub hello_tags: Vec<String>,
    pub extra_tags: Vec<String>,
    pub removed_tags: Vec<String>,
    pub notes: String,
    pub last_peer: String,
    pub first_seen: u64,
    pub last_seen: u64,
    pub offline_secs: Option<u64>,
    pub total_connected_secs: u64,
    pub last_disconnect_reason: Option<String>,
    pub connected_secs: Option<u64>,
    pub rtt_ms: Option<u64>,
    pub active_tasks: usize,
    pub inflight: usize,
    pub draining: bool,
    pub control: bool,
    pub prompt: bool,
    #[serde(default)]
    pub shell_pty: bool,
    #[serde(default)]
    pub introspect: bool,
    #[serde(default)]
    pub shell_reattach: bool,
    #[serde(default)]
    pub remote_approval: bool,
    #[serde(default)]
    pub sessions: bool,
    #[serde(default)]
    pub files: bool,
    #[serde(default)]
    pub upload: bool,
    pub permission: Option<String>,
    pub cwd: Option<String>,
    pub token_name: Option<String>,
    #[serde(default = "default_true")]
    pub approved: bool,
    #[serde(default)]
    pub pending_since: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<WorkerHealth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_age_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub health_history: Vec<crate::fleet::registry::HealthSample>,
    #[serde(default)]
    pub has_identity: bool,
    #[serde(default)]
    pub identity_status: IdentityStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated_by_token_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated_by_token_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_tags: Option<Vec<String>>,
}
```

#### DetailedInventoryStore

Latest `DetailedInventory` per worker, persisted next to the token store.

```rust
pub struct DetailedInventoryStore { /* opaque */ }
```

```rust
impl DetailedInventoryStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self>;
    pub fn get(&self, worker_id: &str) -> Option<DetailedInventory>;
    pub fn all(&self) -> std::collections::BTreeMap<String, DetailedInventory>;
    pub fn apply_reply(&self, worker_id: &str, reply: &serde_json::Value) -> anyhow::Result<bool>;
    pub fn forget(&self, worker_id: &str);
}
```

- `apply_reply` — Applies a `worker/inventory_collect` reply. Returns `true` when the content changed.

Related server types — [`HealthSample`](#healthsample).

Workspace types → [crates/harness-core/API.md#DetailedInventory](../../../harness-core/API.md#detailedinventory), [crates/harness-core/API.md#WorkerHealth](../../../harness-core/API.md#workerhealth), [crates/harness-core/API.md#WorkerInfo](../../../harness-core/API.md#workerinfo).

### fleet::pairing

[Source](../../src/fleet/pairing.rs)

```rust
pub fn pair_code_hint(code: &str) -> String;
```

#### PairDecision

Admin decision delivered to a waiting `worker --pair` connection.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairDecision {
    Approved { worker_id: String, approved_tags: Vec<String>, },
    Denied { by: String, source: String, },
}
```

#### PairingView

Public view of a pending device pairing request.

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairingView {
    pub id: String,
    pub pair_code: String,
    pub fingerprint: String,
    pub worker_name: Option<String>,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub peer: String,
    pub tags: Vec<String>,
    pub created_at: u64,
    pub expires_at: u64,
}
```

```rust
impl PairingView {
    pub fn public(&self) -> PairingPublicView;
}
```

#### PairingPublicView

Admin HTTP view of a pending pairing: like `PairingView` but without the plaintext `pair_code` (only `pair_code_hint`). Never add the full code here.

```rust
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PairingPublicView {
    pub id: String,
    pub pair_code_hint: String,
    pub fingerprint: String,
    pub worker_name: Option<String>,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub peer: String,
    pub tags: Vec<String>,
    pub created_at: u64,
    pub expires_at: u64,
}
```

#### CreatePairingParams

Parameters required to create a pending pairing entry.

```rust
#[derive(Debug, Clone)]
pub struct CreatePairingParams {
    pub pubkey_b64: String,
    pub fingerprint: String,
    pub worker_name: Option<String>,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub peer: SocketAddr,
    pub tags: Vec<String>,
}
```

#### CreatedPairing

Result of creating a pending pairing entry.

```rust
pub struct CreatedPairing {
    pub view: PairingView,
    pub decision_rx: oneshot::Receiver<PairDecision>,
}
```

#### PendingPairing

Pending pairing entry stored in `PairingStore` and returned upon single-use take.

```rust
pub struct PendingPairing {
    pub id: String,
    pub pair_code: String,
    pub pair_code_canonical: String,
    pub pubkey_b64: String,
    pub fingerprint: String,
    pub worker_name: Option<String>,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub peer: SocketAddr,
    pub tags: Vec<String>,
    pub created_at: u64,
    pub expires_at: u64,
    pub decision_tx: oneshot::Sender<PairDecision>,
}
```

```rust
impl PendingPairing {
    pub fn view(&self) -> PairingView;
}
```

#### PairCreateError

Error returned when a new pairing request cannot be accepted.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairCreateError {
    CapacityFull,
    PerIpCapacityFull,
    AlreadyPending,
    RngFailed(String),
}
```

```rust
impl fmt::Display for PairCreateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl std::error::Error for PairCreateError {

}
```

#### PairResolveError

Error returned when resolving (approving/denying) a pending pairing request.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairResolveError {
    NotFound,
    Expired,
    CodeMismatch,
    FingerprintMismatch,
    WorkerDisconnected,
}
```

```rust
impl fmt::Display for PairResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl std::error::Error for PairResolveError {

}
```

#### PairingStore

Thread-safe in-memory store for pending device-pairing requests.

```rust
#[derive(Default)]
pub struct PairingStore { /* opaque */ }
```

```rust
impl PairingStore {
    pub fn new() -> Self;
    pub fn has_capacity_for_ip(&self, ip: IpAddr, pubkey_b64: &str) -> Result<(), PairCreateError>;
    pub fn has_capacity_for_ip_at( &self, ip: IpAddr, pubkey_b64: &str, now: u64, ) -> Result<(), PairCreateError>;
    pub fn create( &self, params: CreatePairingParams, ttl_secs: u64, ) -> Result<CreatedPairing, PairCreateError>;
    pub fn create_at( &self, params: CreatePairingParams, ttl_secs: u64, now: u64, ) -> Result<CreatedPairing, PairCreateError>;
    pub fn list(&self) -> Vec<PairingView>;
    pub fn list_at(&self, now: u64) -> Vec<PairingView>;
    pub fn pending_count(&self) -> usize;
    pub fn pending_count_at(&self, now: u64) -> usize;
    pub fn cancel_if_present(&self, id: &str) -> Option<PairingView>;
    pub fn expire_if_present(&self, id: &str) -> Option<PairingView>;
    pub fn sweep_expired(&self) -> Vec<PairingView>;
    pub fn sweep_expired_at(&self, now: u64) -> Vec<PairingView>;
    pub fn take_by_id( &self, id: &str, expected_code: Option<&str>, expected_fingerprint: Option<&str>, ) -> Result<PendingPairing, PairResolveError>;
    pub fn take_by_id_at( &self, id: &str, expected_code: Option<&str>, expected_fingerprint: Option<&str>, now: u64, ) -> Result<PendingPairing, PairResolveError>;
    pub fn take_by_code( &self, raw_code: &str, expected_fingerprint: Option<&str>, ) -> Result<PendingPairing, PairResolveError>;
    pub fn take_by_code_at( &self, raw_code: &str, expected_fingerprint: Option<&str>, now: u64, ) -> Result<PendingPairing, PairResolveError>;
}
```

- `pending_count` — Returns the count of currently active (non-expired) pending pairings.
- `sweep_expired` — Sweeps all expired entries and returns their views.

### fleet::registry

[Source](../../src/fleet/registry.rs)

```rust
pub const HEALTH_HISTORY_LEN: usize = 30;
```

#### ConnKind

```rust
#[derive(Debug, Clone)]
pub enum ConnKind {
    Worker { worker_id: String, },
    Client { backend: String, cwd: Option<String>, },
    FleetSidecar { task_id: String, worker_id: String, },
    Ctl { client: String, },
    AdminAgent,
}
```

```rust
impl ConnKind {
    pub fn kind_str(&self) -> &'static str;
    pub fn label(&self) -> String;
    pub fn token_connected_label(&self) -> String;
}
```

#### ConnEntry

```rust
#[derive(Debug, Clone)]
pub struct ConnEntry {
    pub conn_id: u64,
    pub kind: ConnKind,
    pub peer: SocketAddr,
    pub token_id: String,
    pub token_name: String,
    pub connected_at: Instant,
    pub kill: watch::Sender<bool>,
}
```

#### ConnEntrySnapshot

```rust
#[derive(Debug, Clone)]
pub struct ConnEntrySnapshot {
    pub conn_id: u64,
    pub kind: ConnKind,
    pub peer: SocketAddr,
    pub token_id: String,
    pub token_name: String,
    pub connected_at: Instant,
}
```

```rust
impl ConnEntrySnapshot {
    pub fn to_base_view(&self) -> ConnView;
}
```

#### ConnView

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnView {
    pub conn_id: u64,
    pub kind: String,
    pub label: String,
    pub peer: String,
    pub cwd: Option<String>,
    pub backend: Option<String>,
    pub worker_id: Option<String>,
    pub task_id: Option<String>,
    pub token_id: String,
    pub token_name: String,
    pub connected_secs: u64,
    pub status: String,
    pub rtt_ms: Option<u64>,
    pub tags: Vec<String>,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub permission: Option<String>,
    pub active_tasks: usize,
    pub inflight: usize,
}
```

#### ConnEvent

```rust
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum ConnEvent {
    Connected(ConnView),
    Disconnected { conn_id: u64, token_id: String },
    TokenChanged { token_id: String, status: String },
}
```

#### ConnRegistry

```rust
#[derive(Clone)]
pub struct ConnRegistry { /* opaque */ }
```

```rust
impl Default for ConnRegistry {
    fn default() -> Self;
}
```

```rust
impl ConnRegistry {
    pub fn new() -> Self;
    pub fn with_audit(audit: Arc<AuditLog>) -> Self;
    pub fn register(&self, entry: ConnEntry) -> ConnGuard;
    pub fn list(&self) -> Vec<ConnEntrySnapshot>;
    pub fn kick(&self, conn_id: u64) -> bool;
    pub fn kick_token(&self, token_id: &str) -> usize;
    pub fn subscribe(&self) -> broadcast::Receiver<ConnEvent>;
    pub fn notify_token_changed(&self, token_id: &str, status: &str);
}
```

- `register` — Registers a live connection and returns an RAII `ConnGuard` that unregisters it on drop.
- `list` — Returns a point-in-time snapshot of all active connections, sorted by `conn_id`.
- `kick` — Signals a specific connection to terminate immediately. Returns `true` if found.
- `kick_token` — Signals all live connections authenticated with `token_id` to terminate immediately. Returns the number of connections signaled.

#### ConnGuard

```rust
pub struct ConnGuard { /* opaque */ }
```

```rust
impl Drop for ConnGuard {
    fn drop(&mut self);
}
```

#### HealthSample

```rust
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HealthSample {
    pub ts: u64,
    pub cpu_load: f64,
    pub mem_pct: f64,
    pub disk_pct: f64,
}
```

```rust
impl HealthSample {
    pub fn from_health(h: &crate::fleet::health::WorkerHealth, ts: u64) -> Self;
}
```

#### HealthHistory

Per-worker ring buffers of recent health samples; survives reconnects.

```rust
#[derive(Default)]
pub struct HealthHistory { /* opaque */ }
```

```rust
impl HealthHistory {
    pub fn push(&self, worker_id: &str, sample: HealthSample);
    pub fn get(&self, worker_id: &str) -> Vec<HealthSample>;
    pub fn forget(&self, worker_id: &str);
}
```

Related server types — [`AdminAgent`](../admin/API.md#adminagent), [`AuditLog`](#auditlog).

Workspace types → [crates/harness-core/API.md#WorkerHealth](../../../harness-core/API.md#workerhealth).

### fleet::rmm

[Source](../../src/fleet/rmm.rs)

#### Rmm

```rust
pub struct Rmm {
    pub details: DetailedInventoryStore,
    pub jobs: JobStore,
    pub webhooks: Arc<WebhookStore>,
    pub usage: UsageStore,
    pub groups: GroupStore,
    pub device_owners: DeviceOwnerStore,
    pub health: HealthHistory,
}
```

```rust
impl Rmm {
    pub fn open(token_store: Option<&Path>) -> anyhow::Result<Self>;
    pub fn record_health(&self, worker_id: &str, pong: &Value);
    pub fn record_prompt_usage(&self, worker_id: &str, token_id: &str, usage: &Value);
    pub fn record_task_usage(&self, rec: &TaskRecord);
}
```

- `open` — Stores live next to the token store. Without one, everything is memory-only. Device ownership persists in `device_owners.json` via the Admin device-owner store.

Related server types — [`DetailedInventoryStore`](#detailedinventorystore), [`DeviceOwnerStore`](../admin/API.md#deviceownerstore), [`GroupStore`](../admin/API.md#groupstore), [`HealthHistory`](#healthhistory), [`JobStore`](#jobstore), [`TaskRecord`](#taskrecord), [`UsageStore`](#usagestore), [`WebhookStore`](#webhookstore).

### fleet::runbooks

[Source](../../src/fleet/runbooks.rs)

```rust
pub const MAX_RUNBOOK_NAME_LEN: usize = 80;
pub const MAX_RUNBOOK_DESC_LEN: usize = 2000;
pub const MAX_RUNBOOK_CMD_BYTES: usize;
pub const MAX_RUNBOOK_PARAMS: usize = 16;
pub const MAX_PARAM_NAME_LEN: usize = 32;
pub const MAX_PARAM_VALUE_BYTES: usize = 1024;
pub const MAX_PARAM_CHOICES: usize = 64;
pub fn default_runbooks_path_for(token_store: &Path) -> PathBuf;
pub fn is_valid_param_name(name: &str) -> bool;
pub fn shell_quote(val: &str) -> String;
```

#### RunbookError

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunbookError {
    Invalid(String),
    NotFound(String),
    Io(String),
}
```

```rust
impl std::fmt::Display for RunbookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
```

```rust
impl std::error::Error for RunbookError {

}
```

#### RunbookParam

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunbookParam {
    pub name: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub choices: Option<Vec<String>>,
}
```

#### Runbook

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Runbook {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub command: String,
    #[serde(default)]
    pub params: Vec<RunbookParam>,
    pub selector: String,
    #[serde(default)]
    pub allow_selector_override: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_parallel: Option<usize>,
    pub created_by: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    #[serde(default)]
    pub last_run_ms: Option<u64>,
    #[serde(default)]
    pub last_bulk_id: Option<String>,
}
```

#### RunbookInput

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct RunbookInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub command: String,
    #[serde(default)]
    pub params: Vec<RunbookParam>,
    pub selector: String,
    #[serde(default)]
    pub allow_selector_override: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_parallel: Option<usize>,
}
```

#### RunbookStore

Thread-safe store of parameterized runbooks with optional atomic JSON persistence.

```rust
pub struct RunbookStore { /* opaque */ }
```

```rust
impl RunbookStore {
    pub fn memory() -> Self;
    pub fn open(path: impl Into<PathBuf>) -> anyhow::Result<Self>;
    pub fn list(&self) -> Vec<Runbook>;
    pub fn get(&self, id: &str) -> Option<Runbook>;
    pub fn create(&self, input: RunbookInput, created_by: &str) -> Result<Runbook, RunbookError>;
    pub fn update(&self, id: &str, input: RunbookInput) -> Result<Runbook, RunbookError>;
    pub fn delete(&self, id: &str) -> Result<bool, RunbookError>;
    pub fn mark_run(&self, id: &str, bulk_id: &str) -> Result<bool, RunbookError>;
    pub fn render(&self, rb: &Runbook, values: &HashMap<String, String>) -> Result<String, String>;
}
```

### fleet::scheduler

[Source](../../src/fleet/scheduler.rs)

Schedules are in UTC. Delivery records a worker/slot key before dispatch for at-most-once processing. An explicit busy response can requeue the slot.

```rust
pub const MAX_JOBS: usize = 200;
```

#### CronExpr

Parsed `minute hour day-of-month month day-of-week` expression, one bit per value.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronExpr { /* opaque */ }
```

```rust
impl CronExpr {
    pub fn parse(expr: &str) -> Result<Self, String>;
    pub fn next_after(&self, after: u64) -> Option<u64>;
}
```

#### KnownWorker

An approved worker (online or not) with its effective tags.

```rust
#[derive(Debug, Clone)]
pub struct KnownWorker {
    pub id: String,
    pub tags: Vec<String>,
}
```

#### PackageManager

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PackageManager {
    Apt,
    Winget,
    Brew,
}
```

#### PackageAction

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PackageAction {
    Install,
    Remove,
}
```

#### JobKind

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobKind {
    Exec { command: String, },
    Script { script: String, },
    Package { manager: PackageManager, action: PackageAction, package: String, #[serde(default)] sha256: Option<String>, },
}
```

```rust
impl JobKind {
    pub fn command(&self) -> Result<String, String>;
}
```

#### Schedule

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Schedule {
    Once,
    Cron(String),
}
```

#### DeploymentJob

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentJob {
    #[serde(default)]
    pub id: String,
    pub selector: String,
    pub kind: JobKind,
    pub schedule: Schedule,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub run_if_offline: bool,
    #[serde(default)]
    pub idempotency_key: String,
}
```

#### RunRecord

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunRecord {
    pub worker_id: String,
    pub slot: u64,
    pub status: String,
    pub at: u64,
    pub exit_code: Option<i32>,
}
```

#### JobRecord

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub job: DeploymentJob,
    pub created_at: u64,
    pub created_by: String,
    pub next_run: Option<u64>,
    #[serde(default)]
    pub pending: BTreeMap<String, u64>,
    #[serde(default)]
    pub runs: VecDeque<RunRecord>,
}
```

#### Delivery

One delivery handed to the caller for execution.

```rust
#[derive(Debug, Clone)]
pub struct Delivery {
    pub job_id: String,
    pub worker_id: String,
    pub slot: u64,
    pub command: String,
    pub created_by: String,
}
```

#### JobStore

```rust
pub struct JobStore { /* opaque */ }
```

```rust
impl JobStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self>;
    pub fn list(&self) -> Vec<JobRecord>;
    pub fn create( &self, mut job: DeploymentJob, created_by: &str, now: u64, ) -> Result<(JobRecord, bool), String>;
    pub fn delete(&self, id: &str) -> bool;
    pub fn tick( &self, now: u64, known: &[KnownWorker], online: &BTreeSet<String>, ) -> Vec<Delivery>;
    pub fn requeue(&self, d: &Delivery);
    pub fn record_run(&self, job_id: &str, run: RunRecord);
}
```

- `tick` — Queues due runs for matching workers and returns the deliveries for online ones.

### fleet::server

[Source](../../src/fleet/server.rs)

`FleetState` is shared through `Arc`. Release worker-map locks before awaiting worker RPC. `try_new` propagates store initialization failures. `TaskHandle` owns one event receiver, and `wait` collects the final result.

```rust
pub async fn handle_ctl<R, W>( reader: R, mut writer: W, peer: SocketAddr, state: Arc<FleetState>, hello: CtlHello, ) -> Result<()> where R: AsyncRead + Unpin + Send + 'static, W: AsyncWrite + Unpin + Send + 'static,;
pub async fn handle_worker<R, W>( reader: R, writer: W, peer: SocketAddr, state: Arc<FleetState>, hello: WorkerHello, ) -> Result<()> where R: AsyncRead + Unpin + Send + 'static, W: AsyncWrite + Unpin + Send + 'static,;
pub async fn handle_worker_with_tls<R, W>( reader: R, mut writer: W, peer: SocketAddr, state: Arc<FleetState>, mut hello: WorkerHello, tls_active: bool, ) -> Result<()> where R: AsyncRead + Unpin + Send + 'static, W: AsyncWrite + Unpin + Send + 'static,;
```

`handle_worker` accepts these requests from a worker and rejects the rest: `fleet/permission_request`, `fleet/tg_send`, `fleet/knowledge_call` and `fleet/bug_report`. The last two authenticate against the live task and its ticket; `fleet/knowledge_call` refuses confined or unknown projects, while `fleet/bug_report` returns only the bug id and accepts any running task.

#### FleetState

Shared server-side registry for fleet workers, active prompt tasks, tokens, connections, and ACP capacity.

```rust
pub struct FleetState {
    pub cfg: FleetServerConfig,
    pub settings: SettingsStore,
    pub internal_fleet_addr: OnceLock<String>,
    pub tokens: Arc<TokenStore>,
    pub registry: Arc<ConnRegistry>,
    pub audit: Arc<AuditLog>,
    pub inventory: Arc<WorkerInventory>,
    pub pairings: Arc<PairingStore>,
    pub history: Arc<TaskHistory>,
    pub runbooks: Arc<RunbookStore>,
    pub rmm: Arc<crate::fleet::rmm::Rmm>,
    pub projects: Arc<crate::projects::ProjectRegistry>,
    pub origins: Arc<origin::OriginRegistry>,
    pub project_gate: Arc<crate::project_gate::ProjectGate>,
    pub provision: Arc<crate::provision::ProvisionBroker>,
}
```

```rust
impl FleetState {
    pub fn try_new(cfg: FleetServerConfig, fallback_token: Option<String>) -> Result<Self>;
    pub fn new(cfg: FleetServerConfig, fallback_token: Option<String>) -> Self;
    pub fn admin_core(self: &Arc<Self>) -> AdminCore;
    pub fn db(&self) -> Option<Arc<crate::db::ServerDb>>;
    pub fn subscribe_fleet_events(&self) -> broadcast::Receiver<FleetEvent>;
    pub fn emit_fleet_event(&self, ev: FleetEvent);
    pub fn set_telegram_hub(&self, hub: Option<Arc<crate::telegram::TelegramHub>>);
    pub fn set_tg_relay(&self, tx: mpsc::Sender<crate::telegram::relay::RelayRequest>) -> bool;
    pub fn telegram_hub(&self) -> Option<Arc<crate::telegram::TelegramHub>>;
    pub fn set_main_hub(&self, hub: Arc<crate::main_agent::MainAgentHub>);
    pub fn main_hub(&self) -> Option<Arc<crate::main_agent::MainAgentHub>>;
    pub fn next_conn_id(&self) -> u64;
    pub fn authenticate_audited( &self, role: Role, presented: Option<&str>, peer: SocketAddr, ) -> std::result::Result<crate::fleet::tokens::AuthIdentity, &'static str>;
    pub fn verify_worker_token(&self, provided: Option<&str>) -> bool;
    pub fn verify_ctl_token(&self, provided: Option<&str>, peer: SocketAddr) -> bool;
    pub fn verify_legacy_token(&self, provided: Option<&str>) -> bool;
    pub fn try_acquire_acp_slot(&self) -> Option<OwnedSemaphorePermit>;
    pub async fn acquire_acp_slot(&self, wait: Duration) -> Option<OwnedSemaphorePermit>;
    pub const MAX_ENROLL_ATTEMPTS_PER_MIN: u32 = 30;
    pub fn check_enroll_rate(&self, ip: IpAddr) -> bool;
    pub fn check_pair_rate(&self, ip: IpAddr) -> bool;
    pub fn list_pairings(&self) -> Vec<PairingView>;
    pub fn claim_fleet_ticket( &self, task_id: &str, ticket: &str, ) -> Result< ( String, TicketSlotGuard, watch::Receiver<bool>, String, String, ), &'static str, >;
    pub async fn claim_fleet_ticket_wait( &self, task_id: &str, ticket: &str, wait: Duration, ) -> Result< ( String, TicketSlotGuard, watch::Receiver<bool>, String, String, ), &'static str, >;
    pub fn acp_counts(&self) -> (usize, usize);
    pub fn matching_workers(&self, selector: &Selector) -> Vec<Arc<WorkerHandle>>;
    pub fn next_task_id(&self, prefix: &str) -> String;
    pub fn mark_interrupted_tasks(&self, worker_id: &str, conn_id: u64, params: &Value) -> usize;
}
```

- `try_new` — Creates a new fleet registry, returning an error if loading `cfg.token_store_path` fails.
- `admin_core` — Returns an `AdminCore` facade backed by this `FleetState`.
- `db` — Returns the shared SQLite handle when server persistence is configured.
- `telegram_hub` — Returns the attached Telegram Bot API hub, if any.
- `acp_counts` — Returns `(active, max)` global ACP slot counts.
- `matching_workers` — Returns all currently connected workers matching `selector`, sorted by worker id.
- `mark_interrupted_tasks` — F24: marks task-history rows and waiting task entries as interrupted after a worker restart. Returns the number of history rows changed.

```rust
impl FleetState {
    pub async fn open_tunnel( self: &Arc<Self>, worker: &Arc<WorkerHandle>, request: TunnelRequest, ) -> Result<TunnelHandle, (i64, String)>;
    pub fn list_tunnels(&self) -> Vec<TunnelView>;
    pub fn close_tunnel(&self, id: &str, reason: &str) -> bool;
}
```

- `close_tunnel` — Closes both ends. Returns `false` if the tunnel does not exist.

```rust
impl FleetState {
    pub async fn probe_subdir( &self, worker_id: &str, subdir: &str, ) -> anyhow::Result<ProbeOutcome>;
    pub async fn ensure_subdir( &self, worker_id: &str, subdir: &str, ) -> anyhow::Result<ProbeOutcome>;
    pub async fn probe_subdir_opts( &self, worker_id: &str, subdir: &str, create: bool, ) -> anyhow::Result<ProbeOutcome>;
}
```

```rust
impl FleetState {
    pub async fn start_prompt( self: &Arc<Self>, req: &PromptRequest, owner: TaskOwner, scope: Option<&TokenScope>, start_audit: Option<PromptStartAudit>, ) -> std::result::Result<TaskHandle, (i64, String)>;
    pub async fn start_prompt_with( self: &Arc<Self>, req: &PromptRequest, owner: TaskOwner, scope: Option<&TokenScope>, start_audit: Option<PromptStartAudit>, project: Option<TaskProject>, ) -> std::result::Result<TaskHandle, (i64, String)>;
    pub async fn start_prompt_with_origin( self: &Arc<Self>, req: &PromptRequest, owner: TaskOwner, scope: Option<&TokenScope>, start_audit: Option<PromptStartAudit>, project: Option<TaskProject>, origin: Option<harness_core::fleet::proto::OriginRef>, ) -> std::result::Result<TaskHandle, (i64, String)>;
    pub fn cancel_task( &self, task_id: &str, authority: CancelAuthority, scope: Option<&TokenScope>, expected_worker: Option<&str>, caller_token_id: Option<&str>, ) -> std::result::Result<bool, (i64, String)>;
    pub fn cancel_tasks_of_token(&self, token_id: &str) -> usize;
    pub async fn steer_task( &self, task_id: &str, mode: FleetSteerMode, from: &str, text: &str, authority: CancelAuthority, scope: Option<&TokenScope>, expected_worker: Option<&str>, caller_token_id: Option<&str>, ) -> std::result::Result<SteerTaskResult, (i64, String)>;
    pub fn task_owner(&self, task_id: &str) -> Option<(TaskOwner, String)>;
}
```

- `start_prompt` — Validates and starts a prompt task on exactly one worker matched by `req.selector`.  Returns once the worker acknowledged `fleet/run_task`. `start_audit` (if any) is written as `fleet.prompt.start` once the target is known and within `scope`. A confined project (per its record) needs a worker with the `confined` capability and runs in its recorded `subdir` without Git, Podman, knowledge or outside-workspace access.
- `cancel_task` — Cancels a running prompt task after checking `scope` and ownership.  `expected_worker` (admin API) additionally requires the task to run on that worker. `caller_token_id` (G12, ctl authority) must match the token that started the task, so one authorized ctl connection cannot cancel another controller's task by guessing the sequential `t-N` ids. Returns `Ok(false)` when the task is unknown or already finished.
- `steer_task` — Sends a steer, queued message or interrupt to a running prompt task with the same authority, scope and ownership checks as `cancel_task`. Fails on empty text, an unknown or finished task, a disconnected worker, a worker without `task_steer`, or no reply within 5 s.
- `cancel_tasks_of_token` — G12: cancels every running task started by `token_id` (token freeze/revoke must stop work it already started, not just future connections). Returns the number cancelled.

```rust
impl FleetState {
    pub async fn handle_permission_request( self: &Arc<Self>, worker: &Arc<WorkerHandle>, params: Value, ) -> Value;
    pub fn resolve_approval( &self, approval_id: &str, allow: bool, authority: ApprovalAuthority, actor: AuditActor, ) -> std::result::Result<bool, (i64, String)>;
    pub fn list_approvals(&self) -> Vec<ApprovalView>;
    pub fn get_approval(&self, approval_id: &str) -> Option<ApprovalView>;
    pub fn task_project_id(&self, task_id: &str) -> Option<String>;
    pub fn annotate_approval(&self, approval_id: &str, note: &str) -> bool;
    pub fn approval_scope(&self, approval_id: &str) -> Option<ScopeApproval>;
    pub fn approval_worker(&self, approval_id: &str) -> Option<String>;
}
```

- `resolve_approval` — Resolves a pending remote approval request.  Returns `Ok(false)` when `approval_id` is unknown/already resolved or the target worker connection is gone. Returns `Err((ERR_DENIED, ...))` on authority mismatch without removing the pending entry.
- `task_project_id` — Returns the bound `project_id` of a currently running task, if any.
- `approval_worker` — Returns the `worker_id` associated with a pending approval, if any.

```rust
impl FleetState {
    pub fn worker(&self, id: &str) -> Option<Arc<WorkerHandle>>;
    pub fn start_exec( self: &Arc<Self>, worker: &Arc<WorkerHandle>, req: ExecRequest, ) -> ExecHandle;
    pub fn cancel_exec(&self, exec_id: &str, expected_worker: &str) -> bool;
}
```

- `cancel_exec` — Asks the worker running `exec_id` to kill it. `expected_worker` must match.

```rust
impl FleetState {
    pub async fn open_shell( self: &Arc<Self>, worker: &Arc<WorkerHandle>, cols: u16, rows: u16, owner_token_id: &str, owner_name: &str, ) -> Result<ShellHandle, (i64, String)>;
    pub async fn shell_input(&self, shell_id: &str, data: &[u8]) -> bool;
    pub async fn shell_resize(&self, shell_id: &str, cols: u16, rows: u16) -> bool;
    pub async fn shell_ack(&self, shell_id: &str, bytes: u64) -> bool;
    pub async fn close_shell(&self, shell_id: &str);
    pub fn detach_shell(self: &Arc<Self>, shell_id: &str) -> bool;
    pub async fn attach_shell( self: &Arc<Self>, worker: &Arc<WorkerHandle>, shell_id: &str, token_id: &str, cols: u16, rows: u16, ) -> Result<ShellHandle, (i64, String)>;
    pub fn shadow_shell( &self, worker_id: &str, shell_id: &str, ) -> Result<(u64, mpsc::Receiver<ShellEvent>), (i64, String)>;
    pub fn remove_shell_viewer(&self, shell_id: &str, viewer_id: u64);
    pub fn list_shells(&self, worker_id: &str) -> Vec<ShellView>;
}
```

- `detach_shell` — Detaches an open shell instead of killing it if the worker supports `shell_reattach`.  Returns `false` if reattach is unsupported or the shell is unknown (caller should close).
- `shadow_shell` — Registers a read-only shadow viewer on an existing shell on `worker_id`.

#### AdminCore

Unified administrative facade shared by the TCP fleet server and bearer Admin HTTP API.

```rust
#[derive(Clone)]
pub struct AdminCore {
    pub fleet: Arc<FleetState>,
    pub tokens: Arc<TokenStore>,
    pub registry: Arc<ConnRegistry>,
    pub audit: Arc<AuditLog>,
    pub inventory: Arc<WorkerInventory>,
    pub history: Arc<TaskHistory>,
    pub runbooks: Arc<RunbookStore>,
}
```

```rust
impl AdminCore {
    pub async fn collect_inventory(&self, id: &str) -> Result<bool, (u16, String)>;
    pub fn run_due_jobs(&self, now: u64);
    pub fn spawn_rmm_loop(&self) -> tokio::task::JoinHandle<()>;
}
```

```rust
impl AdminCore {
    pub async fn worker_control( &self, id: &str, action: ControlAction, ) -> std::result::Result<Value, (u16, String)>;
    pub async fn configure_worker( &self, id: &str, params: Value, ) -> std::result::Result<Value, (u16, String)>;
    pub async fn worker_sessions( &self, id: &str, limit: Option<usize>, ) -> std::result::Result<Value, (u16, String)>;
    pub async fn worker_session_history( &self, id: &str, session_id: &str, max_bytes: Option<usize>, ) -> std::result::Result<Value, (u16, String)>;
    pub async fn worker_logs( &self, id: &str, since_ts_ms: Option<u64>, limit: Option<usize>, ) -> std::result::Result<Value, (u16, String)>;
    pub async fn worker_processes(&self, id: &str) -> std::result::Result<Value, (u16, String)>;
    pub async fn worker_kill_process( &self, id: &str, kind: &str, proc_id: &str, ) -> std::result::Result<Value, (u16, String)>;
    pub async fn worker_file_list( &self, id: &str, path: &str, ) -> std::result::Result<Value, (u16, String)>;
    pub async fn worker_file_stat( &self, id: &str, path: &str, ) -> std::result::Result<Value, (u16, String)>;
    pub async fn worker_file_read( &self, id: &str, path: &str, offset: u64, len: usize, ) -> std::result::Result<Value, (u16, String)>;
    pub async fn worker_file_write( &self, id: &str, params: FileWriteParams, ) -> std::result::Result<Value, (u16, String)>;
    pub async fn copy_worker_file( &self, src_worker: &str, src_path: &str, dst_worker: &str, dst_path: &str, overwrite: bool, mkdir: bool, ) -> std::result::Result<Value, (u16, String)>;
    pub async fn download_worker_file( &self, id: &str, path: &str, ) -> std::result::Result<(Vec<u8>, String, String), (u16, String)>;
    pub async fn grant_lease( &self, worker_id: &str, principal: String, request: LeaseGrantRequest, ) -> Result<Value, ApiError>;
    pub async fn revoke_lease(&self, worker_id: &str, lease_id: &str) -> Result<Value, ApiError>;
}
```

- `worker_file_write` — Requires the `upload` capability, plus `confined` when `params.subdir` is set (an older worker would ignore it).
- `copy_worker_file` — F26: streams a file from one worker to another in 128 KiB chunks. The bytes only live in one chunk buffer in server memory; nothing is written to the server disk.

```rust
impl AdminCore {
    pub fn list_tokens(&self) -> Vec<TokenView>;
    pub fn create_token(&self, name: &str, role: Role) -> Result<CreatedToken>;
    pub fn create_token_with( &self, name: &str, role: Role, opts: CreateTokenOpts, ) -> Result<CreatedToken>;
    pub fn create_activation_token( &self, name: &str, opts: ActivationTokenOpts, ) -> Result<CreatedToken>;
    pub fn create_debug_token( &self, name: &str, role: Role, opts: CreateTokenOpts, ) -> Result<CreatedToken>;
    pub fn sweep_expired_tokens(&self, now: u64) -> Vec<(String, usize)>;
    pub fn spawn_expiry_sweep(&self, interval: Duration) -> tokio::task::JoinHandle<()>;
    pub fn enforce_audit_retention(&self);
    pub fn renew_token( &self, id: &str, ttl_secs: u64, rotate: bool, ) -> Result<(TokenView, Option<String>, usize)>;
    pub fn freeze_token(&self, id: &str) -> Result<(TokenView, usize)>;
    pub fn unfreeze_token(&self, id: &str) -> Result<TokenView>;
    pub fn revoke_token(&self, id: &str) -> Result<(TokenView, usize)>;
    pub fn list_connections(&self) -> Vec<ConnView>;
    pub fn disconnect_connection(&self, conn_id: u64) -> bool;
    pub fn overview(&self) -> Value;
    pub fn list_workers(&self) -> Vec<WorkerInventoryView>;
    pub fn patch_worker( &self, id: &str, extra_tags: Option<&[String]>, removed_tags: Option<&[String]>, notes: Option<&str>, ) -> Result<Option<WorkerInventoryView>>;
    pub fn forget_worker(&self, id: &str) -> std::result::Result<(), (u16, String)>;
    pub fn approve_worker( &self, id: &str, ) -> std::result::Result<WorkerInventoryView, (u16, String)>;
    pub fn approve_worker_by( &self, id: &str, by: &str, ) -> std::result::Result<(WorkerInventoryView, bool), (u16, String)>;
    pub fn reject_worker(&self, id: &str) -> std::result::Result<(), (u16, String)>;
    pub fn reject_worker_by(&self, id: &str, by: &str) -> std::result::Result<(), (u16, String)>;
    pub fn list_pairings(&self) -> Vec<PairingView>;
    pub fn list_pairings_public(&self) -> Vec<crate::fleet::pairing::PairingPublicView>;
    pub fn approve_pairing( &self, id: Option<&str>, code: Option<&str>, expected_fingerprint: Option<&str>, approved_tags: Option<Vec<String>>, by: &str, source: &str, ) -> std::result::Result<(WorkerInventoryView, String), (u16, String)>;
    pub fn deny_pairing( &self, id: &str, by: &str, source: &str, ) -> std::result::Result<PairingView, (u16, String)>;
    pub fn sweep_expired_pairings(&self) -> usize;
    pub fn worker_inventory_view(&self, rec: &WorkerRecord) -> WorkerInventoryView;
    pub fn freeze_worker_identity(&self, id: &str) -> Result<Option<(WorkerRecord, usize)>>;
    pub fn unfreeze_worker_identity(&self, id: &str) -> Result<Option<WorkerRecord>>;
    pub fn revoke_worker_identity(&self, id: &str) -> Result<Option<(WorkerRecord, usize)>>;
    pub fn create_reactivation_token( &self, worker_id: &str, ttl_secs: u64, ) -> Result<Option<CreatedToken>>;
    pub fn patch_worker_approved_tags( &self, id: &str, approved_tags: Option<&[String]>, ) -> Result<Option<WorkerRecord>>;
    pub fn subscribe_events(&self) -> broadcast::Receiver<ConnEvent>;
    pub fn subscribe_fleet_events(&self) -> broadcast::Receiver<FleetEvent>;
    pub fn emit_fleet_event(&self, ev: FleetEvent);
    pub fn set_telegram_hub(&self, hub: Option<Arc<crate::telegram::TelegramHub>>);
    pub fn telegram_hub(&self) -> Option<Arc<crate::telegram::TelegramHub>>;
}
```

- `sweep_expired_tokens` — Kicks live connections of managed tokens that expired at `now` (unix seconds) and audits each as `token.expired`. Returns `(token_id, kicked)` for every token handled that is either newly reported or still had live connections.
- `freeze_token` — Freezes a token, immediately kicks all live connections using it, cancels running tasks it started (G12), and returns `(view, kicked)`.
- `revoke_token` — Permanently revokes a managed token, kicks all live connections using it, cancels running tasks it started (G12), and returns `(view, kicked)`.
- `overview` — Returns a summary JSON snapshot of active connections, tokens, and ACP capacity.
- `patch_worker` — Updates admin tag overrides / notes and refreshes the live worker's effective tags. Returns `Ok(None)` for an unknown worker id.
- `reject_worker` — Rejects a pending worker by removing its pending inventory record. `Err` carries `(http_status, message)`.
- `reject_worker_by` — Rejects a pending worker attributed to `by`, emitting `EnrollmentResolved`.
- `telegram_hub` — Returns the attached Telegram Bot API hub, if any.

#### WorkerHandle

Live handle to a connected fleet worker.

```rust
pub struct WorkerHandle {
    pub info: WorkerInfo,
    pub nonce: String,
    pub conn_id: u64,
    pub token_id: String,
    pub token_name: String,
    pub rpc: RpcClient,
    pub inflight: Arc<Semaphore>,
    pub active_tasks: AtomicUsize,
    pub missed_pings: AtomicU32,
    pub rtt_ms: AtomicU32,
    pub connected_at: Instant,
    pub kill: watch::Sender<bool>,
}
```

```rust
impl WorkerHandle {
    pub fn eff_info(&self) -> WorkerInfo;
    pub fn effective_tags(&self) -> Vec<String>;
    pub fn caps(&self) -> WorkerCaps;
    pub fn is_draining(&self) -> bool;
}
```

- `eff_info` — Worker metadata with the *effective* tags; selectors and token scopes must match on this.

#### ApprovalView

Public view of a pending remote approval request.

```rust
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalView {
    pub approval_id: String,
    pub task_id: String,
    pub worker_id: String,
    pub owner: TaskOwner,
    pub title: String,
    pub kind: Option<String>,
    pub summary: String,
    pub created_ms: u64,
    pub expires_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<ScopeApproval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommendation: Option<String>,
}
```

#### ScopeApproval

Server-computed facts of a scope escalation.

```rust
#[derive(Debug, Clone, Serialize)]
pub struct ScopeApproval {
    pub path_canon: String,
    pub access: ScopeAccess,
    pub level: &'static str,
    pub ttl_secs: u64,
    pub reason: String,
    pub binding_hash: String,
    pub project_id: Option<String>,
}
```

#### TaskProject

Server-side project context of a prompt task.

```rust
#[derive(Debug, Clone)]
pub struct TaskProject {
    pub project_id: String,
    pub subdir: String,
    pub permission: PermissionMode,
    pub net_policy: harness_core::net_policy::NetPolicy,
    pub podman_policy: harness_core::net_policy::PodmanPolicy,
    pub git_policy: harness_core::net_policy::GitPolicy,
    pub podman_limits: harness_core::net_policy::PodmanLimits,
}
```

#### ApprovalAuthority

Who is asking to resolve a pending remote approval; see `FleetState::resolve_approval`.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalAuthority {
    Ctl(u64),
    AdminOperator,
    AdminFull,
}
```

#### TicketSlotGuard

RAII guard for an ACP slot claimed via a fleet task ticket; releases both the global ACP semaphore permit and the per-task active ACP count on drop so sequential subagents can reuse task slots without leaking `max_acp_per_task`.

```rust
#[derive(Debug)]
pub struct TicketSlotGuard { /* opaque */ }
```

```rust
impl Drop for TicketSlotGuard {
    fn drop(&mut self);
}
```

#### PromptStartAudit

Context for the `fleet.prompt.start` audit record, written once the target worker is known and in scope.

```rust
pub struct PromptStartAudit {
    pub actor: AuditActor,
    pub target: Option<String>,
    pub detail: Value,
}
```

#### TaskOwner

Who started a fleet prompt task.  Controller disconnect cleanup only cancels `Ctl(conn_id)` tasks of that connection; tasks started from the Admin API (`Admin`) survive the short-lived HTTP request that created them.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum TaskOwner {
    Ctl(u64),
    Admin(u64),
}
```

#### CancelAuthority

Who is asking to cancel a task; see `FleetState::cancel_task`.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelAuthority {
    Ctl,
    AdminOperator,
    AdminFull,
}
```

#### PromptRequest

Parsed `fleet/prompt` request (shared by the ctl RPC and the admin HTTP API).

```rust
#[derive(Debug, Clone)]
pub struct PromptRequest {
    pub selector: String,
    pub prompt: String,
    pub backend: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub timeout_secs: u64,
    pub queue_secs: u64,
    pub show_thoughts: bool,
    pub advisor: Option<AdvisorPolicy>,
    pub resume_session: Option<String>,
}
```

```rust
impl PromptRequest {
    pub fn from_params(params: &Value) -> std::result::Result<Self, (i64, String)>;
}
```

#### TaskHandle

A started prompt task. Take the event stream with `TaskHandle::take_events`, then `TaskHandle::wait` for the final result. Dropping an unfinished handle cancels the task.

```rust
pub struct TaskHandle {
    pub task_id: String,
    pub worker_id: String,
}
```

```rust
impl TaskHandle {
    pub fn take_events(&mut self) -> mpsc::Receiver<Value>;
    pub fn dropped_events(&self) -> u64;
    pub async fn wait(self) -> std::result::Result<Value, (i64, String)>;
}
```

- `take_events` — Takes the raw worker event stream (`fleet/event` payloads). Returns an empty, closed receiver on the second call.

```rust
impl Drop for TaskHandle {
    fn drop(&mut self);
}
```

#### ExecEvent

Incremental output of a streamed exec.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecEvent {
    Out { stream: String, data: Vec<u8> },
    Gap { bytes: u64 },
}
```

#### ExecResult

Final result of a streamed exec (also produced for old workers via the shell tool).

```rust
#[derive(Debug, Clone, Serialize)]
pub struct ExecResult {
    pub exec_id: String,
    pub worker: String,
    pub status: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub error: Option<String>,
    pub dropped_bytes: u64,
    pub streamed: bool,
}
```

#### ExecHandle

A running streamed exec: read `ExecHandle::events` until it closes, then await `done`.

```rust
pub struct ExecHandle {
    pub exec_id: String,
    pub worker_id: String,
    pub events: mpsc::Receiver<ExecEvent>,
    pub done: oneshot::Receiver<ExecResult>,
}
```

#### ExecRequest

Parameters of `FleetState::start_exec`.

```rust
#[derive(Debug, Clone)]
pub struct ExecRequest {
    pub command: String,
    pub cwd: Option<String>,
    pub timeout_ms: u64,
    pub max_bytes: u64,
}
```

#### ShellView

Public view of an active (attached or detached) interactive PTY shell on a worker.

```rust
#[derive(Debug, Clone, Serialize)]
pub struct ShellView {
    pub shell_id: String,
    pub worker_id: String,
    pub owner_name: String,
    pub attached: bool,
    pub detached_since_ms: Option<u64>,
    pub started_ms: u64,
    pub sandbox: String,
    pub viewers: usize,
}
```

#### ShellEvent

Events streamed from a remote PTY shell on a worker.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellEvent {
    Output(Vec<u8>),
    Exit { code: Option<i32>, reason: String },
}
```

#### ShellHandle

Handle to an open interactive PTY shell on a connected worker.

```rust
pub struct ShellHandle {
    pub shell_id: String,
    pub worker_id: String,
    pub sandbox: String,
    pub pid: Option<i64>,
    pub events: mpsc::Receiver<ShellEvent>,
}
```

Related server types — [`ActivationTokenOpts`](#activationtokenopts), [`AuditActor`](#auditactor), [`AuditLog`](#auditlog), [`AuthIdentity`](#authidentity), [`ConnEvent`](#connevent), [`ConnRegistry`](#connregistry), [`ConnView`](#connview), [`CreateTokenOpts`](#createtokenopts), [`CreatedToken`](#createdtoken), [`FleetEvent`](#fleetevent), [`MainAgentHub`](../main_agent/API.md#mainagenthub), [`PairingPublicView`](#pairingpublicview), [`PairingStore`](#pairingstore), [`PairingView`](#pairingview), [`ProjectGate`](../project_gate/API.md#projectgate), [`ProjectRegistry`](../projects/API.md#projectregistry), [`ProvisionBroker`](../provision/API.md#provisionbroker), [`RelayRequest`](../telegram/API.md#relayrequest), [`Rmm`](#rmm), [`Role`](#role), [`RunbookStore`](#runbookstore), [`ServerDb`](../db/API.md#serverdb), [`SettingsStore`](../server_settings/API.md#settingsstore), [`TaskHistory`](#taskhistory), [`TelegramHub`](../telegram/API.md#telegramhub), [`TokenScope`](#tokenscope), [`TokenStore`](#tokenstore), [`TokenView`](#tokenview), [`TunnelHandle`](#tunnelhandle), [`TunnelRequest`](#tunnelrequest), [`TunnelView`](#tunnelview), [`WorkerInventory`](#workerinventory), [`WorkerInventoryView`](#workerinventoryview), [`WorkerRecord`](#workerrecord).

Workspace types → [crates/harness-core/API.md#AdvisorPolicy](../../../harness-core/API.md#advisorpolicy), [crates/harness-core/API.md#ControlAction](../../../harness-core/API.md#controlaction), [crates/harness-core/API.md#CtlHello](../../../harness-core/API.md#ctlhello), [crates/harness-core/API.md#FileWriteParams](../../../harness-core/API.md#filewriteparams), [crates/harness-core/API.md#FleetServerConfig](../../../harness-core/API.md#fleetserverconfig), [crates/harness-core/API.md#GitPolicy](../../../harness-core/API.md#gitpolicy), [crates/harness-core/API.md#NetPolicy](../../../harness-core/API.md#netpolicy), [crates/harness-core/API.md#OriginRef](../../../harness-core/API.md#originref), [crates/harness-core/API.md#PermissionMode](../../../harness-core/API.md#permissionmode), [crates/harness-core/API.md#PodmanLimits](../../../harness-core/API.md#podmanlimits), [crates/harness-core/API.md#PodmanPolicy](../../../harness-core/API.md#podmanpolicy), [crates/harness-core/API.md#ProbeOutcome](../../../harness-core/API.md#probeoutcome), [crates/harness-core/API.md#RpcClient](../../../harness-core/API.md#rpcclient), [crates/harness-core/API.md#ScopeAccess](../../../harness-core/API.md#scopeaccess), [crates/harness-core/API.md#Selector](../../../harness-core/API.md#selector), [crates/harness-core/API.md#WorkerCaps](../../../harness-core/API.md#workercaps), [crates/harness-core/API.md#WorkerHello](../../../harness-core/API.md#workerhello), [crates/harness-core/API.md#WorkerInfo](../../../harness-core/API.md#workerinfo).

### fleet::server::worker_target (re-exported from `fleet::server`)

[Source](../../src/fleet/server/worker_target.rs)

Server-side target resolution, live caller-grant intersection, worker pinning, non-consuming scoped preflight, and single-use expiring bound dispatch records (`fleet/tool_bound`) for remote workspace tool execution (S5 Slice B). Constructors of `ProjectBinding`, `AuthorizedWorkerTarget`, and `PreparedWorkerCall` are private to this module. Admin-granted leases (`POST /api/workers/:id/leases`) are resolved against `LeaseLedger` using `principal = "admin:<token_id>"`.

- `pub const BOUND_DISPATCH_TTL: Duration` (60s)
- `pub enum ExecutionTarget { Worker(AuthorizedWorkerTarget) }` (`as_worker(&self) -> &AuthorizedWorkerTarget`)
- `pub struct ProjectBinding` — read-only getters: `project_id`, `worker_id`, `subdir`, `effective_permission`, `config_digest`
- `pub struct AuthorizedWorkerTarget` — read-only getters: `worker_id`, `conn_id`, `project`, `action`, `lease`
- `pub enum TargetSelector { Project(String), Worker(String), Fanout(String) }`
- `pub struct InvocationAuthority` — server-trusted caller provenance (`principal`, `ctl_scope`, `bound_project_id`, `allow_worker_wide`, `lease_task_id`, `lease_id`, `main_origin`, `approval_receipt`) with `new` and builders `with_ctl_scope`, `with_bound_project`, `with_allow_worker_wide`, `with_lease_task`, `with_lease_id`, `with_main_origin`, `with_approval_receipt`
- `pub enum AdmittedTool { Remote(&'static RemoteSpec), Legacy { canonical_name: &'static str, action: &'static str } }` — getters `canonical_name`, `required_action`, `required_admin_level`, `required_lease_capability`, `is_read_only`, `remote_spec`; all five workspace tools (`ls`, `read`, `edit`, `shell`, `search`; canonical name or `worker_<tool>` proxy name) are `Remote`; `Legacy` is reserved for `subagent` until S6 part 2 (it carries no lease capability, is never read-only, requires `Operator`, and cannot run with project confinement)
- `pub struct PreparedWorkerCall` — getters (`spec`, `tool_name`, `required_action`, `required_admin_level`, `arguments`, `args_digest`, `selector`, `targets`, `authority`, `timeout_ms`) plus `with_timeout_ms`, `with_parallel`, `attach_approval_receipt`
- `pub struct WorkerTargetOutcome` (`worker_id`, `status`, `output`, `is_error`, `exit_code`, `duration_ms`) and `pub struct WorkerCallOutcome` (`tool`, `results`, `any_failed: bool`, redacted `report: String`)

```rust
pub fn admit_ctl_tool(raw_name: &str) -> Result<AdmittedTool, Denied>;
pub fn prepare_worker_call(state: &FleetState, authority: &InvocationAuthority, spec: &'static RemoteSpec, target_selector: TargetSelector, args: Value) -> Result<PreparedWorkerCall, Denied>;
pub fn prepare_admitted_worker_call(state: &FleetState, authority: &InvocationAuthority, tool_name: &str, target_selector: TargetSelector, args: Value) -> Result<PreparedWorkerCall, Denied>;
pub fn recheck_prepared_call(state: &FleetState, prepared: &PreparedWorkerCall) -> Result<Vec<Arc<WorkerHandle>>, Denied>;
pub async fn preflight_worker_call(state: &Arc<FleetState>, prepared: &PreparedWorkerCall) -> Result<(), Denied>;
pub async fn dispatch_worker_call(state: &Arc<FleetState>, prepared: PreparedWorkerCall) -> Result<WorkerCallOutcome, Denied>;
pub fn create_bound_dispatch(state: &FleetState, prepared: PreparedWorkerCall) -> Result<String, Denied>;
pub fn discard_bound_dispatch(state: &FleetState, dispatch_id: &str) -> bool;
```

`fleet/tool` applies descriptor-first admission even for unrestricted or `scope: None` controllers (rejecting unknown tools, recursive `fleet`, and opted-out descriptors), routes remote descriptors strictly over `harness/tool_call_v1` (never falling back to `harness/tool_call`) — this covers all five workspace tools (`ls`/`read`/`edit`/`shell`/`search`) and `fleet/exec` (admitted as `shell`), so a worker without `scoped_tool_call` or without the advertised tool is denied with zero RPCs — keeps the legacy `harness/tool_call` route only for `subagent` (until S6 part 2), strictly decodes remote arguments (`deny_unknown_fields`, server-reserved keys rejected as invalid params), redacts secrets before truncation/storage in audit/approval/history records, and includes `any_failed` in summary responses. `fleet/tool_bound` accepts only `{ "dispatch_id": "..." }` (`deny_unknown_fields`) from internal server agent controller tokens (`INTERNAL_MAIN_AGENT_TOKEN_ID` / `INTERNAL_ADMIN_AGENT_TOKEN_ID`), consumes the record atomically once, re-checks all live invariants immediately before send, and never records raw `dispatch_id` in audit logs.

### fleet::store_util

[Source](../../src/fleet/store_util.rs)

```rust
pub fn sibling(token_store: Option<&Path>, name: &str) -> Option<PathBuf>;
pub fn load<T: DeserializeOwned + Default>(path: Option<&Path>) -> anyhow::Result<T>;
pub fn save<T: Serialize>(path: Option<&Path>, value: &T) -> anyhow::Result<()>;
pub fn save_logged<T: Serialize>(path: Option<&Path>, value: &T);
pub fn now_unix() -> u64;
```

- `sibling` — `<dir of tokens.json>/<name>`; `None` for memory-only servers.
- `load` — Loads `path`, returning the default when there is no path or no file yet. A corrupt file is an error so it is never silently overwritten.
- `save` skips serialization without a path. It writes compact JSON via `harness_core::private_file` (`create_private_dir_all` + `write_private_atomic` with `RenameMode::KeepOpen`) to an exclusive 0600 sibling, syncs and renames it. New directories request 0700 on Unix. The fixed .tmp name is removed before opening and retained on write or rename failure. A destination ending in .tmp uses a random sibling instead.
- `save_logged` — `save` that only logs failures (the in-memory state stays authoritative).

### fleet::task_history

[Source](../../src/fleet/task_history.rs)

```rust
pub const TASK_LOG_MAX_BYTES: u64;
pub const TASK_LOG_KEEP_FILES: usize = 3;
pub const TASK_HISTORY_CAPACITY: usize = 5000;
pub const TASK_OUTPUT_MAX_BYTES: u64;
pub const TASK_TEXT_MAX_CHARS: usize = 4000;
pub const TASK_SUMMARY_MAX_CHARS: usize = 2000;
pub const TASK_MAX_WORKER_RESULTS: usize = 512;
pub const ABORTED_BY_RESTART: &str;
pub fn truncate_chars(s: &str, max: usize) -> String;
pub fn summarize_output(s: &str) -> String;
pub fn push_tail_chars(buf: &mut String, chunk: &str, max_chars: usize);
pub fn prompt_task_status(stop_reason: Option<&str>, error: Option<&str>) -> &'static str;
pub fn extract_agent_text(ev: &Value) -> Option<&str>;
pub fn prompt_params_json( backend: Option<&str>, model: Option<&str>, reasoning: Option<&str>, timeout_secs: u64, show_thoughts: bool, resume_session: Option<&str>, ) -> Value;
pub fn default_task_history_path_for(token_store: &Path) -> PathBuf;
```

- `prompt_task_status` — Maps a prompt task's `(stop_reason, error)` to its stored `TaskRecord.status`.

#### TaskKind

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Prompt,
    Exec,
    Tool,
}
```

```rust
impl TaskKind {
    pub fn as_str(self) -> &'static str;
}
```

#### TaskActor

Who started the task.

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskActor {
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
}
```

```rust
impl TaskActor {
    pub fn from_audit(channel: impl Into<String>, actor: &crate::fleet::audit::AuditActor) -> Self;
}
```

#### WorkerTaskResult

Outcome on one worker (exec / tool fan-out).

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerTaskResult {
    pub worker: String,
    pub status: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub summary: String,
}
```

#### TaskRecord

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub kind: TaskKind,
    pub actor: TaskActor,
    pub selector: String,
    #[serde(default)]
    pub workers: Vec<String>,
    pub text: String,
    #[serde(default)]
    pub params: Value,
    pub status: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    pub started_ms: u64,
    #[serde(default)]
    pub finished_ms: Option<u64>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub results: Vec<WorkerTaskResult>,
    #[serde(default)]
    pub output_bytes: u64,
    #[serde(default)]
    pub output_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rerun_of: Option<String>,
}
```

```rust
impl TaskRecord {
    pub fn start( id: impl Into<String>, kind: TaskKind, actor: TaskActor, selector: impl Into<String>, text: &str, params: Value, ) -> Self;
    pub fn is_running(&self) -> bool;
}
```

#### TaskQuery

Filters for `TaskHistory::query`. Results are newest first.

```rust
#[derive(Debug, Clone, Default)]
pub struct TaskQuery {
    pub kind: Option<TaskKind>,
    pub status: Option<String>,
    pub worker: Option<String>,
    pub contains: Option<String>,
    pub before_ms: Option<u64>,
    pub limit: usize,
}
```

#### TaskHistory

Task history store; see the module docs.

```rust
pub struct TaskHistory { /* opaque */ }
```

```rust
impl std::fmt::Debug for TaskHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
```

```rust
impl TaskHistory {
    pub fn memory() -> Self;
    pub fn open(path: impl Into<PathBuf>) -> anyhow::Result<Self>;
    pub fn open_with( path: impl Into<PathBuf>, max_bytes: u64, keep_files: usize, capacity: usize, ) -> anyhow::Result<Self>;
    pub fn aborted_on_open(&self) -> usize;
    pub fn abort_running(&self, reason: &str) -> usize;
    pub fn insert(&self, rec: TaskRecord);
    pub fn update(&self, id: &str, f: impl FnOnce(&mut TaskRecord)) -> bool;
    pub fn finish(&self, id: &str, status: &str, f: impl FnOnce(&mut TaskRecord)) -> bool;
    pub fn append_output(&self, id: &str, data: &[u8]);
    pub fn read_output(&self, id: &str) -> Option<Vec<u8>>;
    pub fn get(&self, id: &str) -> Option<TaskRecord>;
    pub fn query(&self, q: &TaskQuery) -> Vec<TaskRecord>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn write_errors(&self) -> u64;
}
```

- `abort_running` — Marks every `running` record as `aborted` with `reason`. Returns how many changed.

#### HeadTailBuffer

Bounded in-memory byte buffer retaining at most `cap_per_side` head bytes and `cap_per_side` tail bytes for building `summarize_output` without holding unbounded streamed output in RAM.

```rust
pub struct HeadTailBuffer { /* opaque */ }
```

```rust
impl HeadTailBuffer {
    pub fn new(cap_per_side: usize) -> Self;
    pub fn push(&mut self, chunk: &[u8]);
    pub fn to_summary(&self) -> String;
}
```

Related server types — [`AuditActor`](#auditactor).

### fleet::tokens

[Source](../../src/fleet/tokens.rs)

Managed tokens are role-separated, expiry-checked and compared in constant time. Creation and claim are the secret-delivery boundaries. CLI tokens use a separate identity and lifecycle.

```rust
pub const MIN_TOKEN_TTL_SECS: u64 = 60;
pub const EXPIRING_SOON_SECS: u64;
pub const MAX_TOKEN_TTL_SECS: u64 = 31_536_000;
pub const AGENT_MAX_TOKEN_TTL_SECS: u64;
pub const DEFAULT_ENROLL_TTL_SECS: u64 = 900;
pub const MIN_ENROLL_TTL_SECS: u64 = 60;
pub const MAX_ENROLL_TTL_SECS: u64 = 86_400;
pub const INTERNAL_ADMIN_AGENT_TOKEN_ID: &str;
pub const INTERNAL_MAIN_AGENT_TOKEN_ID: &str;
pub const SCOPE_ACTIONS: [&str; 11];
pub const READ_ONLY_TOOL_NAMES: &[&str];
pub fn action_for_tool(name: &str) -> &'static str;
pub const MIN_RECOMMENDED_SECRET_LEN: usize = 32;
pub fn warn_if_weak_secret(label: &str, secret: &str);
```

- `SCOPE_ACTIONS` — Actions a scoped ctl token may be limited to.  `tool` covers only the read-only harness tools (`ls`, `read`, `search`); the mutating tools have their own actions (`edit`, `subagent`) and `shell` always requires `exec` (see `scope_check_action`), so a `tool`-scoped token can no longer write files or spawn subagents (G6).
- `READ_ONLY_TOOL_NAMES` — Harness tool names considered read-only for the ctl `tool` action.
- `action_for_tool` — Maps a harness tool name to the scope action it requires via `fleet/tool`. Remote-eligible migrated workspace descriptors (canonical name, alias, or `worker_`-prefixed proxy name) derive their action from `harness_core::tools::required_scope_action(spec.rule)` (`ls`/`read`/`search` → `tool`, `edit` → `edit`, `shell` → `exec`); only `subagent` keeps an explicit `"subagent"` action until S6 part 2. Opted-out descriptors, non-descriptor `worker_*` names and unknown tools fail closed to `"exec"` (and `admit_ctl_tool` rejects them outright).

#### LiveTokenGrant

Secret-free live authorization snapshot returned by `TokenStore::live_managed_grant*` and `TokenStore::verify_principal_token*`.

```rust
pub struct LiveTokenGrant {
    pub token_id: String,
    pub token_name: String,
    pub role: Role,
    pub active: bool,
    pub scope: Option<TokenScope>,
    pub admin_level: Option<AdminLevel>,
}
```

#### Role

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Worker,
    Client,
    Ctl,
    Admin,
}
```

```rust
impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl FromStr for Role {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err>;
}
```

#### AdminLevel

Privilege level of an Admin bearer credential (`viewer < operator < admin`).

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdminLevel {
    Viewer,
    Operator,
    Admin,
}
```

```rust
impl fmt::Display for AdminLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl AdminLevel {
    pub fn as_str(self) -> &'static str;
}
```

```rust
impl FromStr for AdminLevel {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err>;
}
```

#### TokenStatus

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenStatus {
    Active,
    Frozen,
    Revoked,
}
```

```rust
impl fmt::Display for TokenStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

#### TokenSource (fleet::tokens)

Re-exported from `harness_wire::tokens::TokenSource`. `Unknown` enables forward-compatible client `TokenView` decoding (`Role`, `AdminLevel`, and `TokenStatus` stay strict).

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenSource {
    Managed,
    Cli,
    #[serde(other)]
    Unknown,
}
```

#### TokenScope

Restricts what a ctl token may do. Empty lists mean "no restriction" on that axis.

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenScope {
    #[serde(default)]
    pub workers: Vec<String>,
    #[serde(default)]
    pub actions: Vec<String>,
    #[serde(default)]
    pub tools: Vec<String>,
}
```

```rust
impl TokenScope {
    pub fn allows_action(&self, action: &str) -> bool;
    pub fn allows_tool(&self, name: &str) -> bool;
}
```

#### TokenScopeExt

Server-side validation and worker-matching extensions implemented on [`TokenScope`](#tokenscope).

```rust
pub trait TokenScopeExt: Sized {
    fn normalized(self) -> anyhow::Result<Option<TokenScope>>;
    fn allows_worker(&self, info: &crate::fleet::proto::WorkerInfo) -> bool;
}
```

- `normalized` — Validates and normalizes (trim, lowercase actions, dedupe). Returns `None` when the scope is empty (= unrestricted).

#### CreateTokenOpts

Optional parameters for `TokenStore::create_with`.

```rust
#[derive(Debug, Clone, Default)]
pub struct CreateTokenOpts {
    pub ttl_secs: Option<u64>,
    pub scope: Option<TokenScope>,
    pub admin_level: Option<AdminLevel>,
    pub enroll: bool,
}
```

#### TokenRecord

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenRecord {
    pub id: String,
    pub name: String,
    pub role: Role,
    pub status: TokenStatus,
    pub secret_hash: String,
    pub created_at: u64,
    pub last_used_at: Option<u64>,
    pub last_used_peer: Option<String>,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub scope: Option<TokenScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_level: Option<AdminLevel>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enroll: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_worker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_uses: Option<u32>,
    #[serde(default)]
    pub uses_count: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub debug_unlimited: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub activation: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reactivate_worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_approval: Option<bool>,
}
```

#### TokenView

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenView {
    pub id: String,
    pub name: String,
    pub role: Role,
    pub status: TokenStatus,
    #[serde(default)]
    pub effective_status: String,
    pub source: TokenSource,
    pub created_at: u64,
    pub last_used_at: Option<u64>,
    pub last_used_peer: Option<String>,
    pub active_connections: usize,
    pub connected_ids: Vec<String>,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub expired: bool,
    #[serde(default)]
    pub expiring_soon: bool,
    #[serde(default)]
    pub scope: Option<TokenScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_level: Option<AdminLevel>,
    #[serde(default)]
    pub enroll: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_worker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_uses: Option<u32>,
    #[serde(default)]
    pub uses_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_uses: Option<u32>,
    #[serde(default)]
    pub exhausted: bool,
    #[serde(default)]
    pub debug_unlimited: bool,
    #[serde(default)]
    pub activation: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reactivate_worker_id: Option<String>,
}
```

#### ActivationTokenOpts

Optional parameters for `TokenStore::create_activation`.

```rust
#[derive(Debug, Clone, Default)]
pub struct ActivationTokenOpts {
    pub ttl_secs: Option<u64>,
    pub max_uses: Option<u32>,
    pub debug_unlimited: bool,
    pub allowed_tags: Vec<String>,
    pub reactivate_worker_id: Option<String>,
    pub require_approval: Option<bool>,
    pub enroll_compat: bool,
}
```

#### ActivationTokenInfo

Metadata returned when verifying or redeeming a worker activation token.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationTokenInfo {
    pub token_id: String,
    pub token_name: String,
    pub allowed_tags: Vec<String>,
    pub reactivate_worker_id: Option<String>,
    pub require_approval: Option<bool>,
    pub remaining_uses: Option<u32>,
    pub debug_unlimited: bool,
}
```

#### ActivationError

Failure when verifying or redeeming a worker activation token.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationError {
    Unauthorized,
    Frozen,
    Expired,
    Exhausted,
    NotActivationToken,
    PersistenceFailed(String),
}
```

```rust
impl fmt::Display for ActivationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl std::error::Error for ActivationError {

}
```

#### AuthIdentity

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthIdentity {
    pub token_id: String,
    pub token_name: String,
    pub role: Role,
    pub source: TokenSource,
    pub scope: Option<TokenScope>,
    pub admin_level: Option<AdminLevel>,
    pub enroll: bool,
}
```

#### BindOutcome

Outcome of `TokenStore::bind_enrollment_checked`.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindOutcome {
    NewlyBound,
    AlreadyBound,
}
```

#### BindError

Failure when binding a one-time worker enrollment token.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindError {
    NotFound,
    NotEnrollmentToken,
    Inactive,
    Expired,
    AlreadyBound { bound_worker: String },
    PersistenceFailed(String),
}
```

```rust
impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl std::error::Error for BindError {

}
```

#### CreatedToken

```rust
#[derive(Debug, Clone, Serialize)]
pub struct CreatedToken {
    pub view: TokenView,
    pub secret: String,
}
```

#### TokenStore

```rust
pub struct TokenStore { /* opaque */ }
```

```rust
impl TokenStore {
    pub fn bind_enrollment(&self, token_id: &str, worker_id: &str) -> Result<(), BindError>;
    pub fn bind_enrollment_checked( &self, token_id: &str, worker_id: &str, ) -> Result<BindOutcome, BindError>;
    pub fn bind_enrollment_at( &self, token_id: &str, worker_id: &str, now: u64, ) -> Result<BindOutcome, BindError>;
    pub fn create_activation( &self, name: &str, opts: ActivationTokenOpts, ) -> anyhow::Result<CreatedToken>;
    pub fn create_activation_at( &self, name: &str, opts: ActivationTokenOpts, now: u64, ) -> anyhow::Result<CreatedToken>;
    pub fn create_debug_token( &self, name: &str, allowed_tags: Vec<String>, ) -> anyhow::Result<CreatedToken>;
    pub fn create_debug_token_with_at( &self, name: &str, allowed_tags: Vec<String>, now: u64, ) -> anyhow::Result<CreatedToken>;
    pub fn set_debug_unlimited(&self, token_id: &str) -> anyhow::Result<TokenView>;
    pub fn verify_activation_token( &self, presented: &str, ) -> Result<ActivationTokenInfo, ActivationError>;
    pub fn verify_activation_token_at( &self, presented: &str, now: u64, ) -> Result<ActivationTokenInfo, ActivationError>;
    pub fn redeem_activation( &self, token_id: &str, peer: SocketAddr, ) -> Result<ActivationTokenInfo, ActivationError>;
    pub fn redeem_activation_at( &self, token_id: &str, peer: SocketAddr, now: u64, ) -> Result<ActivationTokenInfo, ActivationError>;
}
```

- `bind_enrollment` — Atomically binds a one-time enrollment token to `worker_id` and clears its expiry.  Re-binding to the *same* `worker_id` succeeds; binding to a different `worker_id` fails with `BindError::AlreadyBound`.

```rust
impl TokenStore {
    pub fn new( path: Option<PathBuf>, cli_legacy: Option<String>, cli_worker: Option<String>, cli_ctl: Option<String>, ) -> anyhow::Result<Self>;
    pub fn new_with_db( path: Option<PathBuf>, cli_legacy: Option<String>, cli_worker: Option<String>, cli_ctl: Option<String>, db: Arc<crate::db::ServerDb>, ) -> anyhow::Result<Self>;
    pub fn default_token_store_path() -> PathBuf;
    pub fn register_internal_ctl_token(&self) -> anyhow::Result<String>;
    pub fn register_internal_main_ctl_token(&self) -> anyhow::Result<String>;
    pub fn authenticate( &self, expected_role: Role, presented: Option<&str>, peer: SocketAddr, ) -> Result<AuthIdentity, &'static str>;
    pub fn authenticate_at( &self, expected_role: Role, presented: Option<&str>, peer: SocketAddr, now: u64, ) -> Result<AuthIdentity, &'static str>;
    pub fn is_token_active(&self, token_id: &str) -> bool;
    pub fn is_token_revoked(&self, token_id: &str) -> bool;
    pub fn live_managed_grant(&self, id: &str) -> Option<LiveTokenGrant>;
    pub fn live_managed_grant_at(&self, id: &str, now: u64) -> Option<LiveTokenGrant>;
    pub fn verify_principal_token(&self, token_id: &str) -> Result<Option<LiveTokenGrant>, &'static str>;
    pub fn verify_principal_token_at(&self, token_id: &str, now: u64) -> Result<Option<LiveTokenGrant>, &'static str>;
    pub fn create(&self, name: &str, role: Role) -> anyhow::Result<CreatedToken>;
    pub fn create_with( &self, name: &str, role: Role, opts: CreateTokenOpts, ) -> anyhow::Result<CreatedToken>;
    pub fn create_with_at( &self, name: &str, role: Role, opts: CreateTokenOpts, now: u64, ) -> anyhow::Result<CreatedToken>;
    pub fn set_status(&self, id: &str, new_status: TokenStatus) -> anyhow::Result<TokenRecord>;
    pub fn renew( &self, id: &str, ttl_secs: u64, rotate: bool, ) -> anyhow::Result<(TokenView, Option<String>)>;
    pub fn renew_at( &self, id: &str, ttl_secs: u64, rotate: bool, now: u64, ) -> anyhow::Result<(TokenView, Option<String>)>;
    pub fn list(&self) -> Vec<TokenView>;
    pub fn expired_active_ids(&self, now: u64) -> Vec<String>;
    pub fn mark_expiry_reported(&self, id: &str) -> bool;
    pub fn expiry_info(&self, id: &str) -> Option<(String, Option<u64>)>;
}
```

- `default_token_store_path` — Resolves `tokens.json` via `harness_core::paths::resolve_app_dir`: `$MINI_HARNESS_CONFIG_DIR/tokens.json` -> `$XDG_CONFIG_HOME/mini_harness/tokens.json` -> `$HOME/.config/mini_harness/tokens.json` -> `.mini_harness/tokens.json` (preserving relative XDG and non-UTF-8 inputs). `write_atomic_secure` persists via `harness_core::private_file` (`create_private_dir_all` + `write_private_atomic` with `RenameMode::CloseFirst`).
- `register_internal_ctl_token` — Generates and registers an ephemeral in-memory controller token for the internal admin agent.  Never persisted to disk and only valid on loopback connections for `Role::Ctl`.
- `register_internal_main_ctl_token` — Generates and registers an ephemeral in-memory controller token for the server Main Agent.  Never persisted to disk and only valid on loopback connections for `Role::Ctl`.
- `is_token_revoked` — Returns `true` when `token_id` refers to a managed token whose status is `Revoked`. Synthetic or unknown principals (e.g. `"telegram"`, `"local"`, `"cli:admin"`) return `false`.
- `create` — Creates a new managed token for `role`, persists it atomically, and returns the one-time plaintext wire secret (`mht_<id>_<64hex>`).
- `create_with` — Like `Self::create` with an optional TTL and (ctl-only) scope.
- `list` — Returns all managed tokens and configured synthetic CLI tokens.
- `mark_expiry_reported` — Returns `true` the first time `id` is reported as expired (for audit de-duplication).

Related server types — [`ServerDb`](../db/API.md#serverdb).

Workspace types → [crates/harness-core/API.md#WorkerInfo](../../../harness-core/API.md#workerinfo).

### fleet::tunnels

[Source](../../src/fleet/tunnels.rs)

#### TunnelEvent

What the consumer of a tunnel receives.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelEvent {
    Data(Vec<u8>),
    Credit(u64),
    Closed(String),
}
```

#### TunnelView

```rust
#[derive(Debug, Clone, Serialize)]
pub struct TunnelView {
    pub id: String,
    pub user: String,
    pub worker: String,
    pub port: u16,
    pub opened_at: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
}
```

#### TunnelRequest

```rust
pub struct TunnelRequest {
    pub port: u16,
    pub actor: AuditActor,
    pub record: bool,
    pub ctl_conn: Option<u64>,
}
```

#### TunnelRegistry

```rust
#[derive(Default)]
pub struct TunnelRegistry { /* opaque */ }
```

#### TunnelHandle

Owning side of a tunnel; dropping it closes the tunnel.

```rust
pub struct TunnelHandle {
    pub id: String,
    pub events: mpsc::UnboundedReceiver<TunnelEvent>,
}
```

```rust
impl TunnelHandle {
    pub fn allowance(&self) -> usize;
    pub fn send(&self, data: &[u8]) -> bool;
    pub fn credit(&self, bytes: u64);
    pub fn close(&self, reason: &str);
}
```

```rust
impl Drop for TunnelHandle {
    fn drop(&mut self);
}
```

Related server types — [`AuditActor`](#auditactor).

### fleet::usage

[Source](../../src/fleet/usage.rs)

#### Counters

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Counters {
    pub rpc_count: u64,
    pub exec_secs: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub prompt_tokens_in: u64,
    pub prompt_tokens_out: u64,
    pub cache_read_tokens: u64,
}
```

```rust
impl Counters {
    pub fn add(&mut self, o: &Counters);
}
```

#### GroupBy

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    Worker,
    Token,
}
```

#### UsageRow

```rust
#[derive(Debug, Clone, Serialize)]
pub struct UsageRow {
    pub id: String,
    pub total: Counters,
    pub buckets: Vec<(u64, Counters)>,
}
```

#### UsageStore

```rust
pub struct UsageStore { /* opaque */ }
```

```rust
impl UsageStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self>;
    pub fn record(&self, group: GroupBy, id: &str, at: u64, delta: &Counters);
    pub fn query(&self, group: GroupBy, from: u64, to: u64) -> Vec<UsageRow>;
    pub fn flush(&self, now: u64);
}
```

### fleet::webhooks

[Source](../../src/fleet/webhooks.rs)

```rust
pub const EVENTS: [&str; 5];
pub const MAX_ATTEMPTS: u32 = 5;
pub fn sign(secret: &str, timestamp: u64, body: &[u8]) -> String;
pub fn render( format: WebhookFormat, event: &str, ts: u64, data: &Value, ) -> (Vec<u8>, Vec<(String, String)>);
pub async fn retry<F, Fut>(base: Duration, mut attempt: F) -> Result<u32, String> where F: FnMut(u32) -> Fut, Fut: Future<Output = Result<(), String>>,;
```

#### WebhookFormat

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebhookFormat {
    Generic,
    Slack,
    Discord,
    Ntfy,
}
```

#### Webhook

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Webhook {
    pub id: String,
    pub url: String,
    pub format: WebhookFormat,
    pub events: Vec<String>,
    pub secret: String,
}
```

```rust
impl Webhook {
    pub fn public_view(&self) -> Value;
}
```

#### WebhookInput

```rust
#[derive(Debug, Deserialize)]
pub struct WebhookInput {
    pub url: String,
    #[serde(default)]
    pub format: WebhookFormat,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub secret: Option<String>,
}
```

#### SsrfPolicy

```rust
#[derive(Debug, Clone, Default)]
pub struct SsrfPolicy {
    pub allow_hosts: Vec<String>,
    pub allow_insecure_localhost: bool,
}
```

```rust
impl SsrfPolicy {
    pub fn from_env() -> Self;
    pub fn check(&self, url: &Url, addrs: &[SocketAddr]) -> Result<(), String>;
    pub async fn resolve_checked(&self, raw: &str) -> Result<(Url, Vec<SocketAddr>), String>;
}
```

- `resolve_checked` — Resolves and checks `raw`; the returned addresses are the only ones to connect to.

#### DeadLetter

```rust
#[derive(Debug, Clone, Serialize)]
pub struct DeadLetter {
    pub webhook_id: String,
    pub event: String,
    pub ts: u64,
    pub attempts: u32,
    pub error: String,
}
```

#### WebhookStore

```rust
pub struct WebhookStore {
    pub policy: SsrfPolicy,
}
```

```rust
impl WebhookStore {
    pub fn open(path: Option<PathBuf>, policy: SsrfPolicy) -> anyhow::Result<Self>;
    pub fn list(&self) -> Vec<Webhook>;
    pub fn dead_letters(&self) -> Vec<DeadLetter>;
    pub async fn add(&self, input: WebhookInput) -> Result<Webhook, String>;
    pub fn remove(&self, id: &str) -> bool;
    pub async fn deliver(&self, hook: &Webhook, event: &str, data: &Value, base: Duration);
    pub fn emit(self: &Arc<Self>, event: &str, data: Value);
}
```

Workspace types → [crates/harness-core/API.md#Url](../../../harness-core/API.md#url).

