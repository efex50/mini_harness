<!-- synced_at: 61aa028 -->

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
    pub allow_token_create: bool,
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

Web-only Server Main Agent managing tokens, live connections, and fleet orchestration via an authenticated loopback MCP bridge with built-in tool blocking.

```rust
pub struct AdminAgent { /* opaque */ }
```

```rust
impl AdminAgent {
    pub fn new(admin: AdminCore, cfg: AdminAgentConfig) -> Arc<Self>;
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

- `subscribe_for` — Subscribes to the live SSE event stream for `level`, returning buffered events after `last_event_id`.  Only `AdminLevel::Admin` receives plaintext `token_secret` events; `Viewer` and `Operator` receive redacted events.
- `subscribe` — Subscribes to the live SSE event stream (fail-safe `Viewer` stream), returning buffered events after `last_event_id`.
- `status` — Returns a point-in-time status snapshot for the admin UI.
- `cancel` — Requests cancellation of the currently active ACP turn and rejects pending approvals.

```rust
impl AdminAgent {
    pub fn is_approval_pending(&self, req_id: &str) -> bool;
    pub fn approve(&self, req_id: &str, allow: bool, approver: &AdminPrincipal) -> ApproveOutcome;
    pub fn approve_with_source( &self, req_id: &str, allow: bool, approver: &AdminPrincipal, source: &str, ) -> ApproveOutcome;
}
```

- `is_approval_pending` — Returns `true` when `req_id` is still awaiting an operator approval decision.
- `approve` — Resolves a pending operator approval gate by `req_id`. Returns `false` if unknown/expired.  The approver's level must satisfy the entry's `required_level` (token mutations need admin); otherwise the entry is left pending and `Forbidden` is returned.

Related server types — [`AdminCore`](../fleet/API.md#admincore), [`AdminLevel`](../fleet/API.md#adminlevel), [`AdminPrincipal`](#adminprincipal).

Workspace types → [crates/harness-agent/API.md#BackendPreset](../../../harness-agent/API.md#backendpreset), [crates/harness-agent/API.md#ModelInfo](../../../harness-agent/API.md#acptypes), [crates/harness-core/API.md#TlsClientOptions](../../../harness-core/API.md#tlsclientoptions).

### admin::api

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
    pub guacd_addr: Option<SocketAddr>,
    pub admin_token: Option<String>,
    pub extra_hosts: Vec<String>,
    pub tls: Option<TlsServerOptions>,
    pub insecure_non_loopback: bool,
    pub step_up_window: Option<Duration>,
    pub agent_cfg: AdminAgentConfig,
    pub shell_recording: ShellRecording,
    pub shell_record_input: bool,
    pub rate_limit_rpm: Option<u32>,
}
```

Related server types — [`AdminAgent`](#adminagent), [`AdminAgentConfig`](#adminagentconfig), [`AdminCore`](../fleet/API.md#admincore), [`ShellRecording`](#shellrecording).

Workspace types → [crates/harness-core/API.md#TlsServerOptions](../../../harness-core/API.md#tlsserveroptions).

### admin::auth module

[Source](../../src/admin/auth.rs)

```rust
pub const SESSION_COOKIE_NAME: &str;
pub const STEP_UP_WINDOW: Duration;
pub const SSO_TOKEN_ID_PREFIX: &str;
pub const CLI_ADMIN_TOKEN_ID: &str;
pub fn extract_session_cookie(req: &HttpRequest) -> Option<&str>;
pub fn extract_bearer_token(req: &HttpRequest) -> Option<&str>;
```

- `STEP_UP_WINDOW` — Sensitive actions require a (re-)authentication of the cookie session within this window.

#### AdminPrincipal

Who is behind an authenticated admin request / session.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminPrincipal {
    pub level: AdminLevel,
    pub token_id: String,
    pub token_name: String,
}
```

#### AdminIdentity

An authenticated admin request: transport kind plus the caller's principal.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminIdentity {
    pub kind: AuthKind,
    pub principal: AdminPrincipal,
}
```

#### AuthKind

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthKind {
    Bearer,
    Cookie { sid: String, csrf_token: String },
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

#### LoginError

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginError {
    RateLimited,
    InvalidToken,
}
```

#### ReauthError

Result of `AdminAuth::reauthenticate`.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReauthError {
    RateLimited,
    InvalidToken,
    TotpRequired,
    InvalidTotp,
    NotASession,
    SessionGone,
}
```

#### AdminAuth

```rust
pub struct AdminAuth { /* opaque */ }
```

```rust
impl AdminAuth {
    pub fn new( bound_addr: SocketAddr, configured_listen: &str, provided_token: Option<&str>, extra_hosts: &[String], ) -> anyhow::Result<(Self, Option<String>)>;
    pub fn with_step_up_window(self, window: Duration) -> Self;
    pub fn set_step_up_window(&self, window: Option<Duration>);
    pub fn with_remember_allowed(mut self, allowed: bool) -> Self;
    pub fn with_rate_limit(mut self, max_failures: u32, window: Duration) -> Self;
    pub fn remember_step_up(&self, identity: &AdminIdentity) -> bool;
    pub fn refresh_reauth(&self, identity: &AdminIdentity);
    pub fn with_tokens(mut self, tokens: Arc<TokenStore>) -> Self;
    pub fn with_totp(mut self, totp: Arc<TotpStore>) -> Self;
    pub fn totp(&self) -> &Arc<TotpStore>;
    pub fn is_totp_rate_limited(&self, ip: IpAddr) -> bool;
    pub fn note_totp_failure(&self, ip: IpAddr);
    pub fn clear_totp_failures(&self, ip: IpAddr);
    pub fn session_is_sso(&self, req: &HttpRequest) -> bool;
    pub fn check_host(&self, host_header: Option<&str>) -> bool;
    pub fn check_origin( &self, origin_header: Option<&str>, expected_scheme: &str, host: &str, ) -> bool;
    pub fn login( &self, peer: SocketAddr, candidate_token: &str, ) -> Result<(String, String, AdminPrincipal), LoginError>;
    pub fn sso_login( &self, principal: AdminPrincipal, groups: Vec<String>, ) -> anyhow::Result<String>;
    pub fn subjects(&self, identity: &AdminIdentity) -> Vec<String>;
    pub fn reauthenticate( &self, identity: &AdminIdentity, peer: SocketAddr, candidate_token: &str, totp_code: Option<&str>, recovery_code: Option<&str>, ) -> Result<(), ReauthError>;
    pub fn step_up_remaining(&self, identity: &AdminIdentity) -> u64;
    pub fn is_step_up_fresh(&self, identity: &AdminIdentity) -> bool;
    pub fn logout(&self, sid: &str);
    pub fn session_status( &self, req: &HttpRequest, peer: SocketAddr, ) -> (Option<AdminPrincipal>, Option<String>);
    pub fn authenticate_request( &self, req: &HttpRequest, expected_scheme: &str, peer: SocketAddr, ) -> Result<AdminIdentity, AuthFailure>;
    pub fn identity_still_valid(&self, identity: &AdminIdentity) -> bool;
    pub fn identity_still_valid_without_touch(&self, identity: &AdminIdentity) -> bool;
    pub fn session_principal(&self, sid: &str) -> Option<AdminPrincipal>;
    pub fn is_token_id_active(&self, token_id: &str) -> bool;
}
```

- `new` — Creates `AdminAuth` with a SHA-256 hashed admin token and strict `Host` allowlist.  When `provided_token` is `None`, generates a 24-byte random hex token and returns it once.
- `remember_step_up` — Keeps step-up valid for the rest of this cookie session; `false` if not allowed or when TOTP 2FA is enrolled for this subject. Call only right after a successful `Self::reauthenticate`.
- `session_is_sso` — Returns `true` when `req` is backed by an active SSO cookie session (`sso_groups.is_some()`).
- `login` — Checks login attempt rate limit and verifies the presented admin token.  On success, resets the per-IP failure counter and returns `(session_id, csrf_token)`.
- `sso_login` — Opens a session for an identity-provider-verified user; returns the session id.
- `reauthenticate` — Step-up re-authentication (F5): - Token cookie sessions (`sso_groups.is_none()`): verify `candidate_token` matches the session's principal; when TOTP is enrolled for this subject, also require a valid `totp_code` or single-use `recovery_code`. - SSO cookie sessions (`sso_groups.is_some()`): when TOTP is enrolled, verify a valid `totp_code` or `recovery_code` without requiring a fleet token. - Rate limiting wraps both token and TOTP/recovery failures. - On …
- `session_status` — Returns the principal and CSRF token (cookie sessions only) for `/api/session` without issuing 401.
- `authenticate_request` — Authenticates an `/api/*` request via `Authorization: Bearer` or `Cookie: mh_admin=...`.  Cookie-authenticated mutating requests (`POST`, `PUT`, `PATCH`, `DELETE`) MUST also supply a matching `Origin` header and valid `X-MH-CSRF` header.
- `identity_still_valid_without_touch` — Like `Self::identity_still_valid` but does *not* refresh the cookie session's idle timer (G12): SSE keepalive pings must not keep an otherwise idle session alive forever. Cookie sessions expire on their idle TTL even while an SSE stream is open.
- `session_principal` — Returns the active principal for cookie session `sid`, refreshing `last_seen`.
- `is_token_id_active` — Returns `true` if `token_id` is the CLI `--admin-token` or an active managed admin token.

Related server types — [`AdminLevel`](../fleet/API.md#adminlevel), [`HttpRequest`](#httprequest), [`TokenStore`](../fleet/API.md#tokenstore), [`TotpStore`](#totpstore).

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
    pub fn headers_all(&self, name: &str) -> Vec<&str>;
}
```

- `headers_all` — Returns all header values matching `name` (case-insensitive).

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
    pub fn html(status: u16, body: impl Into<String>) -> Self;
    pub fn json<T: Serialize>(status: u16, value: &T) -> Self;
    pub fn error_json(status: u16, message: &str) -> Self;
    pub async fn write_to<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> io::Result<()>;
}
```

### admin::oidc

[Source](../../src/admin/oidc.rs)

```rust
pub fn pkce_challenge(verifier: &str) -> String;
pub fn validate_claims( cfg: &OidcConfig, id_token: &str, nonce: &str, now: u64, ) -> Result<OidcUser, String>;
pub async fn discover(cfg: &OidcConfig) -> Result<Discovery, String>;
pub async fn exchange_code( cfg: &OidcConfig, token_endpoint: &str, code: &str, verifier: &str, ) -> Result<String, String>;
```

- `exchange_code` — Exchanges the authorization code and returns the raw id_token.

#### OidcConfig

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OidcConfig {
    pub issuer: String,
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    pub redirect_uri: String,
    #[serde(default = "default_scopes")]
    pub scopes: Vec<String>,
    #[serde(default = "default_group_claim")]
    pub group_claim: String,
    #[serde(default)]
    pub group_role_map: HashMap<String, AdminLevel>,
    #[serde(default)]
    pub ca_cert: Option<PathBuf>,
}
```

```rust
impl OidcConfig {
    pub fn load(path: Option<&std::path::Path>) -> anyhow::Result<Option<Self>>;
    pub fn validate(&self) -> Result<(), String>;
}
```

#### Flow

```rust
#[derive(Debug, Clone)]
pub struct Flow {
    pub verifier: String,
    pub nonce: String,
}
```

#### FlowStore

Outstanding login attempts keyed by `state`.

```rust
#[derive(Default)]
pub struct FlowStore { /* opaque */ }
```

```rust
impl FlowStore {
    pub fn begin( &self, cfg: &OidcConfig, authorization_endpoint: &str, now: u64, ) -> anyhow::Result<(String, String)>;
    pub fn take(&self, state: &str, cookie_state: &str, now: u64) -> Option<Flow>;
}
```

- `begin` — Returns `(state, authorization URL)`.

#### OidcUser

The validated identity from an id_token.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcUser {
    pub sub: String,
    pub upn: String,
    pub groups: Vec<String>,
    pub level: AdminLevel,
}
```

#### Discovery

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct Discovery {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
}
```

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
    pub fn note_user(&self, sub: &str, upn: &str);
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

### admin::rdp

[Source](../../src/admin/rdp.rs)

```rust
pub const RDP_PORT: u16 = 3389;
pub fn parse_guacd_addr(raw: &str) -> anyhow::Result<SocketAddr>;
pub fn encode_instruction<S: AsRef<str>>(elements: &[S]) -> String;
pub fn parse_instruction(buf: &[u8]) -> Result<Option<(Vec<String>, usize)>, &'static str>;
pub async fn accept_one_from( listener: TcpListener, allowed: IpAddr, timeout: Duration, ) -> std::io::Result<TcpStream>;
pub async fn splice_tunnel(mut tunnel: TunnelHandle, stream: TcpStream) -> String;
pub async fn run_rdp_session<S>( ws: &mut WebSocketStream<S>, tunnel: TunnelHandle, guacd_addr: SocketAddr, still_valid: impl Fn() -> bool, ) -> String where S: AsyncRead + AsyncWrite + Unpin,;
```

- `parse_guacd_addr` — `guacd` must be local: its protocol is plaintext and carries the RDP password, and the one-shot splice listener is only bound on loopback.
- `run_rdp_session` — Runs one RDP session over `ws`. Returns why it ended.

#### RdpConnect

First WebSocket message from the browser. Deliberately not `Debug` or `Serialize`.

```rust
#[derive(Deserialize)]
pub struct RdpConnect { /* opaque */ }
```

Related server types — [`TunnelHandle`](../fleet/API.md#tunnelhandle).

### admin::recording

[Source](../../src/admin/recording.rs)

→ [crates/harness-core/API.md#cast](../../../harness-core/API.md#cast)

```rust
pub const MAX_RECORDING_BYTES: u64;
pub const MAX_RECORDINGS_COUNT: usize = 500;
pub const MAX_RECORDINGS_TOTAL_BYTES: u64;
pub const RECORDING_CHANNEL_BOUND: usize = 256;
pub const RECORDING_FLUSH_INTERVAL: Duration;
pub const MAX_RECORDING_ID_LEN: usize = 128;
pub fn default_recordings_dir_for(token_store: &Path) -> PathBuf;
pub fn is_safe_recording_id(id: &str) -> bool;
```

- `default_recordings_dir_for` — Returns `<dir of tokens.json>/recordings`.

#### ShellRecording

Server-side policy controlling remote shell session recording.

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

Persistent store managing `.cast` recording files, retention limits, and `index.jsonl`.

```rust
pub struct RecordingStore { /* opaque */ }
```

```rust
impl RecordingStore {
    pub fn open(dir: Option<PathBuf>, record_input: bool) -> Arc<Self>;
    pub fn record_input_enabled(&self) -> bool;
    pub fn start_recording( self: &Arc<Self>, shell_id: &str, worker: &str, actor: &str, width: u16, height: u16, ) -> anyhow::Result<RecordingHandle>;
    pub fn list(&self, worker: Option<&str>, limit: usize) -> Vec<RecordingRecord>;
    pub fn read_cast(&self, id: &str) -> Option<Vec<u8>>;
    pub fn get(&self, id: &str) -> Option<RecordingRecord>;
}
```

- `get` — Returns a metadata record by ID if present.

#### RecordingHandle

Non-blocking handle used by the WebSocket shell loop to feed events to the writer task.

```rust
pub struct RecordingHandle { /* opaque */ }
```

```rust
impl RecordingHandle {
    pub fn id(&self) -> &str;
    pub fn dropped_events(&self) -> u64;
    pub fn record_output(&self, data: &[u8]);
    pub fn record_input(&self, data: &[u8]);
    pub fn record_resize(&self, cols: u16, rows: u16);
    pub async fn finish(mut self) -> Option<RecordingRecord>;
}
```

- `finish` — Signals completion, waits for the writer task to flush and append the index record, and returns the finished `RecordingRecord`.

### admin::shell

[Source](../../src/admin/shell.rs)

```rust
pub const DEFAULT_TICKET_TTL: Duration;
pub const MAX_OUTSTANDING_TICKETS: usize = 64;
pub const TICKET_SECRET_BYTES: usize = 32;
pub const DEFAULT_SHELL_COLS: u16 = 80;
pub const DEFAULT_SHELL_ROWS: u16 = 24;
pub const MAX_SHELL_DIM: u16 = 1000;
pub const MAX_WS_FRAME_BYTES: usize;
pub fn clamp_shell_dim(val: u16) -> u16;
pub fn clamp_shell_dim_u64(val: u64) -> u16;
pub fn is_valid_shell_id(id: &str) -> bool;
pub fn validate_ws_upgrade_headers(req: &HttpRequest) -> Result<String, &'static str>;
pub fn compute_websocket_accept(key: &str) -> String;
```

- `validate_ws_upgrade_headers` — Validates RFC 6455 WebSocket upgrade request headers and returns the trimmed `Sec-WebSocket-Key`.

#### ShellTicketMode

Operation requested by a single-use WebSocket shell ticket.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellTicketMode {
    Open,
    Reattach(String),
    Shadow(String),
}
```

#### TicketGrant

Authorization grant returned when redeeming a single-use WebSocket shell ticket.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketGrant {
    pub worker_id: String,
    pub principal_token_id: String,
    pub principal_token_name: String,
    pub principal_level: AdminLevel,
    pub session_sid: Option<String>,
    pub peer_ip: IpAddr,
    pub cols: u16,
    pub rows: u16,
    pub record: bool,
    pub mode: ShellTicketMode,
}
```

#### TicketIssueError

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TicketIssueError {
    CapacityReached,
    RandomFailed(String),
}
```

#### ShellTicketStore

In-memory store of short-lived, single-use WebSocket shell tickets.

```rust
pub struct ShellTicketStore { /* opaque */ }
```

```rust
impl Default for ShellTicketStore {
    fn default() -> Self;
}
```

```rust
impl ShellTicketStore {
    pub fn new() -> Self;
    pub fn with_ttl(ttl: Duration) -> Self;
    pub fn with_limits(ttl: Duration, max_outstanding: usize) -> Self;
    pub fn ttl_secs(&self) -> u64;
    pub fn issue( &self, worker_id: &str, principal: &AdminPrincipal, session_sid: Option<String>, peer_ip: IpAddr, cols: u16, rows: u16, record: bool, mode: ShellTicketMode, ) -> Result<String, TicketIssueError>;
    pub fn redeem(&self, ticket: &str, worker_id: &str) -> Option<TicketGrant>;
}
```

- `issue` — Issues a single-use ticket bound to `worker_id` and the caller's principal/session.  Evicts expired entries first; returns `TicketIssueError::CapacityReached` if still full.

Related server types — [`AdminLevel`](../fleet/API.md#adminlevel), [`AdminPrincipal`](#adminprincipal), [`HttpRequest`](#httprequest).

### admin::tools

[Source](../../src/admin/tools.rs)

```rust
pub const ADMIN_BRIDGE_SECRET_ENV: &str;
pub const ADMIN_MCP_PROFILE_ENV: &str;
pub const ADMIN_MCP_SERVER_NAME: &str;
pub const ADMIN_TOOL_NAMES: &[&str];
pub const ASK_HUMAN_TOOL_NAME: &str;
pub const TELEGRAM_TOOL_NAME: &str;
pub const ADMIN_MCP_TELEGRAM_ENV: &str;
pub const AGENT_MAX_TOKEN_TTL_SECS: u64;
pub fn admin_tool_schemas() -> Vec<Value>;
pub fn admin_tool_schemas_with_opts(opts: AdminMcpOptions) -> Vec<Value>;
pub fn telegram_tool_schema() -> Value;
pub fn is_admin_mcp_tool( title: &str, raw_input: &Value, meta: Option<&Value>, ) -> Option<&'static str>;
pub fn is_admin_tool_read_only(name: &str, arguments: &Value) -> bool;
pub async fn run_admin_mcp_stdio(connect_addr: &str) -> anyhow::Result<()>;
pub async fn run_admin_mcp_stdio_with_opts( connect_addr: &str, opts: AdminMcpOptions, ) -> anyhow::Result<()>;
```

- `admin_tool_schemas` — Returns the JSON schemas for the web-only Server Main Agent MCP tools.  Intentionally excludes any server shell or server filesystem read/write tools.
- `admin_tool_schemas_with_opts` — Returns the JSON schemas for the Server Main Agent MCP tools according to `opts`.
- `is_admin_tool_read_only` — Returns `true` iff invoking `name` with `arguments` is strictly read-only.
- `run_admin_mcp_stdio` — Runs the authenticated admin MCP stdio proxy (`mini_harness admin-mcp --connect <addr>`).  Fails fast if `MINI_HARNESS_ADMIN_BRIDGE_SECRET` is missing or empty.

#### AdminMcpOptions

Options controlling which tools and actions are exposed by `admin-mcp`.

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdminMcpOptions {
    pub telegram_safe: bool,
    pub with_ask_human: bool,
}
```

### admin::totp

[Source](../../src/admin/totp.rs)

```rust
pub const TOTP_PERIOD_SECS: u64 = 30;
pub const TOTP_SECRET_BYTES: usize = 20;
pub const PENDING_TTL_SECS: u64;
pub const RECOVERY_CODE_COUNT: usize = 8;
pub const RECOVERY_CODE_LEN: usize = 12;
pub fn base32_encode(data: &[u8]) -> String;
pub fn base32_decode(input: &str) -> Result<Vec<u8>, String>;
pub fn totp_at_step(secret: &[u8], step: u64) -> String;
pub fn totp_at_time(secret: &[u8], now_unix: u64) -> String;
pub fn verify_totp_window(secret: &[u8], candidate: &str, now_unix: u64) -> Option<u64>;
pub fn build_otpauth_uri(issuer: &str, account: &str, secret_b32: &str) -> String;
```

- `PENDING_TTL_SECS` — Pending enrollment lifetime before confirmation (10 minutes).
- `verify_totp_window` — Evaluates offsets `[-1, 0, +1]` around `now_unix / 30` in constant time (no early return) and returns the matching step if any candidate matched.

#### TotpRecord

Persistent TOTP enrollment record stored per subject (`token_id`) in `totp.json`.

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TotpRecord {
    pub secret_b32: String,
    pub created_at: u64,
    #[serde(default)]
    pub last_used_step: Option<u64>,
    #[serde(default)]
    pub recovery_hashes: Vec<String>,
}
```

#### TotpStatus

Public status summary for `GET /api/totp/status`.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TotpStatus {
    pub enrolled: bool,
    pub created_at: Option<u64>,
    pub recovery_remaining: usize,
}
```

#### TotpEnrollChallenge

Returned by `POST /api/totp/enroll` for QR / authenticator setup.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TotpEnrollChallenge {
    pub secret_b32: String,
    pub otpauth_uri: String,
}
```

#### TotpError

Errors produced by TOTP enrollment/confirmation/disable operations.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TotpError {
    AlreadyEnrolled,
    NotEnrolled,
    NoPendingEnrollment,
    InvalidCode,
    MissingCode,
    Internal(String),
}
```

```rust
impl std::fmt::Display for TotpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
```

#### TotpStore

Persistent TOTP enrollment store (`<data>/totp.json`) + in-memory pending challenges.

```rust
pub struct TotpStore { /* opaque */ }
```

```rust
impl TotpStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self>;
    pub fn is_enrolled(&self, subject: &str) -> bool;
    pub fn status(&self, subject: &str) -> TotpStatus;
    pub fn start_enroll( &self, subject: &str, account_label: &str, now_unix: u64, ) -> Result<TotpEnrollChallenge, TotpError>;
    pub fn confirm_enroll( &self, subject: &str, code: &str, now_unix: u64, ) -> Result<Vec<String>, TotpError>;
    pub fn verify_code(&self, subject: &str, code: &str, now_unix: u64) -> bool;
    pub fn verify_recovery_code(&self, subject: &str, recovery_code: &str) -> bool;
    pub fn verify_code_or_recovery( &self, subject: &str, totp_code: Option<&str>, recovery_code: Option<&str>, now_unix: u64, ) -> bool;
    pub fn disable( &self, subject: &str, totp_code: Option<&str>, recovery_code: Option<&str>, now_unix: u64, ) -> Result<(), TotpError>;
    pub fn admin_reset(&self, subject: &str) -> anyhow::Result<bool>;
}
```

- `open` — Opens `<data>/totp.json` (or memory-only when `path` is `None`).
- `confirm_enroll` — Confirms a pending TOTP enrollment, persists `TotpRecord` to `totp.json`, and returns the 8 plaintext single-use recovery codes once.
- `admin_reset` — Administrative reset: removes `subject` from `totp.json` and pending enrollments. Returns `true` if an enrolled record existed and was removed.

### admin::vnc

[Source](../../src/admin/vnc.rs)

```rust
pub const TUNNEL_TICKET_TTL: Duration;
pub async fn relay_binary_ws<S>( ws: &mut WebSocketStream<S>, tunnel: &mut TunnelHandle, mut recorder: Option<TunnelRecorder>, still_valid: impl Fn() -> bool, ) -> String where S: AsyncRead + AsyncWrite + Unpin,;
```

- `relay_binary_ws` — Relays binary WebSocket frames <-> tunnel data until either side ends. Returns the reason.

#### TicketTarget

```rust
pub enum TicketTarget {
    Attach(Box<TunnelHandle>),
    Vnc { record: bool, },
    Rdp,
}
```

#### TunnelGrant

```rust
pub struct TunnelGrant {
    pub principal: AdminPrincipal,
    pub session_sid: Option<String>,
    pub peer_ip: IpAddr,
    pub worker_id: String,
    pub port: u16,
    pub origin: String,
    pub target: TicketTarget,
}
```

#### TunnelTicketStore

Short-lived, single-use tickets bound to (user, worker, port, Origin).

```rust
pub struct TunnelTicketStore { /* opaque */ }
```

```rust
impl TunnelTicketStore {
    pub fn new() -> Self;
    pub fn with_ttl(ttl: Duration) -> Self;
    pub fn ttl(&self) -> Duration;
    pub fn expire(&self);
    pub fn issue(&self, grant: TunnelGrant) -> Result<String, TicketIssueError>;
    pub fn redeem(&self, ticket: &str, origin: &str) -> Option<TunnelGrant>;
}
```

```rust
impl Default for TunnelTicketStore {
    fn default() -> Self;
}
```

#### TunnelRecorder

Optional raw RFB recording: records of `[direction u8][millis u64][len u32][bytes]` (big endian). Only the screen stream (direction 0) is stored, never viewer input.

```rust
pub struct TunnelRecorder { /* opaque */ }
```

```rust
impl TunnelRecorder {
    pub fn start(dir: &Path, tunnel_id: &str) -> std::io::Result<Self>;
}
```

Related server types — [`AdminPrincipal`](#adminprincipal), [`TicketIssueError`](#ticketissueerror), [`TunnelHandle`](../fleet/API.md#tunnelhandle).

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

