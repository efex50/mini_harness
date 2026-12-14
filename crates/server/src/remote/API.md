<!-- synced_at: 61aa028 -->

### remote

[Source](../../src/remote.rs)

```rust
pub const DEFAULT_IDLE_RELEASE_SECS: u64 = 300;
pub async fn run_server(cfg: ServerConfig) -> Result<()>;
pub async fn run_server_with_state(cfg: ServerConfig, state: Arc<FleetState>) -> Result<()>;
pub async fn serve_with_listener( listener: TcpListener, cfg: ServerConfig, state: Arc<FleetState>, ) -> Result<()>;
pub async fn serve_with_listener_and_accounts( listener: TcpListener, cfg: ServerConfig, state: Arc<FleetState>, account_store: Option<AccountStore>, harness_settings: Option<HarnessSettings>, ) -> Result<()>;
```

#### ServerConfig

```rust
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub listen: String,
    pub token: Option<String>,
    pub default_backend: BackendPreset,
    pub custom_cmd: Option<String>,
    pub allow_agent_tools: bool,
    pub fleet: FleetServerConfig,
    pub tls: Option<crate::tls::TlsServerOptions>,
    pub idle_release: Duration,
    pub remote_use_accounts: bool,
    pub remote_allow_account_pin: bool,
    pub account_health_interval_secs: u64,
}
```

```rust
impl Default for ServerConfig {
    fn default() -> Self;
}
```

Related server types — [`FleetState`](../fleet/API.md#fleetstate).

Workspace types → [crates/harness-agent/API.md#AccountStore](../../../harness-agent/API.md#accounts-mod), [crates/harness-agent/API.md#BackendPreset](../../../harness-agent/API.md#backendpreset), [crates/harness-core/API.md#FleetServerConfig](../../../harness-core/API.md#fleetserverconfig), [crates/harness-agent/API.md#HarnessSettings](../../../harness-agent/API.md#harnesssettings), [crates/harness-core/API.md#TlsServerOptions](../../../harness-core/API.md#tlsserveroptions).

### remote::file_transfer

[Source](../../src/remote.rs)

```rust
pub const TRANSFER_CHUNK_BYTES: usize;
pub const TRANSFER_MAX_BYTES: u64;
pub fn sanitize_transfer_name(raw: &str) -> Result<String, String>;
pub fn unique_name(root: &Path, name: &str) -> String;
```

- `sanitize_transfer_name` — Strips directories, rejects dot names and replaces dangerous characters.
- `unique_name` — Adds " (1)", " (2)" ... before the extension when the target already exists.

#### StartParams

remote/file_transfer_start params.

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct StartParams {
    pub transfer_id: String,
    pub direction: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
    #[serde(default)]
    pub overwrite: bool,
}
```

#### ChunkParams

remote/file_transfer_chunk params.

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct ChunkParams {
    pub transfer_id: String,
    pub offset: u64,
    #[serde(default)]
    pub b64: Option<String>,
}
```

#### FinishParams

remote/file_transfer_finish params.

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct FinishParams {
    pub transfer_id: String,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub total_size: Option<u64>,
}
```

#### FileTransferStore

Per-connection store of in-flight transfers.

```rust
pub struct FileTransferStore { /* opaque */ }
```

```rust
impl FileTransferStore {
    pub fn new(root: impl Into<PathBuf>) -> anyhow::Result<Self>;
    pub fn root(&self) -> &Path;
    pub fn handle(&self, method: &str, params: &Value) -> Result<Value, String>;
}
```

