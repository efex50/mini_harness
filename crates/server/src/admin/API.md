<!-- synced_at: ed2d2e9 -->

### admin

[Source](../../src/admin/mod.rs)

`pub use api::{AdminServerConfig, run_admin_server, serve_admin_with_listener}`

`pub use recording::ShellRecording`

### admin::agent module

[Source](../../src/admin/agent.rs)

#### AdminToolPolicy

Policy governing tool exposure and secret isolation for an `AdminAgent` instance.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminToolPolicy {
    pub enable_ask_human: bool,
    pub seed_autoapprove_setting: bool,
    pub source_tag: &'static str,
    pub main_tools: bool,
}
```

```rust
impl Default for AdminToolPolicy {
    fn default() -> Self;
}
```

```rust
impl AdminToolPolicy {
    pub fn telegram() -> Self;
    pub fn main() -> Self;
}
```

#### AdminAgentConfig

```rust
#[derive(Debug, Clone)]
pub struct AdminAgentConfig {
    pub default_backend: BackendPreset,
    pub custom_cmd: Option<String>,
    pub fleet_addr: String,
    pub fleet_tls: Option<TlsClientOptions>,
    pub autoapprove: bool,
    pub policy: AdminToolPolicy,
}
```

```rust
impl Default for AdminAgentConfig {
    fn default() -> Self;
}
```

#### AdminAgentEvent

```rust
#[derive(Debug, Clone, Serialize)]
pub struct AdminAgentEvent {
    pub id: u64,
    pub ts_ms: u64,
    pub turn: u64,
    pub payload: Value,
}
```

```rust
impl TurnEvent for AdminAgentEvent {
    fn payload(&self) -> &Value;
}
```

#### PendingApprovalView

```rust
#[derive(Debug, Clone, Serialize)]
pub struct PendingApprovalView {
    pub req_id: String,
    pub tool: String,
    pub summary: String,
    pub args: Value,
    pub required_level: AdminLevel,
}
```

#### ApproveOutcome

Result of `AdminAgent::approve`.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApproveOutcome {
    Resolved,
    Unknown,
    Forbidden { required: AdminLevel, },
}
```

#### AdminAgentStatus

```rust
#[derive(Debug, Clone, Serialize)]
pub struct AdminAgentStatus {
    pub busy: bool,
    pub backend: String,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub available_models: Vec<ModelInfo>,
    pub available_reasoning: Vec<ModelInfo>,
    pub has_live_config: bool,
    pub pending_approvals: Vec<PendingApprovalView>,
    pub turn_started_at_ms: Option<u64>,
}
```

#### AdminAgent

Server-side ACP assistant for the bearer Admin API, with separate policies for Main Agent and Telegram sessions. It uses an authenticated loopback MCP bridge with built-in tool blocking.

```rust
pub struct AdminAgent { /* opaque */ }
```

```rust
impl AdminAgent {
    pub fn new(admin: AdminCore, cfg: AdminAgentConfig) -> Arc<Self>;
    pub fn new_with_inbox( admin: AdminCore, cfg: AdminAgentConfig, inbox: Arc<harness_core::inbox::AgentInbox>, ) -> Arc<Self>;
    pub fn inbox(&self) -> Arc<harness_core::inbox::AgentInbox>;
    pub fn new_for_telegram(admin: AdminCore, mut cfg: AdminAgentConfig) -> Arc<Self>;
    pub fn admin_events_receiver_count(&self) -> usize;
    pub fn subscribe_for( &self, level: AdminLevel, last_event_id: Option<u64>, ) -> (Vec<AdminAgentEvent>, broadcast::Receiver<AdminAgentEvent>);
    pub fn subscribe( &self, last_event_id: Option<u64>, ) -> (Vec<AdminAgentEvent>, broadcast::Receiver<AdminAgentEvent>);
    pub fn status(&self) -> AdminAgentStatus;
    pub async fn prompt( self: &Arc<Self>, text: impl Into<String>, backend: Option<BackendPreset>, model: Option<String>, reasoning: Option<String>, principal: AdminPrincipal, ) -> Result<()>;
    pub async fn prompt_with_account( self: &Arc<Self>, text: impl Into<String>, backend: Option<BackendPreset>, account: Option<String>, model: Option<String>, reasoning: Option<String>, principal: AdminPrincipal, ) -> Result<()>;
    pub async fn cancel(&self) -> Result<bool>;
    pub async fn reset(&self) -> Result<()>;
}
```

- `AdminAgent` — First-turn system prompts for non-Main sessions call `render_admin_system_directive` dynamically from [`crate::ops::profile_tool_names`](../../API.md#ops).
- `subscribe_for` — Returns redacted buffered events after `last_event_id` and a live receiver for the authorized level.
- `subscribe` — Subscribes to the live SSE event stream (fail-safe `Viewer` stream), returning buffered events after `last_event_id`.
- `status` — Returns a point-in-time status snapshot for the Admin API.
- `cancel` — Requests cancellation of the currently active ACP turn and rejects pending approvals.

```rust
impl AdminAgent {
    pub fn is_approval_pending(&self, req_id: &str) -> bool;
    pub fn approve(&self, req_id: &str, allow: bool, approver: &AdminPrincipal) -> ApproveOutcome;
    pub fn approve_with_source( &self, req_id: &str, allow: bool, approver: &AdminPrincipal, source: &str, ) -> ApproveOutcome;
}
```

- `is_approval_pending` — Returns `true` when `req_id` is still awaiting an operator approval decision.
- `approve` — Resolves a pending operator approval gate by `req_id`. Returns `Unknown` if unknown or expired.  The approver's level must satisfy the entry's `required_level` (token mutations need admin); otherwise the entry is left pending and `Forbidden` is returned.

Related server types — [`AdminCore`](../fleet/API.md#admincore), [`AdminLevel`](../fleet/API.md#adminlevel), [`AdminPrincipal`](#adminprincipal).

Workspace types → [crates/harness-agent/API.md#BackendPreset](../../../harness-agent/API.md#backendpreset), [crates/harness-agent/API.md#ModelInfo](../../../harness-agent/API.md#acptypes), [crates/harness-core/API.md#TlsClientOptions](../../../harness-core/API.md#tlsclientoptions).

### admin::api

See the [Admin HTTP route contract](../../API.md#admin-http) for the bearer API, SSE streams (`/api/events` emits [`FleetAlert`](../../../harness-wire/API.md#harness_wirefleet_alert) on `alert` frames), and provisioning claims.

[Source](../../src/admin/api.rs)

```rust
pub async fn run_admin_server(cfg: AdminServerConfig, core: AdminCore) -> anyhow::Result<()>;
pub async fn serve_admin_with_listener( listener: TcpListener, cfg: AdminServerConfig, core: AdminCore, agent: Arc<AdminAgent>, ) -> anyhow::Result<()>;
```

#### AdminServerConfig

```rust
#[derive(Debug, Clone)]
pub struct AdminServerConfig {
    pub listen: String,
    pub admin_token: Option<String>,
    pub extra_hosts: Vec<String>,
    pub tls: Option<TlsServerOptions>,
    pub insecure_non_loopback: bool,
    pub agent_cfg: AdminAgentConfig,
    pub rate_limit_rpm: Option<u32>,
}
```

Related server types — [`AdminAgent`](#adminagent), [`AdminAgentConfig`](#adminagentconfig), [`AdminCore`](../fleet/API.md#admincore).

Workspace types → [crates/harness-core/API.md#TlsServerOptions](../../../harness-core/API.md#tlsserveroptions).

### admin::auth module

[Source](../../src/admin/auth.rs)

```rust
pub const CLI_ADMIN_TOKEN_ID: &str = "cli:admin";
```

#### AdminPrincipal

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminPrincipal {
    pub level: AdminLevel,
    pub token_id: String,
    pub token_name: String,
}
```

#### AdminIdentity

The principal behind an authenticated bearer request.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminIdentity {
    pub principal: AdminPrincipal,
}
```

#### AuthFailure

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailure {
    Unauthorized(&'static str),
    Forbidden(&'static str),
    RateLimited,
}
```

#### AdminAuth

```rust
pub struct AdminAuth { /* opaque */ }

impl AdminAuth {
    pub fn new(bound_addr: SocketAddr, configured_listen: &str, provided_token: Option<&str>, extra_hosts: &[String]) -> anyhow::Result<(Self, Option<String>)>;
    pub fn with_rate_limit(self, max_failures: u32, window: Duration) -> Self;
    pub fn with_tokens(self, tokens: Arc<TokenStore>) -> Self;
    pub fn check_host(&self, host_header: Option<&str>) -> bool;
    pub fn check_origin(&self, origin_header: Option<&str>, expected_scheme: &str, host: &str) -> bool;
    pub fn subjects(&self, identity: &AdminIdentity) -> Vec<String>;
    pub fn authenticate_request(&self, req: &HttpRequest, expected_scheme: &str, peer: SocketAddr) -> Result<AdminIdentity, AuthFailure>;
    pub fn identity_still_valid(&self, identity: &AdminIdentity) -> bool;
    pub fn is_token_id_active(&self, token_id: &str) -> bool;
}
```

`authenticate_request` checks a bearer credential and validates Origin when provided. `subjects` provides the token identifiers used for group bindings. SSE handlers revalidate the bearer identity while streaming.

Related server types — [`AdminLevel`](../fleet/API.md#adminlevel), [`HttpRequest`](#httprequest), [`TokenStore`](../fleet/API.md#tokenstore).

### admin::bulk

[Source](../../src/admin/bulk.rs)

```rust
pub const BULK_RING_MAX_EVENTS: usize = 4000;
pub const BULK_RING_MAX_BYTES: usize;
pub const BULK_BROADCAST_CAPACITY: usize = 1024;
pub const BULK_HISTORY_CAP: usize = 32;
pub const BULK_RETAINED_BYTES_CAP: usize;
pub const BULK_SAMPLE_BYTES_CAP: usize = 4096;
pub const BULK_MAX_WORKERS: usize = 512;
```

#### BulkExecBody

```rust
#[derive(Debug, Deserialize)]
pub struct BulkExecBody {
    pub selector: String,
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_parallel: Option<usize>,
    #[serde(skip)]
    pub runbook_id: Option<String>,
    #[serde(skip)]
    pub runbook_name: Option<String>,
}
```

#### BulkStreamEvent

```rust
#[derive(Debug, Clone, Serialize)]
pub struct BulkStreamEvent {
    pub seq: u64,
    pub ts_ms: u64,
    pub payload: Value,
}
```

#### BulkCounts

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BulkCounts {
    pub ok: usize,
    pub failed: usize,
    pub timeout: usize,
    pub cancelled: usize,
    pub denied: usize,
    pub busy: usize,
    pub offline: usize,
}
```

#### BulkRow

```rust
#[derive(Debug, Clone, Serialize)]
pub struct BulkRow {
    pub worker: String,
    pub exec_id: Option<String>,
    pub status: String,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub bytes: u64,
    pub dropped_bytes: u64,
    pub output_hash: Option<String>,
}
```

#### BulkGroup

```rust
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BulkGroup {
    pub key: String,
    pub exit_code: Option<i32>,
    pub status: String,
    pub workers: Vec<String>,
    pub sample: String,
    pub bytes: u64,
}
```

#### BulkExecManager

Manages multi-worker bulk command executions with bounded parallelism, live SSE streaming, output grouping, cancellation, and persistent task history.

```rust
pub struct BulkExecManager { /* opaque */ }
```

```rust
impl BulkExecManager {
    pub fn new(core: AdminCore) -> Arc<Self>;
    pub fn start( &self, body: BulkExecBody, actor: AuditActor, task_actor: TaskActor, rerun_of: Option<String>, ) -> Result<(String, Vec<String>), (u16, String)>;
    pub fn start_scoped( &self, body: BulkExecBody, actor: AuditActor, task_actor: TaskActor, rerun_of: Option<String>, allowed: Option<&std::collections::HashSet<String>>, ) -> Result<(String, Vec<String>), (u16, String)>;
    pub fn workers_of(&self, bulk_id: &str) -> Option<Vec<String>>;
    pub fn snapshot(&self, bulk_id: &str) -> Option<Value>;
    pub fn list(&self) -> Vec<Value>;
    pub fn subscribe( &self, bulk_id: &str, last_seq: Option<u64>, ) -> Option<(Vec<BulkStreamEvent>, broadcast::Receiver<BulkStreamEvent>)>;
    pub fn cancel(&self, bulk_id: &str) -> bool;
}
```

- `start_scoped` — `Self::start` limited to the workers in `allowed` (R10 group scope).
- `workers_of` — Returns a JSON snapshot of `bulk_id` (meta, rows, counts, and groups if done). Worker ids targeted by a bulk.

Related server types — [`AdminCore`](../fleet/API.md#admincore), [`AuditActor`](../fleet/API.md#auditactor), [`TaskActor`](../fleet/API.md#taskactor).

### admin::groups

[Source](../../src/admin/groups.rs)

#### GroupBinding

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupBinding {
    #[serde(default)]
    pub id: String,
    pub subject: String,
    pub role: AdminLevel,
    pub scope_tags: Vec<String>,
}
```

#### GroupStore

```rust
pub struct GroupStore { /* opaque */ }
```

```rust
impl GroupStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self>;
    pub fn list(&self) -> Vec<GroupBinding>;
    pub fn add(&self, mut binding: GroupBinding) -> Result<GroupBinding, String>;
    pub fn remove(&self, id: &str) -> bool;
}
```

Related server types — [`AdminLevel`](../fleet/API.md#adminlevel).

### admin::http

[Source](../../src/admin/http.rs)

```rust
pub const MAX_HEADER_BYTES: usize;
pub const MAX_BODY_BYTES: usize;
pub const MAX_HEADER_COUNT: usize = 64;
pub const READ_TIMEOUT: Duration;
pub fn split_path_query(target: &str) -> (&str, Option<&str>);
pub async fn read_http_request<R: AsyncRead + Unpin>( reader: &mut BufReader<R>, ) -> Result<HttpRequest, ParseError>;
pub async fn write_sse_headers<W: AsyncWrite + Unpin>(writer: &mut W) -> io::Result<()>;
pub fn format_sse_event(id: Option<u64>, event: Option<&str>, data: &str) -> String;
pub fn format_sse_event_str(id: Option<&str>, event: Option<&str>, data: &str) -> String;
pub fn status_reason(status: u16) -> &'static str;
```

#### HttpRequest

```rust
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub raw_target: String,
    pub path: String,
    pub query: Option<String>,
    pub version: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}
```

```rust
impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str>;
}
```

#### ParseError

```rust
#[derive(Debug)]
pub enum ParseError {
    Eof,
    Timeout,
    Http { status: u16, message: &'static str },
    Io(io::Error),
}
```

```rust
impl From<io::Error> for ParseError {
    fn from(err: io::Error) -> Self;
}
```

#### HttpResponse

```rust
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}
```

```rust
impl HttpResponse {
    pub fn new(status: u16) -> Self;
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self;
    pub fn body(mut self, bytes: impl Into<Vec<u8>>) -> Self;
    pub fn text(status: u16, body: impl Into<String>) -> Self;
    pub fn json<T: Serialize>(status: u16, value: &T) -> Self;
    pub fn error_json(status: u16, message: &str) -> Self;
    pub async fn write_to<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> io::Result<()>;
}
```

### admin::device_owners

[Source](../../src/admin/device_owners.rs)

Manual and observed ownership records persist in `device_owners.json` beside the token store. Ownership is informational and grants no access.

#### OwnerSource

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OwnerSource {
    Manual,
    Observed,
}
```

#### DeviceOwner

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceOwner {
    pub worker_id: String,
    pub user_sub: String,
    pub source: OwnerSource,
    pub last_seen: u64,
}
```

#### DeviceOwnerStore

```rust
pub struct DeviceOwnerStore { /* opaque */ }
```

```rust
impl DeviceOwnerStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self>;
    pub fn list(&self) -> Vec<DeviceOwner>;
    pub fn set_manual(&self, worker_id: &str, user_sub: &str, now: u64);
    pub fn observe(&self, worker_id: &str, logged_in: &[String], now: u64);
}
```

- `observe` — Derives an owner from the inventory's logged-in users; never overrides a manual one. This is informational only and grants no access.

Related server types — [`AdminLevel`](../fleet/API.md#adminlevel).

### admin::ratelimit

[Source](../../src/admin/ratelimit.rs)

```rust
pub const DEFAULT_RATE_LIMIT_RPM: u32 = 120;
pub const DEFAULT_RATE_LIMIT_BURST: u32 = 60;
pub const COST_STANDARD: u32 = 1;
pub const COST_HEAVY: u32 = 5;
pub const MAX_BUCKETS: usize = 4096;
pub fn request_cost(method: &str, path: &str) -> u32;
```

#### RateLimitDecision

Outcome of a rate limit check.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitDecision {
    Allowed { remaining: u32 },
    Limited { retry_after_secs: u64 },
}
```

#### TokenRateLimiter

Per-`token_id` millitoken-bucket rate limiter.  Must only be invoked AFTER authentication succeeds so unauthenticated traffic cannot fill the bounded bucket map (`MAX_BUCKETS = 4096`).

```rust
pub struct TokenRateLimiter { /* opaque */ }
```

```rust
impl TokenRateLimiter {
    pub fn from_rpm(rpm_opt: Option<u32>) -> Self;
    pub fn new(rpm: u32, burst: u32) -> Self;
    pub fn with_max_buckets(rpm: u32, burst: u32, max_buckets: usize) -> Self;
    pub fn summary(&self) -> (u32, u32);
    pub fn is_enabled(&self) -> bool;
    pub fn check(&self, token_id: &str, cost: u32) -> RateLimitDecision;
    pub fn check_at(&self, token_id: &str, cost: u32, now_ms: u64) -> RateLimitDecision;
}
```

- `summary` — Returns `(rpm, burst)` for `GET /api/usage` summary reporting.

### admin::rbac

[Source](../../src/admin/rbac.rs)

```rust
pub fn bindings_for<'a>( bindings: &'a [GroupBinding], subjects: &'a [String], ) -> impl Iterator<Item = &'a GroupBinding>;
pub fn scope_role( bindings: &[GroupBinding], subjects: &[String], admin_tags: &[String], ) -> Option<AdminLevel>;
pub fn authorize_worker_scope( bindings: &[GroupBinding], subject: &str, worker_admin_tags: &[String], ) -> bool;
pub fn may_retag( bindings: &[GroupBinding], subjects: &[String], old_tags: &[String], new_tags: &[String], ) -> bool;
pub fn scope_rule<'a>(method: &str, path: &'a str) -> ScopeRule<'a>;
pub fn required_level(method: &str, path: &str) -> AdminLevel;
```

- `scope_role` — Highest role `subject`'s bindings grant on a worker carrying `admin_tags`. A binding needs *all* of its scope tags; an empty scope grants nothing. `admin_tags` must be server-side admin tags only: worker self-reported tags never grant scope (R10).

#### ScopeRule

How a request from a group-bound (scoped) principal is treated. Anything not listed is denied, so new routes are never accidentally global for scoped users.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeRule<'a> {
    Open,
    Worker(&'a str),
    BodyWorker(&'static str),
    CopyBoth,
    Filtered,
    Bulk(&'a str),
    Deny,
}
```

Related server types — [`AdminLevel`](../fleet/API.md#adminlevel), [`GroupBinding`](#groupbinding).

### admin::recording

[Source](../../src/admin/recording.rs)

→ [crates/harness-core/API.md#cast](../../../harness-core/API.md#cast)

```rust
pub const MAX_RECORDING_ID_LEN: usize = 128;
pub fn default_recordings_dir_for(token_store: &Path) -> PathBuf;
pub fn is_safe_recording_id(id: &str) -> bool;
```

- `default_recordings_dir_for` — Returns `<dir of tokens.json>/recordings`.

#### ShellRecording

Legacy configuration values for shell recording creation. The current server reads existing archives.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ShellRecording {
    Off,
    Optional,
    Required,
}
```

```rust
impl ShellRecording {
    pub fn as_str(self) -> &'static str;
}
```

#### RecordingRecord

Metadata persisted as one JSON line in `recordings/index.jsonl` when a recording finishes.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingRecord {
    pub id: String,
    pub shell_id: String,
    pub worker: String,
    pub actor: String,
    pub started_ms: u64,
    pub duration_ms: u64,
    pub bytes: u64,
    pub width: u16,
    pub height: u16,
    pub file: String,
    pub truncated: bool,
    pub input_recorded: bool,
    #[serde(default)]
    pub dropped_events: u64,
}
```

#### RecordingStore

Read-only index of existing `.cast` files in `recordings/index.jsonl`.

```rust
pub struct RecordingStore { /* opaque */ }
```

```rust
impl RecordingStore {
    pub fn open(dir: Option<PathBuf>) -> Self;
    pub fn list(&self, worker: Option<&str>, limit: usize) -> Vec<RecordingRecord>;
    pub fn read_cast(&self, id: &str) -> Option<Vec<u8>>;
}
```


### admin::tools

[Source](../../src/admin/tools.rs)

```rust
pub const ADMIN_BRIDGE_SECRET_ENV: &str;
pub const ADMIN_MCP_PROFILE_ENV: &str;
pub const ADMIN_MCP_SERVER_NAME: &str;
pub const ADMIN_TOOL_NAMES: &[&str]; // re-exported from crate::ops::ADMIN_TOOL_NAMES
pub const ASK_HUMAN_TOOL_NAME: &str;
pub const TELEGRAM_TOOL_NAME: &str;
pub const TG_SEND_TOOL_NAME: &str;
pub const TG_CONTACTS_TOOL_NAME: &str;
pub const INBOX_TOOL_NAME: &str;
pub const ADMIN_MCP_TELEGRAM_ENV: &str;
pub fn admin_tool_schemas() -> Vec<Value>;
pub fn admin_tool_schemas_with_opts(opts: AdminMcpOptions) -> Vec<Value>;
pub fn telegram_tool_schema() -> Value;
pub fn tg_send_tool_schema() -> Value;
pub fn tg_contacts_tool_schema() -> Value;
pub fn is_admin_mcp_tool( title: &str, raw_input: &Value, meta: Option<&Value>, ) -> Option<&'static str>;
pub fn is_admin_tool_read_only(name: &str, arguments: &Value) -> bool;
pub async fn run_admin_mcp_stdio(connect_addr: &str) -> anyhow::Result<()>;
pub async fn run_admin_mcp_stdio_with_opts( connect_addr: &str, opts: AdminMcpOptions, ) -> anyhow::Result<()>;
```

Thin wrapper over [`crate::ops`](../../API.md#ops): `ADMIN_TOOL_NAMES`, `admin_tool_schemas_with_opts`, `is_admin_tool_read_only`, and `admin-mcp` schema selection delegate to `ops`, and `is_admin_mcp_tool` resolves canonical names via `ops::canonical_server_op_name` (including `worker_*` proxies, which `admin/agent/bridge.rs` blocks for non-Main ACP permission requests).

- `admin_tool_schemas` — Returns the base Admin MCP schemas (`admin_tokens`, `admin_connections`, `fleet`, `inbox`, `tg_send`). Intentionally excludes any server shell or server filesystem read/write tools.
- `admin_tool_schemas_with_opts` — Delegates to `ops::admin_tool_schemas_with_opts(opts)` (adds `ask_human` when `opts.with_ask_human` is set).
- `is_admin_tool_read_only` — Delegates to `ops::is_admin_tool_read_only(name, arguments)`; returns `true` iff invoking `name` with `arguments` is strictly read-only.
- `run_admin_mcp_stdio` — Runs the authenticated admin MCP stdio proxy (`mini_harness admin-mcp --connect <addr>`). Fails fast if `MINI_HARNESS_ADMIN_BRIDGE_SECRET` is missing or empty.

#### AdminMcpOptions

Options controlling which tools and actions are exposed by `admin-mcp`.

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdminMcpOptions {
    pub telegram_safe: bool,
    pub with_ask_human: bool,
}
```

### admin::workers

[Source](../../src/admin/workers.rs)

```rust
pub const WORKER_RING_MAX_EVENTS: usize = 2000;
pub const WORKER_RING_MAX_BYTES: usize;
pub const WORKER_BROADCAST_CAPACITY: usize = 1024;
pub const WORKER_HUB_CAP: usize = 256;
pub fn normalize_fleet_event(mut ev: Value) -> Value;
```

#### WorkerStreamEvent

```rust
#[derive(Debug, Clone, Serialize)]
pub struct WorkerStreamEvent {
    pub epoch: u64,
    pub seq: u64,
    pub ts_ms: u64,
    pub payload: Value,
}
```

#### WorkerPromptBody

```rust
#[derive(Debug, Deserialize)]
pub struct WorkerPromptBody {
    pub text: String,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub show_thoughts: bool,
}
```

#### WorkerExecBody

```rust
#[derive(Debug, Deserialize)]
pub struct WorkerExecBody {
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}
```

#### WorkerCancelBody

```rust
#[derive(Debug, Deserialize)]
pub struct WorkerCancelBody {
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub exec_id: Option<String>,
}
```

#### AdminWorkerHub

Manages per-worker console streams, prompts, streamed execs, and cancellation.

```rust
pub struct AdminWorkerHub { /* opaque */ }
```

```rust
impl AdminWorkerHub {
    pub fn new(core: AdminCore) -> Arc<Self>;
    pub fn subscribe( &self, worker_id: &str, last: Option<(u64, u64)>, ) -> ( Vec<WorkerStreamEvent>, broadcast::Receiver<WorkerStreamEvent>, );
    pub async fn start_prompt( &self, worker_id: &str, body: WorkerPromptBody, actor: AuditActor, actor_name: String, rerun_of: Option<String>, resume_session: Option<String>, ) -> Result<String, (u16, String)>;
    pub fn start_exec( &self, worker_id: &str, body: WorkerExecBody, actor: AuditActor, actor_name: String, rerun_of: Option<String>, ) -> Result<String, (u16, String)>;
    pub fn cancel( &self, worker_id: &str, body: WorkerCancelBody, level: AdminLevel, ) -> Result<bool, (u16, String)>;
}
```

Related server types — [`AdminCore`](../fleet/API.md#admincore), [`AdminLevel`](../fleet/API.md#adminlevel), [`AuditActor`](../fleet/API.md#auditactor).

