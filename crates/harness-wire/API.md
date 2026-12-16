<!-- synced_at: HEAD_AFTER_COMMIT -->
# harness-wire — API

Public contract, verified from `crates/harness-wire/src`. Modules: `tokens`, `main_events`, `fleet_alert`. All JSON enums use `snake_case` spellings unless noted.

## `harness_wire::tokens`

### ParseEnumError

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseEnumError { /* private message */ }
impl ParseEnumError { pub fn message(&self) -> &str; }
impl fmt::Display for ParseEnumError {}
impl std::error::Error for ParseEnumError {}
```

Error type of `Role::from_str` / `AdminLevel::from_str`. Messages are unchanged from the former `anyhow` errors: ``unknown token role `x` (expected worker, client, ctl, or admin)`` and ``unknown admin level `x` (expected viewer, operator, or admin)`` (value trimmed and lower-cased).

### Role

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role { Worker, Client, Ctl, Admin }
impl fmt::Display for Role {}            // "worker" | "client" | "ctl" | "admin"
impl FromStr for Role { type Err = ParseEnumError; }  // trim + ASCII case-insensitive
```

### AdminLevel

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdminLevel { Viewer, Operator, Admin }   // viewer < operator < admin
impl AdminLevel { pub fn as_str(self) -> &'static str; }
impl fmt::Display for AdminLevel {}
impl FromStr for AdminLevel { type Err = ParseEnumError; }
```

### TokenStatus

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenStatus { Active, Frozen, Revoked }
impl fmt::Display for TokenStatus {}
```

### TokenSource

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

`#[serde(other)] Unknown` enables forward-compatible client `TokenView` decoding, while `Role`, `AdminLevel`, and `TokenStatus` stay strict (server-deserialized).

### TokenScope

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenScope {
    #[serde(default)] pub workers: Vec<String>,
    #[serde(default)] pub actions: Vec<String>,
    #[serde(default)] pub tools: Vec<String>,
}
impl TokenScope {
    pub fn allows_action(&self, action: &str) -> bool; // empty actions = all
    pub fn allows_tool(&self, name: &str) -> bool;     // empty tools = all; trim + ASCII case-insensitive
}
```

Validation (`normalized`) and worker matching (`allows_worker`) are the server's `TokenScopeExt` (→ crates/server/src/fleet/API.md).

### TokenView

Public view of a token (`GET /api/tokens` → `tokens[]`, `POST /api/tokens` → `token`). Never contains the secret or its hash. Fields in serialization order:

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenView {
    pub id: String,
    pub name: String,
    pub role: Role,
    pub status: TokenStatus,
    #[serde(default)] pub effective_status: String,   // status, or "expired" / "exhausted" for an active token
    pub source: TokenSource,
    pub created_at: u64,
    pub last_used_at: Option<u64>,
    pub last_used_peer: Option<String>,
    pub active_connections: usize,
    pub connected_ids: Vec<String>,
    #[serde(default)] pub expires_at: Option<u64>,
    #[serde(default)] pub expired: bool,
    #[serde(default)] pub expiring_soon: bool,        // valid, expires within 72 h
    #[serde(default)] pub scope: Option<TokenScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub admin_level: Option<AdminLevel>,
    #[serde(default)] pub enroll: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub bound_worker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub max_uses: Option<u32>,
    #[serde(default)] pub uses_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub remaining_uses: Option<u32>,
    #[serde(default)] pub exhausted: bool,
    #[serde(default)] pub debug_unlimited: bool,
    #[serde(default)] pub activation: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub allowed_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub reactivate_worker_id: Option<String>,
}
```

Decoding: `id`, `name`, `role`, `status`, `source`, `created_at`, `active_connections`, `connected_ids` are required; every other field may be absent (an absent `Option` equals `null`). Unknown fields are ignored. Encoding always emits the non-skipped fields, writing `null` for unset `last_used_*`, `expires_at`, `scope`.

## `harness_wire::main_events`

Typed view of the `main/event` ctl notification stream (28 known kinds plus `Unknown`). All payload structs derive `Debug, Clone, PartialEq, Default, Serialize, Deserialize` with `#[serde(default)]` (unless noted) and ignore unknown fields. Text, optional-text, and boolean fields use lenient decoders (wrong-typed strings become compact JSON; wrong-typed bools become `false`/`None`), while wrong-typed numeric fields or non-object payloads cause `MainEventBody::from_parts` to return `MainEventBody::Unknown`.

### MainEventFrame

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MainEventFrame {
    #[serde(default)] pub id: u64,
    #[serde(default)] pub ts_ms: u64,
    #[serde(default)] pub kind: String,
    #[serde(default)] pub payload: Value,
}
impl MainEventFrame {
    pub fn new(id: u64, ts_ms: u64, body: &MainEventBody) -> Self;
    pub fn body(&self) -> MainEventBody;
}
```

### MainEventBody

```rust
pub const KINDS: &[&str]; // 28 known frame kinds

#[derive(Debug, Clone, PartialEq)]
pub enum MainEventBody {
    // Forwarded AdminAgent kinds (to_payload inserts inner `"kind": <kind>`)
    User(TextPayload),
    Agent(TextPayload),
    Thought(TextPayload),
    Status(TextPayload),
    Error(TextPayload),
    ToolCall(ToolCallPayload),
    ToolUpdate(ToolUpdatePayload),
    ConfigUpdated(ConfigUpdatedPayload),
    Blocked(BlockedPayload),
    ApprovalRequest(ApprovalRequestPayload),
    ApprovalResolved(ApprovalResolvedPayload),
    Tool(ToolSummaryPayload),
    TurnStart(TurnStartPayload),
    Reset(ResetPayload),
    TurnDone(TurnDonePayload),
    // Hub-native kinds (no inner tag)
    ModeChanged(ModeChangedPayload),
    Compacted(CompactedPayload),
    QueueUpdated(QueueUpdatedPayload),
    AskHuman(AskHumanPayload),
    AskResolved(AskResolvedPayload),
    HandoffNote(HandoffNotePayload),
    HandoffProgress(HandoffProgressPayload),
    HandoffDone(HandoffDonePayload),
    HandoffError(HandoffErrorPayload),
    // Fleet-forwarded kinds (to_payload inserts inner `"type": <fleet_event_type>`)
    ProvisionCard(ProvisionCardPayload),                   // type: "provision_requested"
    ProvisionResolved(ProvisionResolvedPayload),           // type: "provision_resolved"
    WorkerApproval(WorkerApprovalPayload),                 // type: "worker_approval_requested"
    WorkerApprovalResolved(WorkerApprovalResolvedPayload), // type: "worker_approval_resolved"
    Unknown { kind: String, payload: Value },
}
impl MainEventBody {
    pub fn kind(&self) -> &str;
    pub fn to_payload(&self) -> Value;
    pub fn from_parts(kind: &str, payload: Value) -> Self; // never fails; falls back to Unknown
}
```

### Forwarded AdminAgent payloads

```rust
pub struct TextPayload { pub text: String }
pub struct ToolCallPayload { pub id: String, pub title: String, pub status: String }
pub struct ToolUpdatePayload { pub id: String, pub title: Option<String>, pub status: Option<String>, pub output: Option<String> }
pub struct ConfigUpdatedPayload { pub status: Value }
pub struct BlockedPayload {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")] pub reason: Option<String>,
}
pub struct ApprovalRequestPayload { pub req_id: String, pub tool: String, pub summary: String, pub args: Value, pub required_level: String }
pub struct ApprovalResolvedPayload { pub req_id: String, pub allowed: bool, pub by: String, pub source: String }
pub struct ToolSummaryPayload { pub name: String, pub summary: String, pub is_error: bool }
pub struct TurnStartPayload { pub backend: String }
pub struct ResetPayload {}
pub struct TurnDonePayload {
    #[serde(skip_serializing_if = "Option::is_none")] pub ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub stop_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub error: Option<String>,
}
impl TurnDonePayload { pub fn ok_or_default(&self) -> bool; }
```

### Hub-native payloads

```rust
pub struct ModeChangedPayload { pub approval_mode: String }
pub struct CompactedPayload { pub turns: u64, pub chars: u64, pub reason: String, pub idle_secs: Option<u64> }
pub struct QueueUpdatedPayload { pub queued: u64, pub items: Vec<Value> }
pub struct AskView { pub ask_id: String, pub question: String, pub options: Vec<String>, pub expires_at: u64 }
pub struct AskHumanPayload {
    #[serde(skip_serializing_if = "Option::is_none")] pub handoff_id: Option<String>,
    pub ask: AskView,
}
pub struct AskResolvedPayload { pub ask_id: String }
pub struct HandoffNotePayload { pub id: String, pub text: String }
pub struct HandoffPhasePayload { #[serde(default)] pub id: String, pub phase: String, pub summary: String } // phase & summary required on decode
pub struct HandoffStepPayload { pub id: String, pub event: Option<Value>, pub title: Option<Value> }
#[serde(untagged)]
pub enum HandoffProgressPayload { Phase(HandoffPhasePayload), Step(HandoffStepPayload) }
pub struct HandoffDonePayload { pub id: String, pub state: Value, pub outcome: Value }
pub struct HandoffErrorPayload { pub id: String, pub error: Value }
```

### Fleet-forwarded payloads

```rust
pub struct ProvisionCardPayload {
    pub id: String, pub name: String, pub request: Value, pub origin: String,
    pub note: String, pub params_hash: String, pub expires_at: u64,
}
impl ProvisionCardPayload {
    pub fn profile(&self) -> Option<&str>; // request.profile
    pub fn tags(&self) -> Vec<String>;     // request.tags string entries
}
pub struct ProvisionResolvedPayload { pub id: String, pub approved: bool, pub by: String, pub source: String }
pub struct WorkerApprovalPayload { pub approval_id: String, pub worker_id: String, pub task_id: Option<String>, pub owner: String, pub title: String, pub created_ms: u64 }
pub struct WorkerApprovalResolvedPayload { pub approval_id: String, pub worker_id: String, pub allowed: bool, pub by: String, pub source: String }
```

## `harness_wire::fleet_alert`

Public display projection of one fleet alert (`event: alert` SSE data on `/api/events`). All fields derive `Default` and carry `#[serde(default)]`; unknown fields are ignored.

```rust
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

pub const KNOWN_KINDS: &[&str];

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
    pub fn is_known_kind(&self) -> bool; // true when kind is in KNOWN_KINDS
}
```
