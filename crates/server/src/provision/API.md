<!-- synced_at: 61aa028 -->

### provision

[Source](../../src/provision.rs)

`ProvisionError` carries the HTTP status and a message. A claim checks the human channel and the approved request state before minting credentials. Web sessions must have fresh step-up. Claims that require the web session reject a bearer credential.

```rust
pub const REQUEST_TTL_SECS: u64;
pub const MAX_PENDING: usize = 3;
pub const MAX_PER_DAY: usize = 10;
pub const MIN_TOKEN_TTL_SECS: u64 = 300;
pub const MAX_TOKEN_TTL_SECS: u64 = 3600;
pub const DEFAULT_TOKEN_TTL_SECS: u64 = 900;
pub const MAX_BATCH_TTL_SECS: u64;
pub const DEFAULT_BATCH_TTL_SECS: u64 = 86_400;
pub const MAX_BATCH_USES: u32 = 50;
pub const MAX_NOTE_BYTES: usize = 256;
pub fn install_command( server: &str, tls: bool, secret: &str, style: InstallStyle, tags: &[String], ) -> String;
```

#### ProvisionError

```rust
pub type ProvisionError = (u16, String);
```

#### Profile

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    Restricted,
    Full,
}
```

#### ProvisionKind

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProvisionKind {
    Worker { profile: Profile, tags: Vec<String>, },
    WorkerBatch { profile: Profile, tags: Vec<String>, max_uses: u32, },
    Reactivate { worker_id: String, },
}
```

#### ClaimChannel

Channels able to receive a secret. There is deliberately no Telegram or ctl variant.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimChannel {
    WebSession { step_up_fresh: bool },
    AdminBearer,
}
```

#### Origin

Who asked. Attached by the server, never taken from model arguments.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub frontend: String,
    pub principal_id: String,
    pub level: AdminLevel,
}
```

#### ProvisionStatus

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProvisionStatus {
    PendingHuman,
    Approved,
    Claimed,
    Bound { worker_id: String },
    Denied,
    Expired,
    Cancelled,
}
```

#### ProvisionRequest

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvisionRequest {
    pub id: String,
    pub kind: ProvisionKind,
    pub name: String,
    pub ttl_secs: u64,
    pub origin: Origin,
    pub note: String,
    pub params_hash: String,
    pub status: ProvisionStatus,
    pub created_at: u64,
    pub expires_at: u64,
    #[serde(default)]
    pub token_id: Option<String>,
    #[serde(default)]
    pub token_expires_at: Option<u64>,
    #[serde(default)]
    pub bound_workers: Vec<String>,
}
```

#### ClaimedProvision

Result of a successful claim. Returned to the HTTP caller only; never stored.

```rust
#[derive(Clone, Serialize)]
pub struct ClaimedProvision {
    pub id: String,
    pub secret: String,
    pub command: String,
    pub token_id: String,
    pub expires_at: Option<u64>,
    pub max_uses: Option<u32>,
}
```

#### InstallStyle

How the generated install command starts the worker.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStyle {
    Service { full: bool },
    Run,
}
```

#### ProvisionBroker

```rust
pub struct ProvisionBroker { /* opaque */ }
```

```rust
impl ProvisionBroker {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self>;
    pub fn list(&self) -> Vec<ProvisionRequest>;
    pub fn get(&self, id: &str) -> Option<ProvisionRequest>;
    pub fn request( &self, core: &AdminCore, mut kind: ProvisionKind, name: &str, ttl_secs: Option<u64>, note: &str, origin: Origin, ) -> Result<ProvisionRequest, ProvisionError>;
    pub fn decide( &self, core: &AdminCore, id: &str, approve: bool, params_hash: Option<&str>, actor: AuditActor, source: &str, ) -> Result<ProvisionRequest, ProvisionError>;
    pub fn cancel( &self, core: &AdminCore, id: &str, actor: AuditActor, ) -> Result<ProvisionRequest, ProvisionError>;
    pub fn claim( &self, core: &AdminCore, id: &str, channel: ClaimChannel, claimer: &AdminPrincipal, actor: AuditActor, server: &str, tls: bool, ) -> Result<ClaimedProvision, ProvisionError>;
    pub fn bind(&self, core: &AdminCore, token_id: &str, worker_id: &str);
}
```

- `decide` — Human approval or denial of a pending request. `params_hash`, when given, must match what the approver was shown.

Related server types — [`AdminCore`](../fleet/API.md#admincore), [`AdminLevel`](../fleet/API.md#adminlevel), [`AdminPrincipal`](../admin/API.md#adminprincipal), [`AuditActor`](../fleet/API.md#auditactor).

