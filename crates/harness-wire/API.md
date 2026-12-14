<!-- synced_at: a6594c5 -->
# harness-wire — API

Public contract, verified from `crates/harness-wire/src`. Everything is under `harness_wire::tokens`. All JSON uses `snake_case` enum spellings.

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
pub enum TokenSource { Managed, Cli }
```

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
