<!-- synced_at: 18a5c08 -->
# harness-core API

The public Rust surface follows the module tree in [src/lib.rs](src/lib.rs). Types show public fields and variant payloads. Method signatures appear under their owning types. The crate declares no feature flags or workspace-crate dependencies. Platform gates are called out where they affect the contract. HTTP server endpoints are owned by consuming crates. Core supplies the HTTP client, Fleet payloads and local tool APIs.

- [cast](#cast)
- [console](#console)
- [error](#error)
- [fleet](#fleet)
- [httpc](#httpc)
- [inbox](#inbox)
- [inventory_detail](#inventory_detail)
- [kvkk](#kvkk)
- [lease](#lease)
- [mcp_ident](#mcp_ident)
- [net_policy](#net_policy)
- [paths](#paths)
- [permission](#permission)
- [policy](#policy)
- [private_file](#private_file)
- [proxy_proto](#proxy_proto)
- [rpc](#rpc)
- [sync](#sync)
- [tls](#tls)
- [tools](#tools)
- [update](#update)

## cast

Version 2 and positive width/height are required. Resize parsing accepts positive `COLSxROWS`. The reader requires `BufRead`, validates the header at construction and yields `anyhow::Result<CastEvent>` through `Iterator`. It skips blank lines and unknown event codes, reports malformed/oversized input or I/O errors, and stops after the first error. Defaults are 64 MiB total and 1 MiB per line. The writer requires `Write`, writes and flushes the header at construction even when it exceeds the cap, and skips empty events. It reserves room for the truncation marker and discards subsequent events after truncating. Post-construction writes and flushes are best effort. The UTF-8 decoder retains unfinished sequences across chunks and replaces invalid bytes on conversion.

[Source](src/cast.rs)

Public constants

```rust
pub const CAST_VERSION: u8 = 2;
pub const DEFAULT_MAX_CAST_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_MAX_LINE_BYTES: usize = 1024 * 1024;
pub const TRUNCATED_MARKER: &str = "\r\n[recording truncated]\r\n";
```

Free functions

```rust
pub fn parse_resize(data: &str) -> Option<(u16, u16)>;
pub fn format_event_line(time: f64, kind: CastEventKind, data: &str) -> Option<String>;
pub fn round_elapsed(d: Duration) -> f64;
```

### CastHeader

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
pub struct CastHeader {
    pub version: u8,
    pub width: u16,
    pub height: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}
```

Public methods

```rust
pub fn new(width: u16, height: u16) -> Self;
pub fn validate(&self) -> anyhow::Result<()>;
```

### CastEventKind

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`.

```rust
pub enum CastEventKind {
    Output,
    Input,
    Marker,
    Resize,
}
```

Public methods

```rust
pub fn code(self) -> &'static str;
pub fn from_code(code: &str) -> Option<Self>;
```

### CastEvent

Implements `Debug`, `Clone`, `PartialEq`.

```rust
pub struct CastEvent {
    pub time: f64,
    pub kind: CastEventKind,
    pub data: String,
}
```

### Utf8ChunkDecoder

Implements `Default`.

```rust
pub struct Utf8ChunkDecoder { /* private fields */ }
```

Public methods

```rust
pub fn new() -> Self;
pub fn push(&mut self, chunk: &[u8]) -> String;
pub fn finish(&mut self) -> String;
```

### CastLimits

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `Default`.

```rust
pub struct CastLimits {
    pub max_bytes: u64,
    pub max_line_bytes: usize,
}
```

### CastReader

Streaming `.cast` reader that never buffers more than one capped line.
Implements `Iterator<Item = anyhow::Result<CastEvent>>` where `R: BufRead`.

```rust
pub struct CastReader<R> { /* private fields */ }
```

Public methods

```rust
pub fn new(inner: R, limits: CastLimits) -> anyhow::Result<Self>;
pub fn header(&self) -> &CastHeader;
pub fn next_event(&mut self) -> anyhow::Result<Option<CastEvent>>;
```

### CastWriter

```rust
pub struct CastWriter<W: Write> { /* private fields */ }
```

Public methods

```rust
pub fn new(mut inner: W, header: &CastHeader, max_bytes: u64) -> anyhow::Result<Self>;
pub fn write_event(&mut self, time: f64, kind: CastEventKind, data: &str);
pub fn flush(&mut self);
pub fn bytes_written(&self) -> u64;
pub fn truncated(&self) -> bool;
pub fn get_ref(&self) -> &W;
```

## console

Process-wide flag, initially false. A frontend can claim diagnostic output so code that consults the flag omits its raw stderr fallback.

[Source](src/console.rs)

Free functions

```rust
pub fn set_owned(owned: bool);
pub fn owned() -> bool;
```

## error

Boundary sanitization redacts secrets, strips ANSI escapes and control characters (preserving tabs and newlines), removes URL queries, truncates on a UTF-8 boundary and escapes ASCII-case-insensitive closing data tags. The byte cap is applied before escaping. Unknown error text classifies as `Permanent`. Recovery stops on security refusal, user cancellation, permanent/tool errors, an open breaker or exhausted attempts. It can recycle broken sessions, compact on context overflow, and retry transient errors or quota errors with an explicit delay of at most 30 seconds within the attempt budget.

[Source](src/error.rs)

Free functions

```rust
pub fn escape_data_close(text: &str) -> String;
pub fn sanitize_for_boundary(raw: &str, max_bytes: usize) -> SanitizedText;
pub fn classify_error_text(msg: &str) -> ErrorClass;
pub fn decide_recovery(
    class: &ErrorClass,
    attempts_used: u8,
    recycles_used: u8,
    max_attempts: u8,
    max_recycles: u8,
    breaker_open: bool,
) -> RecoveryDecision;
```

### ErrorClass

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`.

```rust
pub enum ErrorClass {
    Transient,
    SessionBroken,
    ContextOverflow,
    ToolError,
    QuotaRateLimit { retry_after_secs: Option<u64> },
    SecurityRefusal,
    UserCancelled,
    Permanent,
}
```

### SanitizedText

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `fmt::Display`.

```rust
#[serde(transparent)]
pub struct SanitizedText { /* private fields */ }
```

Public methods

```rust
pub fn as_str(&self) -> &str;
pub fn into_string(self) -> String;
```

### FetchFailure

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`.

```rust
pub enum FetchFailure {
    Unauthorized,
    RateLimited { retry_after_secs: Option<u64> },
    Timeout,
    Network,
    Http(u16),
    Parse,
}
```

Public methods

```rust
pub fn code(&self) -> String;
```

### SkipReason

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`.

```rust
pub enum SkipReason {
    Test,
    NoCredentials,
    Disabled,
}
```

### FetchOutcome

Implements `Debug`, `Clone`, `PartialEq`, `Eq`.

```rust
pub enum FetchOutcome<T> {
    Fresh(T),
    Stale {
        value: T,
        age_secs: u64,
        why: FetchFailure,
    },
    Unavailable(FetchFailure),
    Skipped(SkipReason),
}
```

### RecoveryDecision

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`.

```rust
pub enum RecoveryDecision {
    Retry { backoff_ms: u64 },
    Recycle,
    Compact,
    Stop,
}
```

## fleet

Public modules [proto](#fleetproto), [identity](#fleetidentity), [health](#fleethealth), [hints](#fleethints), [redact](#fleetredact). [Fleet internals](src/fleet/ARCH.md)

## fleet::proto

The first line is a JSON object keyed by `type`. Worker authentication exchanges challenge and response lines before successful `Welcome`. Pair mode requires TLS and proof of possession before the approval wait. The pairing generator uses the system CSPRNG, and normalization returns `None` for invalid input. Match codes and keys at the authenticated boundary. Keep tickets, pair codes and credentials private. Worker IDs are 1–64 ASCII letters, digits or `._-`, with `all` reserved and the `tag:` prefix disallowed. Session IDs are 1–128 ASCII bytes using letters, digits or `._:-`, cannot start with `.` and cannot contain `..`. Optional capability flags default to false for older peers. Task options for resume, subdir, scope, pushed skills and relays require the corresponding peer capability. The worker applies local permission and workspace ceilings. The server validates active task and connection bindings for knowledge requests and derives project and Telegram routing from server-held state.

The following RPC names are used by the worker/server adapters. The typed result is listed where core defines one. See [worker dispatch](../worker/src/fleet/worker.rs), [server connection processing](../server/src/fleet/server/connection.rs) and [controller dispatch](../server/src/fleet/server/ctl.rs).

| Direction | Methods and core payloads |
|---|---|
| Server → worker | `harness/tool_call` → [ToolCallParams](#toolcallparams), `harness/tool_preflight_v1`, `harness/tool_call_v1` → [ScopedToolCallParams](#scopedtoolcallparams), `fleet/run_task` → [RunTaskParams](#runtaskparams), `fleet/cancel` → [CancelTaskParams](#canceltaskparams), `fleet/steer` → [SteerTaskParams](#steertaskparams). `fleet/run_task`, `fleet/steer` and `sessions/list`, `sessions/history` require the worker's `acp` feature. |
| Server → worker | `fleet/exec_stream` → [ExecStreamParams](#execstreamparams), `fleet/exec_cancel` → [ExecCancelParams](#execcancelparams). Worker emits `fleet/exec_out` notifications. |
| Server → worker | `files/list`, `files/stat`, `files/read`, `files/write` → [FileListParams](#filelistparams), [FileStatParams](#filestatparams), [FileReadParams](#filereadparams), [FileWriteParams](#filewriteparams). Chunked writes use stable upload IDs and are opt-in via `--allow-remote-upload`. |
| Server → worker | `shell/open`, `shell/attach`, `shell/close` are requests. `shell/input`, `shell/resize`, `shell/ack`, `shell/detach` are notifications. See [ShellOpenParams](#shellopenparams), [ShellAttachParams](#shellattachparams), [ShellCloseParams](#shellcloseparams), [ShellInputParams](#shellinputparams), [ShellResizeParams](#shellresizeparams), [ShellAckParams](#shellackparams), [ShellDetachParams](#shelldetachparams). The worker sends `shell/output`. PTY support requires Unix and `shell-pty`. |
| Server → worker | `worker/logs` → [WorkerLogsParams](#workerlogsparams) and [LogLine](#logline), `worker/processes` → [WorkerProcess](#workerprocess), `worker/kill` → [WorkerKillParams](#workerkillparams). |
| Server → worker | `worker/control` → [ControlParams](#controlparams), `worker/configure` → [WorkerConfigureParams](#workerconfigureparams) / [WorkerConfigureResult](#workerconfigureresult), `scope/grant` → [ScopeGrantRpcParams](#scopegrantrpcparams), `worker/probe_subdir` → [ProbeSubdirParams](#probesubdirparams) / [ProbeSubdirResult](#probesubdirresult). |
| Server → worker | `worker/lease_grant` → [TaskLease](#tasklease), `worker/policy_update` (signed path) uses [PolicyEnvelope](#policyenvelope), `worker/inventory_collect` uses [DetailedInventory](#detailedinventory), `ping` includes [WorkerHealth](#workerhealth) in its reply. |
| Worker → server | `fleet/permission_request` → [PermissionRequestParams](#permissionrequestparams), `fleet/tg_send` → [TgSendParams](#tgsendparams) / [TgSendResult](#tgsendresult), `fleet/knowledge_call` → [KnowledgeCallParams](#knowledgecallparams) / [KnowledgeCallResult](#knowledgecallresult), `fleet/bug_report` → [BugReportCallParams](#bugreportcallparams) / [BugReportCallResult](#bugreportcallresult). |
| Tunnel peers | `tunnel/open` request to the worker plus `tunnel/data`, `tunnel/credit`, `tunnel/close` notifications. See [TunnelOpenParams](#tunnelopenparams), [TunnelDataParams](#tunneldataparams), [TunnelCreditParams](#tunnelcreditparams), [TunnelCloseParams](#tunnelcloseparams). |

`read_line_capped` strips LF/CRLF, returns `Ok(None)` for clean EOF, and errors on size, UTF-8 or read failure. Base64 decoding accepts an optional trailing padding and refuses whitespace/invalid alphabet. Tunnel chunks must decode to between 1 byte and 16 KiB inclusive. `random_hex_secure` fails if the CSPRNG fails. `random_hex` can fall back to non-cryptographic entropy. Use `constant_time_eq` for equal-length secret comparisons. Selectors are disjunctions of ID, tag and `all` terms and reject empty terms or tags.

[Source](src/fleet/proto.rs)

Related types in this crate include [`GitPolicy`](#gitpolicy), [`NetPolicy`](#netpolicy), [`PermissionMode`](#permissionmode), [`PodmanLimits`](#podmanlimits), [`PodmanPolicy`](#podmanpolicy), [`ProxyProtocolConfig`](#proxyprotocolconfig), [`ScopeGrantSpec`](#scopegrantspec), [`WorkerHealth`](#workerhealth).

Public constants

```rust
pub const FLEET_PROTO_VERSION: u32 = 1;
pub const WORKER_AUTH_ACTIVATE: &str = "activate";
pub const WORKER_AUTH_ED25519: &str = "ed25519";
pub const WORKER_AUTH_ROTATE: &str = "rotate";
pub const WORKER_AUTH_PAIR: &str = "pair";
pub const PAIR_AUTH_TRANSCRIPT_ID: &str = "__pair__";
pub const PAIR_CODE_TTL_SECS: u64 = 600;
pub const PAIR_MAX_PENDING: usize = 5;
pub const PAIR_MAX_PENDING_PER_IP: usize = 2;
pub const PAIR_MAX_ATTEMPTS_PER_MIN: u32 = 5;
pub const PAIR_KEEPALIVE_SECS: u64 = 30;
pub const PAIR_READ_TIMEOUT_SECS: u64 = 90;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_NO_WORKERS: i64 = -32001;
pub const ERR_WORKER_BUSY: i64 = -32003;
pub const ERR_ACP_CAPACITY: i64 = -32004;
pub const ERR_WORKER_DISCONNECTED: i64 = -32005;
pub const ERR_DENIED: i64 = -32006;
pub const ERR_TIMEOUT: i64 = -32008;
pub const ERR_TARGET_EXISTS: i64 = -32009;
pub const ERR_TASK_NOT_FOUND: i64 = -32010;
pub const TG_RELAY_MAX_CHARS: usize = 3500;
pub const TG_SEND: &str = "fleet/tg_send";
pub const KNOWLEDGE_CALL: &str = "fleet/knowledge_call";
pub const BUG_REPORT_CALL: &str = "fleet/bug_report";
pub const PROBE_SUBDIR: &str = "worker/probe_subdir";
pub const METHOD_TOOL_PREFLIGHT_V1: &str = "harness/tool_preflight_v1";
pub const METHOD_TOOL_CALL_V1: &str = "harness/tool_call_v1";
pub const EXEC_CHUNK_BYTES: usize = 16 * 1024;
pub const EXEC_DEFAULT_MAX_BYTES: u64 = 4 * 1024 * 1024;
pub const EXEC_HARD_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub const SHELL_CREDIT_WINDOW: u64 = 256 * 1024;
pub const SHELL_REPLAY_MAX_BYTES: usize = 64 * 1024;
pub const SHELL_INPUT_MAX_BYTES: usize = 64 * 1024;
pub const APPROVAL_DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const APPROVAL_MIN_TIMEOUT_SECS: u64 = 5;
pub const APPROVAL_MAX_TIMEOUT_SECS: u64 = 600;
pub const APPROVAL_MAX_PENDING: usize = 64;
pub const APPROVAL_MAX_PENDING_PER_TASK: usize = 4;
pub const APPROVAL_TITLE_MAX_CHARS: usize = 256;
pub const APPROVAL_SUMMARY_MAX_CHARS: usize = 4000;
pub const SESSIONS_LIST_MAX: usize = 200;
pub const SESSION_HISTORY_MAX_BYTES: usize = 256 * 1024;
pub const SESSION_HISTORY_ENTRY_MAX_CHARS: usize = 4000;
pub const SESSION_HISTORY_FILE_MAX_BYTES: u64 = 32 * 1024 * 1024;
pub const FILE_CHUNK_BYTES: usize = 128 * 1024;
pub const FILE_DOWNLOAD_MAX_BYTES: u64 = 32 * 1024 * 1024;
pub const FILE_UPLOAD_MAX_BYTES: u64 = 32 * 1024 * 1024;
pub const FILE_LIST_MAX_ENTRIES: usize = 2000;
pub const FILE_UPLOADS_MAX_CONCURRENT: usize = 4;
pub const FILE_UPLOAD_IDLE_SECS: u64 = 120;
pub const WORKER_RESTART_EXIT_CODE: i32 = 75;
pub const TUNNEL_CHUNK_BYTES: usize = 16 * 1024;
pub const TUNNEL_CREDIT_WINDOW: u64 = 256 * 1024;
pub const TUNNEL_MAX_PER_WORKER: usize = 64;
pub const TUNNEL_IDLE_SECS: u64 = 15 * 60;
pub const TUNNEL_MAX_LIFETIME_SECS: u64 = 8 * 60 * 60;
pub const CONSENT_TIMEOUT_SECS: u64 = 30;
pub const TUNNEL_OPEN_TIMEOUT_SECS: u64 = 45;
pub const DESKTOP_PORTS: [u16; 2] = [5900, 3389];
pub const TUNNEL_OPEN: &str = "tunnel/open";
pub const TUNNEL_DATA: &str = "tunnel/data";
pub const TUNNEL_CREDIT: &str = "tunnel/credit";
pub const TUNNEL_CLOSE: &str = "tunnel/close";
```

Free functions

```rust
pub fn generate_pair_code() -> anyhow::Result<String>;
pub fn normalize_pair_code(raw: &str) -> Option<String>;
pub fn format_pair_code(canonical: &str) -> String;
pub fn build_auth_transcript(
    worker_id: &str,
    challenge: &str,
    nonce: &str,
    new_pubkey: Option<&str>,
) -> Vec<u8>;
pub fn validate_upload_id(id: &str) -> anyhow::Result<()>;
pub fn digest_hex(digest: &ring::digest::Digest) -> String;
pub fn b64_encode(data: &[u8]) -> String;
pub fn b64_decode(s: &str) -> Option<Vec<u8>>;
pub fn validate_worker_id(id: &str) -> anyhow::Result<()>;
pub fn validate_session_id(id: &str) -> anyhow::Result<()>;
pub fn parse_shell_exit_code(output: &str) -> Option<i32>;
pub async fn read_line_capped<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> anyhow::Result<Option<String>>;
pub fn random_hex(num_bytes: usize) -> String;
pub fn random_hex_secure(num_bytes: usize) -> anyhow::Result<String>;
pub fn backoff_delay(attempt: u32) -> Duration;
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool;
pub fn is_desktop_port(port: u16) -> bool;
pub fn decode_tunnel_chunk(b64: &str) -> Option<Vec<u8>>;
```

### WorkerAuthMode

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`, `Display`, `FromStr<Err = anyhow::Error>`.

```rust
#[serde(rename_all = "snake_case")]
pub enum WorkerAuthMode {
    Activate,
    Ed25519,
    Rotate,
    Pair,
}
```

Public methods

```rust
pub fn as_str(self) -> &'static str;
```

### AuthChallenge

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`, `PartialEq`, `Eq`.

```rust
pub struct AuthChallenge {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub challenge: String,
}
```

### AuthResponse

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`, `PartialEq`, `Eq`.

```rust
pub struct AuthResponse {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub signature: String,
}
```

### PairPending

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`, `PartialEq`, `Eq`.

```rust
pub struct PairPending {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub pair_code: String,
    pub fingerprint: String,
    pub expires_in_secs: u64,
}
```

### PairWait

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`, `PartialEq`, `Eq`.

```rust
pub struct PairWait {
    #[serde(rename = "type")]
    pub msg_type: String,
}
```

### FleetServerConfig

Implements `Debug`, `Clone`, `Default` (heartbeat 15 s, ping timeout 10 s, three missed pings, 4 MiB frame cap, parallelism 128, ACP limit 8 total and 4 per task).

```rust
pub struct FleetServerConfig {
    pub worker_token: Option<String>,
    pub ctl_token: Option<String>,
    pub token_store_path: Option<std::path::PathBuf>,
    pub audit_log_path: Option<std::path::PathBuf>,
    pub max_acp: usize,
    pub max_acp_per_task: usize,
    pub heartbeat: Duration,
    pub ping_timeout: Duration,
    pub max_missed: u32,
    pub max_frame_bytes: usize,
    pub max_parallel: usize,
    pub token_sweep_interval: Duration,
    pub require_worker_approval: bool,
    pub disable_legacy_worker_token: bool,
    pub proxy_protocol: crate::proxy_proto::ProxyProtocolConfig,
}
```

### FleetTicket

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`, `PartialEq`, `Eq`.

```rust
pub struct FleetTicket {
    pub task_id: String,
    pub ticket: String,
}
```

### FirstLine

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct FirstLine {
    #[serde(rename = "type")]
    pub msg_type: String,
}
```

### WorkerCaps

Implements `Debug`, `Clone`, `Default`, `Serialize`, `Deserialize`, `PartialEq`, `Eq`.

```rust
pub struct WorkerCaps {
    pub tools: Vec<String>,
    pub prompt: bool,
    pub max_tasks: usize,
    pub max_inflight: usize,
    #[serde(default)]
    pub control: bool,
    #[serde(default)]
    pub exec_stream: bool,
    #[serde(default)]
    pub shell_pty: bool,
    #[serde(default)]
    pub shell_reattach: bool,
    #[serde(default)]
    pub introspect: bool,
    #[serde(default)]
    pub skills: bool,
    #[serde(default)]
    pub remote_approval: bool,
    #[serde(default)]
    pub sessions: bool,
    #[serde(default)]
    pub files: bool,
    #[serde(default)]
    pub upload: bool,
    #[serde(default)]
    pub ed25519_auth: bool,
    #[serde(default)]
    pub configure: bool,
    #[serde(default)]
    pub subdir: bool,
    #[serde(default)]
    pub scoped_tool_call: bool,
    #[serde(default)]
    pub scope: bool,
    #[serde(default)]
    pub tg_relay: bool,
    #[serde(default)]
    pub knowledge_relay: bool,
    #[serde(default)]
    pub probe_subdir: bool,
    #[serde(default)]
    pub confined: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backends: Vec<String>,
    #[serde(default)]
    pub pre_approved_exec: bool,
    #[serde(default)]
    pub task_steer: bool,
}
```

### WorkerCapabilities

```rust
pub type WorkerCapabilities = WorkerCaps;
```

### WorkerHello

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct WorkerHello {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub proto: u32,
    pub token: Option<String>,
    pub id: String,
    pub nonce: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub hostname: String,
    pub cwd: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub permission: String,
    #[serde(default)]
    pub allow_outside_workspace: bool,
    pub caps: WorkerCaps,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pubkey: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_pubkey: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_name: Option<String>,
}
```

### CtlHello

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct CtlHello {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub proto: u32,
    pub token: Option<String>,
    pub client: String,
}
```

### Welcome

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct Welcome {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proto: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}
```

### WorkerInfo

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct WorkerInfo {
    pub id: String,
    pub nonce: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub hostname: String,
    pub cwd: String,
    pub tags: Vec<String>,
    pub permission: String,
    pub allow_outside_workspace: bool,
    pub caps: WorkerCaps,
    pub peer: String,
}
```

Public methods

```rust
pub fn from_hello(hello: &WorkerHello, peer: impl Into<String>) -> Self;
```

### WorkerView

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct WorkerView {
    pub id: String,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub cwd: String,
    pub tags: Vec<String>,
    pub permission: String,
    pub allow_outside_workspace: bool,
    pub prompt: bool,
    pub peer: String,
    pub connected_secs: u64,
    pub rtt_ms: Option<u64>,
    pub status: String,
    pub active_tasks: usize,
    pub inflight: usize,
    #[serde(default)]
    pub draining: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<WorkerHealth>,
}
```

### ToolCallParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct ToolCallParams {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Optional server-issued per-call exec id used to correlate `fleet/permission_request`
    /// (`exec:<exec_id>`).
    pub exec_id: Option<String>,
    /// Omitted when false.
    #[serde(default)]
    pub pre_approved: bool,
}
```

### ScopedToolCallParams

`METHOD_TOOL_PREFLIGHT_V1` is `harness/tool_preflight_v1`.
`METHOD_TOOL_CALL_V1` is `harness/tool_call_v1`.
Both use `ScopedToolCallParams` and return `{"output": String, "isError": bool}`.

```rust
#[serde(deny_unknown_fields)]
pub struct ScopedToolCallParams {
    pub name: String,
    #[serde(default)]
    pub arguments: serde_json::Value,
    pub exec_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<crate::lease::LeaseRef>,
    /// Omitted when false.
    #[serde(default)]
    pub pre_approved: bool,
}
```

`pre_approved` on either call skips only the worker's own approval request for a shell tool. The server sends it for Main Agent calls in `auto-all` or `full-auto` mode, to workers with `WorkerCaps.pre_approved_exec`.

`name` is the canonical inner tool name. The server supplies `exec_id`, the optional trusted relative project root, and the optional exact lease reference. Preflight checks admission without executing the tool or spending a lease use. Older capability frames decode `scoped_tool_call` as `false`.

### AdvisorPolicy

Implements `Debug`, `Clone`, `Default`, `Serialize`, `Deserialize`, `PartialEq`, `Eq`.

```rust
pub struct AdvisorPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default)]
    pub max_calls: usize,
}
```

Public methods

```rust
pub fn effective_max_calls(&self) -> usize;
```

### RunTaskParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct RunTaskParams {
    pub task_id: String,
    pub ticket: String,
    pub prompt: String,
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
    #[serde(default)]
    pub advisor: Option<AdvisorPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Project directory relative to the worker `--cwd`; requires `WorkerCaps.subdir`.
    pub subdir: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// Initial scope grants for this task; requires `WorkerCaps.scope`.
    pub scope_grants: Vec<crate::tools::ScopeGrantSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Requested permission mode; the worker's local ceiling still applies.
    pub permission: Option<crate::permission::PermissionMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// Skills pushed by the server for this task; requires `WorkerCaps.skills`.
    pub skills: Vec<PushedSkill>,
    #[serde(default)]
    /// Human-authored project network policy; defaults to `Off`.
    pub net_policy: crate::net_policy::NetPolicy,
    #[serde(default)]
    /// Human-authored project rootless Podman policy; defaults to `Off`.
    pub podman_policy: crate::net_policy::PodmanPolicy,
    #[serde(default)]
    /// Human-authored project policy for host `git`/`gh`; defaults to `Off`.
    pub git_policy: crate::net_policy::GitPolicy,
    #[serde(default)]
    /// Human-authored Podman resource/registry limits; clamped by worker/core.
    pub podman_limits: crate::net_policy::PodmanLimits,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Opaque reply handle for [`TG_SEND`]; requires `WorkerCaps.tg_relay`.
    pub origin: Option<OriginRef>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    /// True when the worker should expose the `knowledge` MCP tool backed by [`KNOWLEDGE_CALL`].
    pub knowledge_enabled: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    /// True when the worker should offer the `bug_report` tool backed by [`BUG_REPORT_CALL`].
    pub bug_report_enabled: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    /// Human-authored project escape flag; only effective when the worker also opted in with `--allow-outside-workspace`.
    pub allow_outside_workspace: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    /// The task's filesystem access is limited to its `subdir`; requires `WorkerCaps.confined`.
    pub confined: bool,
}
```

### OriginRef

Opaque capability handle (32 random bytes, unpadded base64url).
Implements `Clone`, `PartialEq`, `Eq`, `Hash`, `Serialize`, `Deserialize`, `TryFrom<String>`, `std::fmt::Debug`, `From<OriginRef> for String`.

```rust
#[serde(try_from = "String", into = "String")]
pub struct OriginRef { /* private fields */ }
```

Public methods

```rust
pub fn generate() -> anyhow::Result<Self>;
pub fn new_validated(s: String) -> Result<Self, String>;
pub fn as_str(&self) -> &str;
```

### TgSendParams

Worker -> server `TG_SEND` request.
Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
pub struct TgSendParams {
    pub req_id: u64,
    pub origin: OriginRef,
    pub text: String,
}
```

### TgSendResult

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
pub struct TgSendResult {
    pub req_id: u64,
    pub outcome: TgSendOutcome,
}
```

### TgSendOutcome

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TgSendOutcome {
    Sent,
    Denied { reason: TgSendError },
}
```

### TgSendError

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(rename_all = "snake_case")]
pub enum TgSendError {
    Expired,
    Forbidden,
    RateLimited { retry_after_secs: u32 },
    TooLarge,
    Unavailable,
}
```

### KnowledgeCallParams

Worker -> server `KNOWLEDGE_CALL` request.
Implements `Clone`, `PartialEq`, `Serialize`, `Deserialize`, `std::fmt::Debug`.

```rust
pub struct KnowledgeCallParams {
    pub req_id: u64,
    pub task_id: String,
    pub ticket: String,
    pub args: serde_json::Value,
}
```

### KnowledgeCallResult

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
pub struct KnowledgeCallResult {
    pub req_id: u64,
    pub outcome: KnowledgeCallOutcome,
}
```

### KnowledgeCallOutcome

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(tag = "status", rename_all = "snake_case")]
pub enum KnowledgeCallOutcome {
    Ok { text: String },
    Err { message: String },
}
```

### BugReportCallParams

Worker -> server `BUG_REPORT_CALL` request: a raw report. The server derives the project from its active task entry; `role` is informational.
Implements `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`, `std::fmt::Debug` (hides `ticket`).

```rust
pub struct BugReportCallParams {
    pub req_id: u64,
    pub task_id: String,
    pub ticket: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}
```

### BugReportCallResult

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
pub struct BugReportCallResult {
    pub req_id: u64,
    pub outcome: BugReportCallOutcome,
}
```

### BugReportCallOutcome

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BugReportCallOutcome {
    Ok { id: String },
    Err { message: String },
}
```

### ProbeSubdirParams

Server -> worker `PROBE_SUBDIR` request.
Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
pub struct ProbeSubdirParams {
    pub req_id: u64,
    pub subdir: String,
    #[serde(default)]
    pub create: bool,
}
```

### ProbeSubdirResult

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
pub struct ProbeSubdirResult {
    pub req_id: u64,
    pub outcome: ProbeOutcome,
}
```

### ProbeOutcome

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProbeOutcome {
    Ok { is_dir: bool },
    NotFound,
    OutsideRoot,
    Error { msg: String },
}
```

### PushedSkill

A skill pushed from the server to a worker. Plain data only; no skill logic lives here.
Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
pub struct PushedSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    pub sha256: String,
    pub body: String,
}
```

### ScopeGrantRpcParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct ScopeGrantRpcParams {
    pub task_id: String,
    pub grant: crate::tools::ScopeGrantSpec,
}
```

### ExecStreamParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct ExecStreamParams {
    pub exec_id: String,
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    /// Total output bytes the worker forwards before it stops sending (rest is counted only).
    pub max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Milliseconds of network permission left for this command; absent means no network.
    /// Peers that do not know the field ignore it and stay offline.
    pub net_until_ms: Option<u64>,
}
```

### ExecCancelParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct ExecCancelParams {
    pub exec_id: String,
}
```

### ShellOpenParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct ShellOpenParams {
    pub shell_id: String,
    pub cols: u16,
    pub rows: u16,
}
```

### ShellAttachParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct ShellAttachParams {
    pub shell_id: String,
    pub cols: u16,
    pub rows: u16,
}
```

### ShellDetachParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct ShellDetachParams {
    pub shell_id: String,
}
```

### ShellCloseParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct ShellCloseParams {
    pub shell_id: String,
}
```

### ShellInputParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct ShellInputParams {
    pub shell_id: String,
    pub b64: String,
}
```

### ShellResizeParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct ShellResizeParams {
    pub shell_id: String,
    pub cols: u16,
    pub rows: u16,
}
```

### ShellAckParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct ShellAckParams {
    pub shell_id: String,
    pub bytes: u64,
}
```

### LogLine

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`, `PartialEq`, `Eq`.

```rust
pub struct LogLine {
    pub ts_ms: u64,
    pub level: String,
    pub msg: String,
}
```

### WorkerProcess

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`, `PartialEq`, `Eq`.

```rust
pub struct WorkerProcess {
    pub kind: String,
    pub id: String,
    pub started_ms: u64,
    #[serde(default)]
    pub pid: Option<i64>,
    pub summary: String,
}
```

### WorkerLogsParams

Implements `Debug`, `Clone`, `Default`, `Serialize`, `Deserialize`.

```rust
pub struct WorkerLogsParams {
    #[serde(default)]
    pub since_ts_ms: Option<u64>,
    #[serde(default)]
    pub limit: Option<usize>,
}
```

### WorkerKillParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct WorkerKillParams {
    pub kind: String,
    pub id: String,
}
```

### FileListParams

Implements `Debug`, `Clone`, `Default`, `Serialize`, `Deserialize`.

```rust
pub struct FileListParams {
    #[serde(default)]
    pub path: String,
}
```

### FileStatParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct FileStatParams {
    pub path: String,
}
```

### FileReadParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct FileReadParams {
    pub path: String,
    pub offset: u64,
    pub len: usize,
}
```

### FileWriteParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct FileWriteParams {
    pub upload_id: String,
    pub path: String,
    pub offset: u64,
    pub b64: String,
    #[serde(default)]
    pub final_chunk: bool,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub total_size: Option<u64>,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    /// Create missing parent directories inside the workspace.
    pub mkdir: bool,
    #[serde(default)]
    /// Explicit Unix permission bits to apply to the uploaded file. When omitted the
    /// worker preserves an existing target's mode (or uses 0600 for a new file).
    pub mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Project directory relative to the worker `--cwd`; `path` is then relative to it.
    pub subdir: Option<String>,
}
```

### PermissionRequestParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct PermissionRequestParams {
    pub task_id: String,
    pub title: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}
```

### ControlAction

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(rename_all = "snake_case")]
pub enum ControlAction {
    Drain,
    Undrain,
    Shutdown,
    Restart,
}
```

Public methods

```rust
pub fn as_str(self) -> &'static str;
pub fn is_terminal(self) -> bool;
```

### ControlParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct ControlParams {
    pub action: ControlAction,
}
```

### WorkerConfigureParams

Implements `Debug`, `Clone`, `Default`, `Serialize`, `Deserialize`.

```rust
pub struct WorkerConfigureParams {
    #[serde(default)]
    pub permission: Option<String>,
    #[serde(default)]
    pub allow_remote_shell: Option<bool>,
    #[serde(default)]
    pub allow_remote_upload: Option<bool>,
    #[serde(default)]
    pub allow_remote_control: Option<bool>,
    #[serde(default)]
    pub max_tasks: Option<usize>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}
```

### WorkerConfigureResult

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`, `PartialEq`, `Eq`.

```rust
pub struct WorkerConfigureResult {
    pub permission: String,
    pub max_permission: String,
    pub allow_remote_shell: bool,
    pub allow_remote_upload: bool,
    pub allow_remote_control: bool,
    pub max_tasks: usize,
    pub tags: Vec<String>,
}
```

### CancelTaskParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct CancelTaskParams {
    pub task_id: String,
}
```

### SteerTaskParams

`METHOD_STEER_TASK` is `fleet/steer`; it requires `WorkerCaps.task_steer`. An unknown or finished task answers `ERR_TASK_NOT_FOUND`.

`METHOD_AGENTS` (`fleet/agents`, worker to server) carries an `AgentsSnapshot { task_id, nodes }` of at most `MAX_AGENT_NODES` (64) `AgentNode`s: id, parent, role, backend, model, account, current tool, phase, elapsed and idle times; never prompts, arguments or output.

```rust
#[serde(rename_all = "snake_case")]
pub enum FleetSteerMode { Steer, Queue, Interrupt }

#[serde(deny_unknown_fields)]
pub struct SteerTaskParams {
    pub task_id: String,
    pub mode: FleetSteerMode,
    pub from: String,
    pub text: String,
}

pub struct SteerTaskResult {
    pub message_id: u64,
    pub queue_len: usize,
    pub effective_mode: FleetSteerMode,
}
```

### Selector

Implements `Debug`, `Clone`, `PartialEq`, `Eq`.

```rust
pub enum Selector {
    All,
    Tag(String),
    Id(String),
    Any(Vec<Selector>),
}
```

Public methods

```rust
pub fn parse(raw: &str) -> anyhow::Result<Selector>;
pub fn matches(&self, info: &WorkerInfo) -> bool;
```

### TunnelOpenParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct TunnelOpenParams {
    pub tunnel_id: String,
    pub port: u16,
    #[serde(default)]
    /// Who is asking; shown in the consent prompt and written to the access log.
    pub requester: String,
    #[serde(default)]
    /// The server intends to record the session (the worker may refuse).
    pub record: bool,
}
```

### TunnelDataParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct TunnelDataParams {
    pub tunnel_id: String,
    pub b64: String,
}
```

### TunnelCreditParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct TunnelCreditParams {
    pub tunnel_id: String,
    pub bytes: u64,
}
```

### TunnelCloseParams

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct TunnelCloseParams {
    pub tunnel_id: String,
    #[serde(default)]
    pub reason: String,
}
```

### PortAllowlist

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`.

```rust
pub struct PortAllowlist { /* private fields */ }
```

Public methods

```rust
pub fn parse(raw: &str) -> anyhow::Result<Self>;
pub fn contains(&self, port: u16) -> bool;
pub fn is_empty(&self) -> bool;
```

## fleet::identity

Ed25519 keys use PKCS#8 private key bytes and a 32-byte raw public key. The generation result is ordered private bytes, then public bytes. Invalid encoding/key material or a failed CSPRNG can return errors, and signature verification errors on invalid inputs or a mismatched transcript. A fingerprint is the first 8 bytes of SHA-256 formatted as 16 uppercase hex characters (`XXXX-XXXX-XXXX-XXXX`). Loading returns `Ok(None)` for a missing file and errors on malformed/unsupported credentials, insecure Unix mode or key mismatch. `default_worker_identity_path` resolves via `paths::resolve_app_dir`. Saves use atomic replacement and Unix mode 0600. The default filename is `worker-identity.json`. Registered worker IDs use sanitized labels and six random hex characters.

[Source](src/fleet/identity.rs)

Public constants

```rust
pub const WORKER_CREDENTIAL_VERSION: u32 = 1;
```

Free functions

```rust
pub fn generate_ed25519_keypair() -> anyhow::Result<(Vec<u8>, Vec<u8>)>;
pub fn pubkey_from_pkcs8(pkcs8: &[u8]) -> anyhow::Result<Vec<u8>>;
pub fn auth_transcript(
    worker_id: &str,
    challenge: &str,
    nonce: &str,
    new_pubkey: Option<&str>,
) -> Vec<u8>;
pub fn sign_auth_challenge(
    pkcs8_b64: &str,
    worker_id: &str,
    challenge: &str,
    nonce: &str,
    new_pubkey: Option<&str>,
) -> anyhow::Result<String>;
pub fn validate_pubkey_b64(pubkey_b64: &str) -> anyhow::Result<[u8; 32]>;
pub fn pubkey_fingerprint(raw_pubkey: &[u8; 32]) -> String;
pub fn pubkey_fingerprint_from_b64(pubkey_b64: &str) -> anyhow::Result<String>;
pub fn verify_auth_signature(
    pubkey_b64: &str,
    worker_id: &str,
    challenge: &str,
    nonce: &str,
    new_pubkey: Option<&str>,
    sig_b64: &str,
) -> anyhow::Result<()>;
pub fn default_worker_identity_path() -> PathBuf;
pub fn load_credential_file(path: &Path) -> anyhow::Result<Option<WorkerCredentialFile>>;
pub fn save_credential_file(path: &Path, cred: &WorkerCredentialFile) -> anyhow::Result<()>;
pub fn sanitize_id_part(raw: &str, fallback: &str, max_len: usize) -> String;
pub fn build_registered_worker_id(
    worker_name: Option<&str>,
    hostname: &str,
) -> anyhow::Result<String>;
```

### WorkerCredentialFile

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`, `PartialEq`, `Eq`.

```rust
pub struct WorkerCredentialFile {
    pub version: u32,
    pub worker_id: String,
    pub server: String,
    pub pkcs8_b64: String,
    pub pubkey_b64: String,
    pub created_at: u64,
}
```

## fleet::health

Unavailable metrics are `None`. Linux reads `/proc` for load, memory and uptime. Unix uses `statvfs` for disk capacity, with absent disk readings on unsupported platforms or failures. The parsers tolerate missing/malformed measurements. `health_level` returns `ok`, `warn` or `crit`.

[Source](src/fleet/health.rs)

Free functions

```rust
pub fn health_level(h: &WorkerHealth) -> &'static str;
pub fn collect(workspace: &Path) -> WorkerHealth;
pub fn parse_loadavg(s: &str) -> Option<[f64; 3]>;
pub fn parse_meminfo(s: &str) -> (Option<u64>, Option<u64>);
pub fn parse_uptime(s: &str) -> Option<u64>;
```

### WorkerHealth

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Serialize`, `Deserialize`.

```rust
pub struct WorkerHealth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<[f64; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_available_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_uptime_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_tasks: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execs: Option<u32>,
}
```

## fleet::hints

Returns a short next-step hint for recognized identity, token and approval errors. `with_hint` appends it once and otherwise returns the message unchanged.

[Source](src/fleet/hints.rs)

Free functions

```rust
pub fn hint_for(message: &str) -> Option<&'static str>;
pub fn with_hint(message: impl AsRef<str>) -> String;
```

## fleet::redact

Handles private-key PEM blocks, bearer credentials, sensitive assignments, known token prefixes and Telegram bot URL path tokens. The extra-secrets variant also replaces caller-supplied values. Treat the returned text as untrusted and keep credential values out of logs and previews at collection time.

[Source](src/fleet/redact.rs)

Free functions

```rust
pub fn redact_secrets(text: &str) -> String;
pub fn redact_secrets_with_extra(input: &str, extra_secrets: &[&str]) -> String;
```

## httpc

Callers supply the resolved socket addresses to the request functions and enforce any address allowlist or DNS pinning. `Url::resolve` and `is_public_ip` are separate helpers. The HTTP client performs one HTTP/1.1 exchange and returns the parsed response, including 3xx status, without following redirects. `Url::parse` supports HTTP(S) and strips fragments. Invalid URL syntax or method/target/header data, TLS options on HTTP, connect or TLS failure, timeout, malformed response and size overflow return errors. Default request timeout is 10 s and the response cap is 256 KiB. Diagnostics use the endpoint rather than paths, queries or bodies. [TlsClientOptions](#tlsclientoptions) controls custom CA and server-name behavior.

[Source](src/httpc.rs)

Related types in this crate include [`TlsClientOptions`](#tlsclientoptions).

Public constants

```rust
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 256 * 1024;
```

Free functions

```rust
pub fn is_public_ip(ip: IpAddr) -> bool;
pub async fn request(
    url: &Url,
    addrs: &[SocketAddr],
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> anyhow::Result<Response>;
pub async fn request_with_timeout(
    url: &Url,
    addrs: &[SocketAddr],
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
    timeout: Duration,
    max_response_bytes: usize,
) -> anyhow::Result<Response>;
pub async fn request_with_options(
    url: &Url,
    addrs: &[SocketAddr],
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
    opts: &HttpClientOptions,
) -> anyhow::Result<Response>;
```

### HttpClientOptions

Implements `Debug`, `Clone`, `Default`.

```rust
pub struct HttpClientOptions {
    pub tls: TlsClientOptions,
    pub timeout: Duration,
    pub max_response_bytes: usize,
}
```

### Url

Implements `Debug`, `Clone`, `PartialEq`, `Eq`.

```rust
pub struct Url {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub target: String,
}
```

Public methods

```rust
pub fn parse(raw: &str) -> anyhow::Result<Url>;
pub async fn resolve(&self) -> anyhow::Result<Vec<SocketAddr>>;
pub async fn resolve_with_timeout(&self, timeout: Duration) -> anyhow::Result<Vec<SocketAddr>>;
```

### Response

Implements `Debug`.

```rust
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}
```

Public methods

```rust
pub fn header(&self, name: &str) -> Option<&str>;
```

## inbox

Sans-IO bounded FIFO inbox shared by agent sessions, subagents, the Main Agent, Telegram pools and the Neovim bridge. Defaults are 32 items, 64 KiB total and 16 KiB per message. `Queued` messages run automatically at turn end; `Steer` messages are injected into the next tool result as `<queued_messages>` and are also visible through the `inbox` tool. Sender names are sanitized to 64 characters (control characters and `"`, `<`, `>` stripped). Empty, oversized, full, byte-limit and unauthorized-source pushes fail with [`InboxError`]. Untrusted messages are rendered inside `<data from="...">` with `</data` (ASCII case-insensitive) escaped via `crate::error::escape_data_close`. Snapshots persist atomically (temp file + rename, mode 0600 on Unix).

[Source](src/inbox.rs)

Public constants

```rust
pub const DEFAULT_MAX_ITEMS: usize = 32;
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 64 * 1024;
pub const DEFAULT_MAX_ITEM_BYTES: usize = 16 * 1024;
```

Free functions

```rust
pub fn render_message_body(msg: &InboxMessage) -> String;
pub fn format_merged_prompt(items: &[InboxMessage]) -> String;
pub fn format_steer_injection(steers: &[InboxMessage]) -> String;
pub fn format_inbox_tool_output(items: &[InboxMessage], consumed: bool) -> String;
pub fn format_redacted_preview(msg: &InboxMessage, max_chars: usize) -> String;
```

`format_merged_prompt` coalesces multiple messages with `[queued i/n from=...]` / `[steer i/n from=...]` headers; `format_redacted_preview` scrubs secrets and collapses newlines for logs, Telegram `/queue` and UI previews.

### InboxKind

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `Hash`, `Serialize`, `Deserialize`, `Display` (snake_case).

```rust
pub enum InboxKind {
    Queued,
    Steer,
}
```

Public methods

```rust
pub fn as_str(self) -> &'static str;
pub fn parse_mode(raw: &str) -> Result<Self, String>;
```

`parse_mode` accepts `queue`/`queued` (or empty) and `steer`/`immediate`, ASCII case-insensitive.

### InboxMessage

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
pub struct InboxMessage {
    pub id: u64,
    pub from: String,
    pub kind: InboxKind,
    pub text: String,
    pub ts: u64,
    #[serde(default)]
    pub untrusted_data: bool,
}
```

### InboxLimits

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`, `Default`.

```rust
pub struct InboxLimits {
    pub max_items: usize,
    pub max_total_bytes: usize,
    pub max_item_bytes: usize,
}
```

### InboxError

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Display`, `std::error::Error`.

```rust
pub enum InboxError {
    Empty,
    ItemTooLarge { bytes: usize, max: usize },
    QueueFull { max_items: usize },
    TotalBytesExceeded { bytes: usize, max_total_bytes: usize },
    UnauthorizedSource(String),
}
```

### InboxSnapshot

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
pub struct InboxSnapshot {
    pub next_id: u64,
    pub items: Vec<InboxMessage>,
}
```

### AgentInbox

Implements `Debug`, `Default`.

```rust
pub struct AgentInbox { /* private */ }
```

Public methods

```rust
pub fn with_defaults() -> Self;
pub fn new(limits: InboxLimits) -> Self;
pub fn limits(&self) -> InboxLimits;
pub fn push(&self, from: impl Into<String>, kind: InboxKind, text: impl Into<String>) -> Result<InboxMessage, InboxError>;
pub fn push_untrusted(&self, from: impl Into<String>, kind: InboxKind, text: impl Into<String>) -> Result<InboxMessage, InboxError>;
pub fn push_authorized(&self, from: impl Into<String>, kind: InboxKind, text: impl Into<String>, untrusted_data: bool, allowed_prefixes: &[&str]) -> Result<InboxMessage, InboxError>;
pub fn peek(&self) -> Vec<InboxMessage>;
pub fn read_all(&self) -> Vec<InboxMessage>;
pub fn drain_steers(&self) -> Vec<InboxMessage>;
pub fn pop_front(&self) -> Option<InboxMessage>;
pub fn drop_by_id(&self, id: u64) -> Option<InboxMessage>;
pub fn promote_to_front(&self, id: u64) -> bool;
pub fn clear(&self) -> usize;
pub fn len(&self) -> usize;
pub fn is_empty(&self) -> bool;
pub fn steer_len(&self) -> usize;
pub fn queued_len(&self) -> usize;
pub fn total_bytes(&self) -> usize;
pub fn snapshot(&self) -> InboxSnapshot;
pub fn from_snapshot(limits: InboxLimits, snap: InboxSnapshot) -> Self;
pub fn save_to_file(&self, path: &Path) -> anyhow::Result<()>;
pub fn load_from_file(path: &Path, limits: InboxLimits) -> anyhow::Result<Self>;
```

`read_all` drains both kinds in FIFO order; `drain_steers` removes only `Steer` items; `from_snapshot` enforces `limits` and drops excess items when limits tightened; `load_from_file` returns an empty inbox when the file is missing or blank.

## inventory_detail

Sanitization truncates software, devices, users and string fields and strips control characters. `content_hash` hashes stable inventory data, ignoring collection time, uptime and the stored hash.

[Source](src/inventory_detail.rs)

Public constants

```rust
pub const MAX_SOFTWARE: usize = 5000;
pub const MAX_DEVICES: usize = 64;
pub const MAX_USERS: usize = 256;
pub const MAX_FIELD_CHARS: usize = 256;
```

### DiskInfo

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(default)]
pub struct DiskInfo {
    pub name: String,
    pub size_bytes: u64,
    pub model: String,
}
```

### NicInfo

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(default)]
pub struct NicInfo {
    pub name: String,
    pub mac: String,
}
```

### HardwareInfo

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(default)]
pub struct HardwareInfo {
    pub cpu: String,
    pub cores: u32,
    pub ram_bytes: u64,
    pub disks: Vec<DiskInfo>,
    pub nics: Vec<NicInfo>,
    pub serial: String,
    pub model: String,
}
```

### OsInfo

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(default)]
pub struct OsInfo {
    pub name: String,
    pub version: String,
    pub kernel: String,
    pub uptime_secs: u64,
}
```

### SoftwareItem

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(default)]
pub struct SoftwareItem {
    pub name: String,
    pub version: String,
    pub source: String,
}
```

### UserInfo

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(default)]
pub struct UserInfo {
    pub logged_in: Vec<String>,
    pub admins: Vec<String>,
}
```

### DetailedInventory

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(default)]
pub struct DetailedInventory {
    pub hw: HardwareInfo,
    pub os: OsInfo,
    pub software: Vec<SoftwareItem>,
    pub users: UserInfo,
    pub collected_at_unix: u64,
    pub sha256: String,
}
```

Public methods

```rust
pub fn content_hash(&self) -> String;
pub fn sanitize(&mut self);
```

## kvkk

A JSON policy may omit fields. Defaults are a Turkish/English disclosure, consent required, recording disabled and 365-day retention. An empty notice or retention outside 1–3650 days fails validation. `LocalAccessLog` fills the previous-line hash on append, creates owner-only files on Unix and serializes append/purge operations within one instance. Reads skip malformed lines, and a missing log is empty. `verify_chain` returns false for parse or hash-link failures. `purge` atomically removes the leading expired run. I/O failures propagate.

[Source](src/kvkk.rs)

Public constants

```rust
pub const DEFAULT_RETENTION_DAYS: u32 = 365;
pub const MAX_RETENTION_DAYS: u32 = 3650;
pub const ACCESS_LOG_FILE_NAME: &str = "access.jsonl";
```

Free functions

```rust
pub fn unix_now() -> u64;
```

### KvkkPolicy

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`, `Default`.

```rust
#[serde(default, deny_unknown_fields)]
pub struct KvkkPolicy {
    pub disclosure_notice: String,
    pub retention_days: u32,
    pub require_consent: bool,
    pub recording_enabled: bool,
}
```

Public methods

```rust
pub fn load(path: &Path) -> anyhow::Result<Self>;
```

### AccessEntry

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
pub struct AccessEntry {
    pub ts: u64,
    pub event: String,
    pub kind: String,
    pub requester: String,
    pub tunnel_id: String,
    pub port: u16,
    pub consent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    #[serde(default)]
    pub recording: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(default)]
    pub prev_sha256: String,
}
```

### LocalAccessLog

Implements `Debug`.

```rust
pub struct LocalAccessLog { /* private fields */ }
```

Public methods

```rust
pub fn new(path: impl Into<PathBuf>) -> Self;
pub fn path(&self) -> &Path;
pub fn append(&self, mut entry: AccessEntry) -> io::Result<()>;
pub fn read(&self) -> io::Result<Vec<AccessEntry>>;
pub fn verify_chain(&self) -> io::Result<bool>;
pub fn purge(&self, retention_days: u32, now: u64) -> io::Result<usize>;
```

## lease

Check the [WorkerPolicy](#workerpolicy) ceiling before `grant`. A configured trusted key set requires a valid signature. Scoped v2 leases always require such a signature and permit only absolute file/shell scopes without parent traversal. Other errors include invalid IDs, worker/capability mismatch, zero uses, issue time beyond the skew allowance, expired/zero TTL, replay and capacity exhaustion (256 active and 16,384 remembered IDs). Deadlines are monotonic and capped by the requested lifetime, remaining validity and policy ceiling. `authorize` selects the earliest-expiring live **unscoped** lease with a matching capability and, when provided, exact lease/task/principal binding. It errors without a match and revokes exhausted leases. State is mutable and in memory. Dropping the store ends its authority. `clear` removes active leases while preserving seen IDs.

`AuditChain` checks the existing chain on open. Unix opens it owner-only with `O_NOFOLLOW`. Append uses an internal mutex, returns the new hash and expects secret-free detail. `verify_chain` returns the count and head hash or errors on read, parse, sequence or hash mismatch. Keep an independent head to detect tail truncation.

[Source](src/lease.rs)

Free functions

```rust
pub fn verify_chain(path: &Path) -> anyhow::Result<(u64, String)>;
```

### TaskLease

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(deny_unknown_fields)]
pub struct TaskLease {
    pub lease_id: String,
    pub task_id: String,
    pub principal: String,
    pub worker_id: String,
    /// `files.read`, `files.write`, `shell` or `action:<name>`.
    pub capability: String,
    pub issued_at: u64,
    pub expires_at: u64,
    #[serde(default)]
    pub max_uses: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Absolute path on the worker this lease widens the task to (v2). A scoped lease is only
    /// a path grant: [`LeaseStore::authorize`] never accepts it as a plain capability.
    pub scope: Option<String>,
    #[serde(default)]
    /// Base64 Ed25519 signature by the server lease key.
    pub signature: String,
}
```

Public methods

```rust
pub fn sign(&mut self, pkcs8: &[u8]) -> anyhow::Result<()>;
pub fn verify(&self, pubkey_b64: &str) -> bool;
```

### LeaseRef

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(deny_unknown_fields)]
pub struct LeaseRef {
    pub task_id: String,
    pub principal: String,
    pub lease_id: String,
}
```

### ActiveLease

Implements `Debug`, `Clone`.

```rust
pub struct ActiveLease {
    pub lease: TaskLease,
    pub deadline: Instant,
    pub uses: u32,
}
```

### LeaseUse

Implements `Debug`, `Clone`.

```rust
pub struct LeaseUse {
    pub lease: TaskLease,
    pub deadline: Instant,
    pub exhausted: bool,
}
```

### LeaseStore

Implements `Debug`, `Default`.

```rust
pub struct LeaseStore { /* private fields */ }
```

Public methods

```rust
pub fn new() -> Self;
pub fn grant(
    &mut self,
    lease: TaskLease,
    worker_id: &str,
    max_ttl_secs: u64,
    trusted_keys: &[String],
    now_unix: u64,
    now: Instant,
) -> anyhow::Result<Instant>;
pub fn check(&self, capability: &str, reference: &LeaseRef, now: Instant) -> anyhow::Result<()>;
pub fn authorize(
    &mut self,
    capability: &str,
    reference: Option<&LeaseRef>,
    now: Instant,
) -> anyhow::Result<LeaseUse>;
pub fn revoke(&mut self, lease_id: &str) -> Option<TaskLease>;
pub fn end_task(&mut self, task_id: &str) -> Vec<TaskLease>;
pub fn sweep(&mut self, now: Instant) -> Vec<TaskLease>;
pub fn clear(&mut self) -> Vec<TaskLease>;
pub fn active_count(&self) -> usize;
```

### AuditChain

```rust
pub struct AuditChain { /* private fields */ }
```

Public methods

```rust
pub fn open(path: &Path) -> anyhow::Result<Self>;
pub fn path(&self) -> &Path;
pub fn append(
    &self,
    event: &str,
    lease: Option<&TaskLease>,
    detail: Value,
) -> anyhow::Result<String>;
```

## mcp_ident

Parses the exact `mcp(server/tool)` reference form and borrows both identifiers. Each must be 1–64 ASCII bytes using lowercase letters, digits or underscore. The server may also contain hyphens. Malformed names, extra delimiters or whitespace return `None`.

[Source](src/mcp_ident.rs)

Free functions

```rust
pub fn parse_mcp_paren_ref(s: &str) -> Option<McpToolRef<'_>>;
```

### McpToolRef

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`.

```rust
pub struct McpToolRef<'a> {
    pub server: &'a str,
    pub tool: &'a str,
}
```

## net_policy

The policy enums encode ordered ceilings and default to `Off`. `NetGrant` and `BrowserGrant` are in-memory, session-bound values. Grant validation rejects empty IDs, expired or excessive TTL and invalid browser action budgets. Network access is available under `On` or an eligible `Ask` grant. Browser approval additionally needs the network and Podman ceilings open. `PodmanLimits` clamps configured bounds and intersects parent/child limits. A zero timeout means unlimited on that side, and the effective timeout honors the stricter finite bound.

[Source](src/net_policy.rs)

Public constants

```rust
pub const NET_GRANT_MAX_TTL_SECS: u64 = 3600;
pub const PODMAN_MAX_MEMORY_MB: u32 = 2048;
pub const PODMAN_MIN_MEMORY_MB: u32 = 16;
pub const PODMAN_MAX_CPUS: f32 = 2.0;
pub const PODMAN_MIN_CPUS: f32 = 0.1;
pub const PODMAN_MAX_PIDS: u32 = 512;
pub const PODMAN_MIN_PIDS: u32 = 16;
pub const PODMAN_MAX_TIMEOUT_SECS: u32 = 1800;
pub const BROWSER_GRANT_MAX_TTL_SECS: u64 = 900;
pub const BROWSER_GRANT_MAX_ACTIONS: u32 = 200;
```

Free functions

```rust
pub fn resolve_podman_timeout_secs(requested: u32, max_timeout_secs: u32) -> Option<u32>;
pub fn effective_net(p: NetPolicy, g: Option<&NetGrant>, now: Instant, sid: &str) -> NetMode;
```

### NetPolicy

Implements `Debug`, `Clone`, `Copy`, `Default`, `PartialEq`, `Eq`, `PartialOrd`, `Ord`, `Serialize`, `Deserialize`, `fmt::Display`, `FromStr`.

```rust
#[serde(rename_all = "lowercase")]
pub enum NetPolicy {
    #[default]
    Off,
    Ask,
    On,
}
```

Public methods

```rust
pub fn as_str(self) -> &'static str;
```

### PodmanPolicy

Implements `Debug`, `Clone`, `Copy`, `Default`, `PartialEq`, `Eq`, `PartialOrd`, `Ord`, `Serialize`, `Deserialize`, `fmt::Display`, `FromStr`.

```rust
#[serde(rename_all = "lowercase")]
pub enum PodmanPolicy {
    #[default]
    Off,
    Ask,
    On,
}
```

Public methods

```rust
pub fn as_str(self) -> &'static str;
```

### GitPolicy

Implements `Debug`, `Clone`, `Copy`, `Default`, `PartialEq`, `Eq`, `PartialOrd`, `Ord`, `Serialize`, `Deserialize`, `fmt::Display`, `FromStr`.

```rust
#[serde(rename_all = "snake_case")]
pub enum GitPolicy {
    #[default]
    Off,
    On,
}
```

Public methods

```rust
pub fn as_str(&self) -> &'static str;
```

### PodmanLimits

Implements `Debug`, `Clone`, `PartialEq`, `Serialize`, `Deserialize`, `Default`.

```rust
#[serde(default)]
pub struct PodmanLimits {
    pub max_memory_mb: u32,
    pub max_cpus: f32,
    pub max_pids: u32,
    pub max_timeout_secs: u32,
    pub allowed_registries: Vec<String>,
}
```

Public methods

```rust
pub fn clamped(&self) -> Self;
pub fn intersect(&self, other: &Self) -> Self;
```

### NetGrant

Implements `Debug`, `Clone`.

```rust
pub struct NetGrant {
    pub project_id: String,
    pub session_id: String,
    pub expires_at: Instant,
    pub approved_by: String,
    pub request_id: [u8; 16],
}
```

Public methods

```rust
pub fn validate(&self, now: Instant) -> anyhow::Result<()>;
```

### BrowserGrant

Implements `Debug`, `Clone`.

```rust
pub struct BrowserGrant {
    pub holder_session: String,
    pub approved_by: String,
    pub expires_at: Instant,
    pub max_actions: u32,
    pub actions_used: u32,
}
```

Public methods

```rust
pub fn validate(&self, now: Instant) -> anyhow::Result<()>;
pub fn permits(&self, session_id: &str, now: Instant) -> bool;
```

### NetMode

Implements `Debug`, `Clone`, `Copy`, `Default`, `PartialEq`, `Eq`.

```rust
pub enum NetMode {
    #[default]
    None,
    UserNet,
}
```

## paths

The optional root resolvers return `None` when the relevant environment/config roots are unavailable. Config and data use absolute XDG roots, then HOME fallbacks, with dedicated override variables for config, accounts, role candidates and host secret policy. Account and Telegram checks include canonical directory aliases. Role-candidate checks recognize the standard primary/fallback layouts and custom Main Agent layouts. The host secret policy path is human-owned.

[Source](src/paths.rs)

`resolve_app_dir(override_dir: Option<&OsStr>, xdg_dir: Option<&OsStr>, home: Option<&OsStr>, home_subpath: &[&str]) -> PathBuf` selects the first nonblank root. An override is used verbatim. XDG permits relative paths and appends `mini_harness`. HOME appends the supplied segments and `mini_harness`. The final fallback is `.mini_harness`. Settings, REPL history, worker identity and token storage use this convention.

Public constants

```rust
pub const ACCOUNTS_DIR_ENV: &str = "MINI_HARNESS_ACCOUNTS_DIR";
pub const CONFIG_DIR_ENV: &str = "MINI_HARNESS_CONFIG_DIR";
pub const ROLE_CANDIDATES_PATH_ENV: &str = "MINI_HARNESS_ROLE_CANDIDATES_PATH";
pub const ROLE_CANDIDATES_FILE: &str = "role_candidates.json";
pub const SECRET_POLICY_PATH_ENV: &str = "MINI_HARNESS_SECRET_POLICY_PATH";
pub const SECRET_POLICY_FILE: &str = "secret_policy.json";
```

Free functions

```rust
pub fn resolve_app_dir(
    override_dir: Option<&OsStr>,
    xdg_dir: Option<&OsStr>,
    home: Option<&OsStr>,
    home_subpath: &[&str],
) -> PathBuf;
pub fn data_dir() -> Option<PathBuf>;
pub fn accounts_dir() -> Option<PathBuf>;
pub fn config_dir() -> Option<PathBuf>;
pub fn main_agent_role_candidates_path() -> Option<PathBuf>;
pub fn fallback_main_agent_role_candidates_path() -> Option<PathBuf>;
pub fn is_role_candidates_path(path: &Path) -> bool;
pub fn host_secret_policy_path() -> Option<PathBuf>;
pub fn is_host_secret_policy_path(path: &Path) -> bool;
pub fn telegram_dir() -> Option<PathBuf>;
pub fn is_account_path(path: &Path) -> bool;
pub fn is_telegram_path(path: &Path) -> bool;
```

## permission

The consuming CLI uses `--permission <auto-read|plan|ask|auto-all>`. `parse` trims and ignores ASCII case, and returns `None` for unknown strings. Serde and Clap use kebab-case values. The interactive cycle is auto-read → plan → ask → auto-all → auto-read. See [CLI guide](../../src/agent_help.rs).

[Source](src/permission.rs)

### PermissionMode

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `clap::ValueEnum`, `serde::Serialize`, `serde::Deserialize`, `fmt::Display`.

```rust
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    AutoRead,
    Plan,
    Ask,
    AutoAll,
}
```

Public methods

```rust
pub fn parse(raw: &str) -> Option<Self>;
pub fn cycle_next(self) -> Self;
```

## policy

Policies accept limited TOML or JSON. Parsing rejects oversized input, unsupported versions/syntax, duplicate TOML entries, unknown fields and invalid globs/actions. Defaults include version 1, 3600 s maximum lease TTL and leases for shell and file access. Paths must be absolute and canonical before access checks. Globs must be absolute or begin with a double-star segment and cannot contain dot or parent segments. Denials override read, write and free access.

`resolve_action` validates parameters for the named action, enforces whole-argument substitution and returns literal argv. `run_action` takes resolved argv and executes it directly with null stdin, a fixed environment and cwd, per-stream cap and Unix process-group cleanup on timeout. Unix executable validation requires a regular root-owned file without group/other write access. `canonical_policy_path` permits a missing final component for writes.

Signed policy verification checks key ID/path safety, permissions and size/encoding, then signature and payload type, worker binding, strictly increasing serial, issue time and expiry, then policy validity and serial agreement. Group/world-writable policy and key paths are rejected on Unix. `write_atomic_private` writes a private temp file, syncs it, renames it and syncs the parent.

[Source](src/policy.rs)

Public constants

```rust
pub const POLICY_MAX_BYTES: usize = 256 * 1024;
pub const POLICY_PAYLOAD_TYPE: &str = "application/vnd.mini-harness.worker-policy+toml";
pub const CLOCK_SKEW_SECS: u64 = 300;
pub const ACTION_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
pub const CAP_SHELL: &str = "shell";
pub const CAP_FILES_READ: &str = "files.read";
pub const CAP_FILES_WRITE: &str = "files.write";
pub const CAP_ACTION_PREFIX: &str = "action:";
```

Free functions

```rust
pub fn glob_match(pattern: &str, path: &str) -> bool;
pub fn is_valid_capability(cap: &str) -> bool;
pub fn canonical_policy_path(path: &Path) -> anyhow::Result<PathBuf>;
pub fn ensure_not_shared_writable(path: &Path) -> anyhow::Result<()>;
pub fn check_executable(path: &Path) -> anyhow::Result<()>;
pub async fn run_action(argv: &[String], timeout: Duration) -> anyhow::Result<ActionOutput>;
pub fn sign_policy_envelope(
    pkcs8: &[u8],
    key_id: &str,
    worker_id: &str,
    policy_text: &str,
    issued_at: u64,
    ttl_secs: u64,
) -> anyhow::Result<PolicyEnvelope>;
pub fn verify_policy_envelope(
    envelope: &PolicyEnvelope,
    keys_dir: &Path,
    worker_id: &str,
    current_serial: u64,
    now: u64,
) -> anyhow::Result<(WorkerPolicy, String)>;
pub fn write_atomic_private(path: &Path, data: &[u8]) -> anyhow::Result<()>;
```

### WorkerPolicy

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(deny_unknown_fields)]
pub struct WorkerPolicy {
    #[serde(default = "default_version")]
    pub version: u32,
    /// Monotonic; signed updates must increase it.
    pub serial: u64,
    #[serde(default)]
    pub allow_free_exec: bool,
    #[serde(default)]
    pub allow_free_shell: bool,
    #[serde(default)]
    pub allow_free_files: bool,
    #[serde(default)]
    /// Opt-in for signed L3 path-scoped TaskLease v2 grants outside the worker root.
    pub allow_scope_leases: bool,
    #[serde(default = "default_max_lease_ttl")]
    pub max_lease_ttl_secs: u64,
    #[serde(default = "default_require_lease")]
    /// Capabilities that additionally need an active task lease (G15).
    pub require_lease: Vec<String>,
    #[serde(default)]
    /// Base64 Ed25519 public keys. When non-empty, lease grants must be signed by one of them.
    pub lease_keys: Vec<String>,
    #[serde(default)]
    pub paths: PathRules,
    #[serde(default)]
    pub actions: BTreeMap<String, NamedAction>,
}
```

Public methods

```rust
pub fn parse(text: &str) -> anyhow::Result<Self>;
pub fn load(path: &Path) -> anyhow::Result<Self>;
pub fn check_executables(&self) -> anyhow::Result<()>;
pub fn path_denied(&self, canonical: &Path) -> bool;
pub fn allows_path(&self, canonical: &Path, access: PathAccess) -> bool;
pub fn requires_lease(&self, capability: &str) -> bool;
pub fn allows_capability(&self, capability: &str) -> bool;
pub fn resolve_action(
    &self,
    name: &str,
    params: &Map<String, Value>,
) -> anyhow::Result<Vec<String>>;
```

### PathRules

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(deny_unknown_fields)]
pub struct PathRules {
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub write: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}
```

### NamedAction

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(deny_unknown_fields)]
pub struct NamedAction {
    pub capability: String,
    pub argv: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub params: BTreeMap<String, ParamSpec>,
}
```

### PathAccess

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(rename_all = "lowercase")]
pub enum PathAccess {
    Read,
    Write,
}
```

### ParamSpec

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum ParamSpec {
    String {
        #[serde(default)]
        charset: Option<String>,
        #[serde(default)]
        pattern: Option<String>,
        #[serde(default = "default_max_len")]
        max_len: usize,
        #[serde(default)]
        allow_dash: bool,
    },
    Int {
        min: i64,
        max: i64,
        #[serde(default)]
        allow_dash: bool,
    },
    Path {
        access: PathAccess,
        glob: String,
    },
}
```

### ActionOutput

Implements `Debug`, `Clone`, `Serialize`.

```rust
pub struct ActionOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
}
```

### PolicyEnvelope

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(deny_unknown_fields)]
pub struct PolicyEnvelope {
    pub payload_type: String,
    /// Base64 of the policy text.
    pub payload: String,
    pub key_id: String,
    pub worker_id: String,
    pub serial: u64,
    pub issued_at: u64,
    pub expires_at: u64,
    /// Base64 Ed25519 signature over [`PolicyEnvelope::signed_bytes`].
    pub sig: String,
}
```

## private_file

[Source](src/private_file.rs)

- `create_private_dir_all(&Path) -> io::Result<()>` recursively creates missing directories with Unix mode 0700. Existing permissions stay in place.
- `write_private_atomic(path: &Path, tmp: &Path, bytes: &[u8], mode: RenameMode) -> Result<(), (WriteStage, io::Error)>` requires distinct sibling files and an existing parent. The caller supplies a temp name and handles cleanup. Creation is exclusive with Unix mode 0600. The writer syncs all bytes before the rename. Non-Unix creation uses the platform defaults.
- `RenameMode::KeepOpen` keeps the handle through rename. `CloseFirst` releases it before rename. `SyncParent` keeps the handle through directory sync and sets Unix `O_NOFOLLOW`.
- `WriteStage` distinguishes `Open`, `Write`, `Sync`, `Rename` and `SyncParent`. Failure at the last stage means the new file was published but directory durability is uncertain.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameMode {
    KeepOpen,
    CloseFirst,
    SyncParent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteStage {
    Open,
    Write,
    Sync,
    Rename,
    SyncParent,
}

pub fn create_private_dir_all(path: &Path) -> io::Result<()>;
pub fn write_private_atomic(
    path: &Path,
    tmp: &Path,
    bytes: &[u8],
    mode: RenameMode,
) -> Result<(), (WriteStage, io::Error)>;
```

## proxy_proto

A nonempty CIDR allowlist enables PROXY processing. Trusted peers must send a valid v1 or v2 header before the configured timeout (3 s by default). Invalid address families, commands, lengths and encodings fail parsing. V1 requires CRLF, valid addresses and decimal ports without leading zeros. Untrusted peers are briefly peeked for spoofed headers and other bytes flow through untouched. `PrefixedStream` reads buffered bytes first and sends writes directly to the inner stream. `into_inner` discards any unread prefix. Async traits use the bounds shown below.

[Source](src/proxy_proto.rs)

Public constants

```rust
pub const V2_SIGNATURE: &[u8; 12] = b"\r\n\r\n\0\r\nQUIT\n";
pub const V1_MAX_BYTES: usize = 107;
pub const V2_MAX_PAYLOAD_BYTES: usize = 520;
pub const V2_MAX_BYTES: usize = 16 + V2_MAX_PAYLOAD_BYTES;
pub const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(3);
```

Free functions

```rust
pub async fn accept_with_proxy_protocol<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    peer: SocketAddr,
    cfg: &ProxyProtocolConfig,
) -> anyhow::Result<(SocketAddr, PrefixedStream<S>)>;
```

### CidrAllowlist

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`, `FromStr<Err = anyhow::Error>`.

```rust
pub struct CidrAllowlist { /* private fields */ }
```

Public methods

```rust
pub fn new() -> Self;
pub fn from_cidrs<I, S>(cidrs: I) -> anyhow::Result<Self>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,;
pub fn parse(raw: &str) -> anyhow::Result<Self>;
pub fn add(&mut self, raw: &str) -> anyhow::Result<()>;
pub fn contains(&self, ip: IpAddr) -> bool;
pub fn is_empty(&self) -> bool;
pub fn len(&self) -> usize;
```

### ProxyProtocolConfig

Implements `Debug`, `Clone`, `Default`.

```rust
pub struct ProxyProtocolConfig {
    pub trusted_cidrs: CidrAllowlist,
    pub header_timeout: Duration,
}
```

Public methods

```rust
pub fn new(trusted_cidrs: CidrAllowlist) -> Self;
pub fn is_enabled(&self) -> bool;
```

### PrefixedStream

Implements `Debug`, `AsyncRead` where `S: AsyncRead + Unpin`, `AsyncWrite` where `S: AsyncWrite + Unpin`.

```rust
pub struct PrefixedStream<S> { /* private fields */ }
```

Public methods

```rust
pub fn new(inner: S, prefix: Vec<u8>) -> Self;
pub fn prefix(&self) -> &[u8];
pub fn into_inner(self) -> S;
pub fn get_ref(&self) -> &S;
pub fn get_mut(&mut self) -> &mut S;
```

## rpc

JSON-RPC 2.0 over NDJSON, with number/string IDs and incoming requests/notifications. Spawn requires a Tokio runtime and moves `Send + Unpin + 'static` readers/writers into background tasks. Clones share the writer, pending requests and shutdown state. `spawn` uses an unbounded frame cap, while `spawn_with_limit` closes on an oversized frame. Invalid JSON lines are skipped with diagnostics. EOF/reader failure fails pending requests with code `-32000`. Subsequent calls fail immediately. Remote errors are formatted with redaction and a single RPC prefix. Responders are one-use. `close` aborts the I/O tasks and fails pending requests, while `close_and_wait` waits for task termination. No caller-held lock is needed.

[Source](src/rpc.rs)

`rpc_result(id: &Value, result: Value) -> Value` and `rpc_error(id: &Value, code: i64, message: &str) -> Value` construct JSON-RPC 2.0 responses. They echo the supplied ID and leave validation and framing to the transport. The error object contains only the code and message.

`BridgeToolCall<'a>` borrows `name: &'a str` and `arguments: &'a Value`. Its `METHOD` is `harness/tool_call` and `params()` produces the corresponding JSON object. The receiving surface retains responsibility for schema and authorization checks.

Free functions

```rust
pub fn rpc_result(id: &Value, result: Value) -> Value;
pub fn rpc_error(id: &Value, code: i64, message: &str) -> Value;
pub fn format_rpc_error(code: i64, message: &str) -> String;
```

### BridgeToolCall

```rust
pub struct BridgeToolCall<'a> {
    pub name: &'a str,
    pub arguments: &'a Value,
}
impl BridgeToolCall<'_> {
    pub const METHOD: &'static str = "harness/tool_call";
    pub fn params(&self) -> Value;
}
```

### RpcId

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Hash`, `Serialize`, `Deserialize`, `fmt::Display`.

```rust
#[serde(untagged)]
pub enum RpcId {
    Number(i64),
    String(String),
}
```

### RpcError

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}
```

### RpcResponder

Implements `Debug`.

```rust
pub struct RpcResponder { /* private fields */ }
```

Public methods

```rust
pub async fn ok(self, result: Value) -> anyhow::Result<()>;
pub async fn err(self, code: i64, message: impl Into<String>) -> anyhow::Result<()>;
pub fn id(&self) -> &RpcId;
```

### IncomingRequest

Implements `Debug`.

```rust
pub struct IncomingRequest {
    pub id: RpcId,
    pub method: String,
    pub params: Value,
    pub responder: RpcResponder,
}
```

### IncomingNotification

Implements `Debug`, `Clone`.

```rust
pub struct IncomingNotification {
    pub method: String,
    pub params: Value,
}
```

### RpcClient

Implements `Debug`, `Clone`.

```rust
pub struct RpcClient { /* private fields */ }
```

Public methods

```rust
pub fn spawn<R, W>(
    reader: R,
    writer: W,
) -> (
    Self,
    mpsc::UnboundedReceiver<IncomingRequest>,
    mpsc::UnboundedReceiver<IncomingNotification>,
)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,;
pub fn spawn_with_limit<R, W>(
    reader: R,
    mut writer: W,
    max_line_bytes: usize,
) -> (
    Self,
    mpsc::UnboundedReceiver<IncomingRequest>,
    mpsc::UnboundedReceiver<IncomingNotification>,
)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,;
pub fn close(&self);
pub async fn close_and_wait(&self);
pub async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value>;
pub async fn notify(&self, method: &str, params: Value) -> anyhow::Result<()>;
pub fn notify_sync(&self, method: &str, params: Value) -> anyhow::Result<()>;
pub async fn send_raw(&self, value: Value) -> anyhow::Result<()>;
```

## sync

Poisoned std locks produce a warning and return the inner guard via `PoisonError::into_inner`. The caller retains the usual responsibility for guard lifetime and lock order.

[Source](src/sync.rs)

Free functions

```rust
pub fn lock_or_recover<'a, T>(m: &'a Mutex<T>, label: &str) -> MutexGuard<'a, T>;
pub fn read_or_recover<'a, T>(l: &'a RwLock<T>, label: &str) -> RwLockReadGuard<'a, T>;
pub fn write_or_recover<'a, T>(l: &'a RwLock<T>, label: &str) -> RwLockWriteGuard<'a, T>;
```

## tls

Transport streams implement Tokio `AsyncRead` and `AsyncWrite`. TCP_NODELAY is attempted for both directions. Optional TLS uses a 10-second handshake timeout. The server takes a PEM chain and key and uses no client certificates. The client validates against built-in roots plus an optional custom CA, unless explicit insecure verification bypass is enabled. `is_enabled` is true for an enabled flag, a custom CA or verification bypass. Errors cover TCP/connect, invalid PEM/config/server name, handshake and timeout. Worker CLI options include `--tls`, `--tls-ca`, `--tls-server-name` and `--tls-insecure`. See [worker CLI](../worker/src/cli.rs).

[Source](src/tls.rs)

The builders return the core aliases `TlsAcceptor` and `TlsConnector`. These name `tokio_rustls::TlsAcceptor` and `tokio_rustls::TlsConnector` and preserve compatibility with callers using the underlying types.

Public type aliases

```rust
pub type TlsAcceptor = tokio_rustls::TlsAcceptor;
pub type TlsConnector = tokio_rustls::TlsConnector;
```

Free functions

```rust
pub fn build_tls_acceptor(opts: &TlsServerOptions) -> anyhow::Result<TlsAcceptor>;
pub async fn accept_stream(
    stream: TcpStream,
    acceptor: Option<&TlsAcceptor>,
) -> anyhow::Result<TransportStream>;
pub fn build_tls_connector(opts: &TlsClientOptions) -> anyhow::Result<TlsConnector>;
pub fn extract_server_host(server_addr: &str) -> String;
pub async fn connect_stream(
    server_addr: &str,
    tls: Option<&TlsClientOptions>,
) -> anyhow::Result<TransportStream>;
```

### TlsServerOptions

Implements `Debug`, `Clone`.

```rust
pub struct TlsServerOptions {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
}
```

### TlsClientOptions

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`.

```rust
pub struct TlsClientOptions {
    pub enabled: bool,
    pub ca_cert: Option<PathBuf>,
    pub server_name: Option<String>,
    pub insecure_skip_verify: bool,
}
```

Public methods

```rust
pub fn is_enabled(&self) -> bool;
```

### TransportStream

Implements `AsyncRead`, `AsyncWrite`.

```rust
pub enum TransportStream {
    Plain(TcpStream),
    ServerTls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
    ClientTls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}
```

## tools

The registry serves `mini-harness`. All five tools (`ls`, `read`, `edit`, `shell`, `search`) are `WorkspaceToolDescriptor` rows generated by `workspace_tools!`; their MCP schemas derive from the `*Args` types (`JsonSchema`), so there is no hand-written schema or dispatch fallback. `core_tool_schemas` returns `workspace_tool_schemas(WorkspaceSurface::LocalMcp)` in descriptor order (`ls`, `read`, `edit`, `shell`, `search`) with an object `inputSchema`, disallowing additional properties at the schema level (unknown keys, including nested `edits[]` keys, fail decoding). Each unmarked property below is optional. `execute_core_tool` and `execute_workspace_tool` return [ToolResult](#toolresult) with `is_error` set for bad arguments, unknown names (`unknown tool: <name>`, also for names a surface does not offer) or execution failure.

| MCP tool | Required and optional properties |
|---|---|
| `ls` | `path: string` (default `.`), `depth: integer 1..4` (1), `show_hidden: boolean` (false), `max_entries: integer 1..2000` (200), `respect_ignore: boolean` (true). |
| `read` | Required `path: string`. `offset: integer ≥1` (1), `limit: integer 1..2000` (200), `max_line_chars: integer 40..10000` (500). |
| `edit` | Required `path: string`. `old_text`, `new_text`, `content`, `expected_hash` are strings. `replace_all`, `create_if_missing`, `overwrite` are booleans (false). `edits` is an array of `TextEdit` objects (a `$defs.TextEdit` reference) with required string `old_text`, `new_text` and optional boolean `replace_all`. Extra nested keys are rejected by the schema. |
| `shell` | Required `command: string`. `cwd: string` (default `.`), `timeout_ms: integer 100..300000` (30000), `max_output: integer 1024..262144` (process default 20480), `sandbox: boolean` (confinement forces true). The buffered runner clamps output to 131072 bytes per stream. |
| `search` | `query`, `glob`, `path` are strings (`path` defaults to `.`). `case_sensitive`, `regex`, `files_only` are booleans (false). `respect_ignore: boolean` (true), `context_lines: integer 0..10` (0), `max_results: integer 1..500` (50). |

Output defaults are 65,536 read bytes, 20,480 shell bytes per stream, 200 search characters per line and 65,536 search bytes. `ContentHasher` is incremental FNV-1a 64 with a 16-character lowercase hex result for edit staleness checks.

A confined `ScopeSet` rejects `insert`, reports Podman and host Git as `Off` and makes the guard ignore `allow_outside`. Construct a guard with a canonicalizable root. Supply an attenuated scope for a child. `resolve_existing` needs a real target. `resolve_for_write` permits a nonexistent suffix and rejects dangling symlinks and parent traversal. Scope checks can consume uses, and `can_delegate` checks without spending them. `resolve_for_write_with(raw, false)` runs every write check (scope, accounts/Telegram dirs, secret deny-list, protected role/policy/skill paths) without spending a grant use; `resolve_for_write` and `resolve_for_skill_write` spend one. `ensure_within_scope` requires a canonical path. `allow_outside` widens containment, while account/Telegram state and protected paths retain their independent checks. Callers that open sensitive file contents also use `check_not_secret`.

`ScopeGrantSpec::to_grant` caps TTL at 3600 s and rejects zero. `resolve_for_skill_write` requires explicit human approval from the caller. Directly constructing a `ScopeGrant` bypasses TTL conversion. Insert validates path, origin, IDs, budget and capacity (64). The scope implementation takes the roots lock before the grants lock for registration and insertion. Callers use public operations without acquiring locks. A clone shares state. An attenuated child has local storage and can consult live parent grants, sharing their use budget. Session-bound network/browser grants are handled through `NetGrant`, `BrowserGrant` and inherited policy limits. Off or unavailable effective ceilings can reject grants, and revocation invalidates descendant session grants.

### Remote workspace tools

```rust
pub struct RemoteSpec {
    pub meta: &'static ToolMeta,
    pub proxy_name: &'static str,
    pub rule: WorkerRule,
    pub validate: fn(serde_json::Value) -> Result<serde_json::Value, Denied>,
}
pub fn remote_workspace_tools() -> impl Iterator<Item = &'static RemoteSpec>;
pub fn remote_workspace_tool(name: &str) -> Option<&'static RemoteSpec>;
pub fn required_scope_action(rule: WorkerRule) -> &'static str;
```

The descriptor inventory generates these entries for tools that support `FleetWorker`, opt into project-remote execution and declare a worker rule consistent with their access class. Lookup accepts inner names, registered aliases and canonical `worker_` proxy names. `ReadPath` and `Traverse` require the token action `tool`, `EditPath` requires `edit`, and `Shell` requires `exec`. The production inventory exposes `worker_ls` and `worker_search` (`Traverse`), `worker_read` (`ReadPath`), `worker_edit` (`EditPath`) and `worker_shell` (`Shell`). `RemoteSpec::validate` decodes the arguments with the tool's `deny_unknown_fields` type (so server-owned keys such as `exec_id`, `lease` or `project_root` are rejected), runs the row's semantic `validate:` hook and re-encodes. The hooks reject: `edit` with an empty/whitespace `path`, `overwrite=true` combined with non-empty `edits`, an empty `edits` array, or `old_text` combined with `edits`; `shell` with an empty/whitespace `command`; `search` with neither a non-empty `query` nor a non-blank `glob`. The local gates of `edit`, `shell` and `search` run the same hooks in `prepare`, together with non-consuming path checks (`resolve_existing_with(.., false)` / `resolve_for_write_with(.., false)`); `ls` checks only that the path resolves and never applies the secret deny-list because it lists names only. [Source](src/tools/workspace.rs)

`WorkspaceCommand` (a `clap::Subcommand`) is generated from the same rows, one variant per tool, flattened into the unified CLI. A row may name a CLI adapter, `Edit(EditArgs, cli: EditCliArgs => EditCliArgs::into_args)`; rows without one flatten their `*Args` type directly (`ls`, `read`). `WorkspaceCommand::into_request` converts the CLI form to a `WorkspaceRequest { name, arguments }` whose `arguments` are the serialized MCP args. CLI-only defaults live in the adapters: `edit` sets `create_if_missing=true`, `shell` joins its words with single spaces and converts `--timeout-secs` with saturating multiplication, and `search` always sends explicit `case_sensitive`, `regex` and `files_only` booleans. Other MCP-only fields (`ls --depth`, `edit --overwrite`, `search respect_ignore`, ...) are not CLI flags.

`WorkspaceGuard::confined_child` accepts a canonical directory under the parent root. The child starts with outside access disabled and an empty scope (confined if the parent is). It applies the parent secret policy to parent-relative paths alongside the child secret policy. `resolve_existing_with(raw, false)` checks path access without spending scope uses. [Source](src/tools/mod.rs)

Related types in this crate include [`BrowserGrant`](#browsergrant), [`GitPolicy`](#gitpolicy), [`NetGrant`](#netgrant), [`NetMode`](#netmode), [`NetPolicy`](#netpolicy), [`PodmanLimits`](#podmanlimits), [`PodmanPolicy`](#podmanpolicy), [`SecretPolicy`](#secretpolicy).

Public constants

```rust
pub const HARNESS_MCP_SERVER_NAME: &str = "mini-harness";
pub const CORE_WORKSPACE_TOOLS: &[&str] = &["ls", "read", "edit", "shell", "search"];
pub const HARNESS_TOOL_NAMES: &[&str] =
    &["ls", "read", "edit", "shell", "search", "subagent", "fleet"];
pub static WORKSPACE_TOOL_DESCRIPTORS: &[WorkspaceToolDescriptor];
pub const SCOPE_GRANT_MAX_TTL_SECS: u64 = 3600;
pub const SCOPE_MAX_GRANTS: usize = 64;
```

Free functions

```rust
pub fn tool_output_limits() -> ToolOutputLimits;
pub fn set_tool_output_limits(limits: ToolOutputLimits);
pub fn content_hash(bytes: &[u8]) -> String;
pub fn mcp_input_schema<A: schemars::JsonSchema>() -> serde_json::Value;
pub const fn workspace_with_defaults<const N: usize>(defaults: &[&'static str]) -> [&'static str; N];
pub fn workspace_tool_descriptor(name: &str) -> Option<&'static WorkspaceToolDescriptor>;
pub fn canonical_workspace_tool_name(name: &str) -> Option<&'static str>;
pub fn workspace_tool_names(surface: WorkspaceSurface) -> impl Iterator<Item = &'static str>;
pub fn workspace_tool_schemas(surface: WorkspaceSurface) -> Vec<serde_json::Value>;
pub fn core_tool_schemas() -> Vec<serde_json::Value>;
pub async fn execute_core_tool(
    guard: &WorkspaceGuard,
    name: &str,
    args: serde_json::Value,
) -> ToolResult;
pub async fn execute_workspace_tool(
    surface: WorkspaceSurface,
    guard: &WorkspaceGuard,
    name: &str,
    args: serde_json::Value,
) -> ToolResult;
```

### WorkspaceSurface

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`.

```rust
pub enum WorkspaceSurface {
    Cli,
    LocalMcp,
    Acp,
    FleetWorker,
}
```

### WorkerRule

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`.

```rust
pub enum WorkerRule {
    ReadPath,
    EditPath,
    Traverse,
    Shell,
}
```

### WorkspaceToolDescriptor

```rust
pub struct WorkspaceToolDescriptor {
    pub meta: &'static ToolMeta,
    pub surfaces: &'static [WorkspaceSurface],
    pub group: ToolGroup,
    pub worker_rule: Option<WorkerRule>,
    pub project_remote: bool,
    pub bind_local: fn() -> GuardedTool,
    pub validate: fn(serde_json::Value) -> Result<serde_json::Value, Denied>,
    /* private fields */
}
```

Public methods

```rust
pub fn supports(&self, surface: WorkspaceSurface) -> bool;
```

### WorkspaceRequest

Implements `Debug`.

```rust
pub struct WorkspaceRequest {
    pub name: &'static str,
    pub arguments: serde_json::Value,
}
```

### WorkspaceCommand

Implements `Debug`, `clap::Subcommand`.

```rust
pub enum WorkspaceCommand {
    Ls { args: LsArgs },
    Read { args: ReadArgs },
    Edit { args: EditCliArgs },
    Shell { args: ShellCliArgs },
    Search { args: SearchCliArgs },
}
```

Public methods

```rust
pub fn into_request(self) -> Result<WorkspaceRequest, serde_json::Error>;
```

### Tool contract (`tools::contract` re-exports)

```rust
pub type BoxCall<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionPlane { Workspace, Agent, Server }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessClass { Read, Write, Execute }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind { Text, Json }

#[derive(Debug, Clone, Copy)]
pub struct ToolMeta {
    pub id: &'static str,
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub summary: &'static str,
    pub input_schema: fn() -> serde_json::Value,
    pub output: OutputKind,
    pub access: AccessClass,
}

pub struct CallCtx<'a> { /* private fields */ }
impl<'a> CallCtx<'a> {
    pub fn with_workspace(guard: &'a WorkspaceGuard) -> Self;
    pub fn without_workspace() -> Self;
    pub fn workspace(&self) -> Result<&'a WorkspaceGuard, Denied>;
}

pub trait Tool<A = serde_json::Value>: Send + Sync {
    fn meta(&self) -> &ToolMeta;
    fn plane(&self) -> ExecutionPlane;
    fn call<'a>(&'a self, ctx: &'a CallCtx<'_>, args: A) -> BoxCall<'a, ToolResult>;
}

#[derive(Debug)]
pub struct Denied(/* private */);
impl Denied {
    pub fn new(reason: impl Into<String>) -> Self;
    pub fn into_result(self) -> ToolResult;
}

pub struct Decision(/* private */);
impl Decision { pub fn approved() -> Self; }

pub trait ApprovalPolicy<A, R>: Send + Sync {
    fn classify(&self, ctx: &CallCtx<'_>, call: &A) -> Result<R, Denied>;
}

pub trait Gate<A, R>: Send + Sync {
    fn prepare<'a>(&'a self, ctx: &'a CallCtx<'_>, raw: serde_json::Value) -> BoxCall<'a, Result<A, Denied>>;
    fn resolve<'a>(&'a self, ctx: &'a CallCtx<'_>, call: &'a A, need: &'a R) -> BoxCall<'a, Result<Decision, Denied>>;
    fn recheck<'a>(&'a self, ctx: &'a CallCtx<'_>, call: &'a A, need: &'a R, decision: &'a Decision) -> BoxCall<'a, Result<(), Denied>>;
}

pub struct Guarded<A, R> { /* private fields */ }
impl<A: Send + Sync + 'static, R: Send + Sync + 'static> Guarded<A, R> {
    pub fn new(
        inner: std::sync::Arc<dyn Tool<A>>,
        policy: std::sync::Arc<dyn ApprovalPolicy<A, R>>,
        gate: std::sync::Arc<dyn Gate<A, R>>,
        view: ToolMeta,
    ) -> Self;
    pub fn into_entry(self) -> GuardedTool;
}

pub struct GuardedTool(/* private */);

#[derive(Debug, PartialEq, Eq)]
pub enum RegistryError {
    WrongPlane { expected: ExecutionPlane, actual: ExecutionPlane },
    InvalidName(&'static str),
    Collision(&'static str),
}

pub struct Registry { /* private fields */ }
impl Registry {
    pub fn new(plane: ExecutionPlane, reserved_names: &[&str]) -> Self;
    pub fn register(&mut self, entry: GuardedTool) -> Result<(), RegistryError>;
    pub fn dispatch<'a>(&'a self, ctx: &'a CallCtx<'_>, name: &str, raw: serde_json::Value) -> BoxCall<'a, ToolResult>;
}
```

### ToolOutputLimits

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `serde::Serialize`, `serde::Deserialize`, `Default`.

```rust
pub struct ToolOutputLimits {
    pub read_max_bytes: usize,
    pub shell_max_bytes: usize,
    pub search_max_line_chars: usize,
    pub search_max_bytes: usize,
}
```

### ToolOutput

```rust
pub type ToolOutput = ToolResult;
```

### ScopeAccess

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(rename_all = "snake_case")]
pub enum ScopeAccess {
    Read,
    Write,
}
```

### GrantOrigin

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `Serialize`, `Deserialize`.

```rust
#[serde(rename_all = "snake_case")]
pub enum GrantOrigin {
    Parent,
    Project,
    Human,
    Lease,
}
```

### ScopeGrantSpec

Wire form of a `ScopeGrant`. `path` must be absolute and canonical on the receiving host.
Implements `Debug`, `Clone`, `Serialize`, `Deserialize`.

```rust
pub struct ScopeGrantSpec {
    pub grant_id: String,
    pub path: String,
    pub access: ScopeAccess,
    pub origin: GrantOrigin,
    pub task_id: String,
    pub ttl_secs: u64,
    pub max_uses: Option<u32>,
}
```

Public methods

```rust
pub fn to_grant(&self, now: Instant) -> anyhow::Result<ScopeGrant>;
```

### ScopeGrant

Implements `Debug`, `Clone`.

```rust
pub struct ScopeGrant {
    pub grant_id: String,
    pub path: PathBuf,
    pub access: ScopeAccess,
    pub origin: GrantOrigin,
    pub task_id: String,
    pub expires_at: Instant,
    pub max_uses: Option<u32>,
    pub uses: u32,
}
```

### ScopeSet

Implements `Debug`, `Clone`, `Default`.

```rust
pub struct ScopeSet { /* private fields */ }
```

Public methods

```rust
pub fn new() -> Self;
pub fn set_confined(&self); // one-way; call before building the guard
pub fn is_confined(&self) -> bool; // inherited from the parent
pub fn insert(&self, grant: ScopeGrant) -> anyhow::Result<()>;
pub fn sweep_expired(&self);
pub fn end_task(&self, task_id: &str);
pub fn active_grants(&self) -> Vec<ScopeGrant>;
pub fn allows(&self, canonical_path: &Path, access: ScopeAccess) -> bool;
pub fn is_subset(&self, path: &Path, access: ScopeAccess) -> bool;
pub fn attenuate(&self, sub_root: &Path) -> ScopeSet;
pub fn set_net_policy(&self, policy: NetPolicy);
pub fn net_policy(&self) -> NetPolicy;
pub fn grant_net(&self, grant: NetGrant) -> anyhow::Result<()>;
pub fn revoke_net(&self);
pub fn net_mode(&self, session_id: &str) -> NetMode;
pub fn net_remaining(&self, session_id: &str) -> Option<Duration>;
pub fn bind_net_session(&self, session_id: impl Into<String>);
pub fn current_net(&self) -> (NetMode, Option<Duration>);
pub fn set_podman_policy(&self, policy: PodmanPolicy);
pub fn grant_browser(&self, grant: BrowserGrant) -> anyhow::Result<()>;
pub fn revoke_browser(&self);
pub fn has_browser_grant(&self, session_id: &str) -> bool;
pub fn consume_browser_action(&self, session_id: &str) -> anyhow::Result<()>;
pub fn podman_policy(&self) -> PodmanPolicy;
pub fn set_git_policy(&self, policy: GitPolicy);
pub fn git_policy(&self) -> GitPolicy;
pub fn set_podman_limits(&self, limits: &PodmanLimits);
pub fn podman_limits(&self) -> PodmanLimits;
```

### WorkspaceGuard

Implements `Debug`, `Clone`.

```rust
pub struct WorkspaceGuard { /* private fields */ }
```

Public methods

```rust
pub fn new(root: PathBuf, allow_outside: bool) -> anyhow::Result<Self>;
pub fn with_scope(root: PathBuf, allow_outside: bool, scope: ScopeSet) -> anyhow::Result<Self>;
pub fn secret_policy(&self) -> &secrets::SecretPolicy;
pub fn is_secret_path(&self, path: &Path) -> bool;
pub fn check_not_secret(&self, canonical: &Path, raw: &str) -> anyhow::Result<()>;
pub fn scope(&self) -> &ScopeSet;
pub fn has_active_grants(&self) -> bool;
pub fn can_delegate(&self, canonical_path: &Path, access: ScopeAccess) -> bool;
pub fn root(&self) -> &Path;
pub fn allow_outside(&self) -> bool;
pub fn confined(&self) -> bool;
pub fn confined_child(&self, root: &Path) -> anyhow::Result<Self>;
pub fn resolve_existing(&self, raw: &str) -> anyhow::Result<PathBuf>;
pub fn resolve_existing_with(&self, raw: &str, consume: bool) -> anyhow::Result<PathBuf>;
pub fn resolve_for_write(&self, raw: &str) -> anyhow::Result<PathBuf>;
pub fn resolve_for_write_with(&self, raw: &str, consume: bool) -> anyhow::Result<PathBuf>;
pub fn resolve_for_skill_write(&self, raw: &str) -> anyhow::Result<PathBuf>;
pub fn display_rel(&self, abs: &Path) -> String;
pub fn ensure_within_root(&self, path: &Path) -> anyhow::Result<()>;
pub fn ensure_within_scope(&self, path: &Path, access: ScopeAccess) -> anyhow::Result<()>;
```

### ToolResult

Implements `Debug`, `Clone`, `serde::Serialize`, `serde::Deserialize`.

```rust
pub struct ToolResult {
    pub output: String,
    pub is_error: bool,
}
```

Public methods

```rust
pub fn ok(output: impl Into<String>) -> Self;
pub fn err(output: impl Into<String>) -> Self;
```

### ContentHasher

Implements `Debug`, `Clone`, `Default`.

```rust
pub struct ContentHasher { /* private fields */ }
```

Public methods

```rust
pub fn new() -> Self;
pub fn update(&mut self, bytes: &[u8]);
pub fn finish(self) -> String;
```

Public submodules [ls](#toolsls), [read](#toolsread), [edit](#toolsedit), [search](#toolssearch), [ignore](#toolsignore), [secrets](#toolssecrets), [shell](#toolsshell), [toolset](#toolstoolset), [container](#toolscontainer), [browser](#toolsbrowser), [web](#toolsweb), [web::fetch](#toolswebfetch), [web::search](#toolswebsearch), [web::html](#toolswebhtml), [web::ssrf](#toolswebssrf), [web::egress_proxy](#toolswebegress_proxy).

## tools::ls

Lists a file or a directory under the guard, with directories first. The depth, entry count, hidden-file and ignore controls are in the MCP schema. Path/permission failures return errors and capped listings describe truncation.

[Source](src/tools/ls.rs)

Related types in this crate include [`WorkspaceGuard`](#workspaceguard).

Free functions

```rust
pub fn run_ls(guard: &WorkspaceGuard, args: LsArgs) -> anyhow::Result<String>;
```

### LsArgs

Implements `Debug`, `Clone`, `Default`, `clap::Args`, `serde::Deserialize`, `serde::Serialize`, `schemars::JsonSchema`. Unknown fields are rejected and `None` fields are omitted when serialized. Only `path` (positional) is a CLI argument; the other fields are MCP-only.

```rust
pub struct LsArgs {
    pub path: Option<String>,
    pub depth: Option<usize>,
    pub show_hidden: Option<bool>,
    pub max_entries: Option<usize>,
    pub respect_ignore: Option<bool>,
}
```

## tools::read

`run_read` rejects secret files and reports BOM, line-ending and final-newline state alongside a content hash. Both readers reject binary and unsupported non-UTF-8 content including UTF-16/32 BOMs. `read_raw_slice` accepts an optional 1-based line and line count, caps returned text at 256 KiB and requires callers handling untrusted paths to check secret policy independently. Guard, file and encoding failures return errors.

[Source](src/tools/read.rs)

Related types in this crate include [`WorkspaceGuard`](#workspaceguard).

Free functions

```rust
pub fn run_read(guard: &WorkspaceGuard, args: ReadArgs) -> anyhow::Result<String>;
pub fn read_raw_slice(
    guard: &WorkspaceGuard,
    path: &str,
    line: Option<usize>,
    limit: Option<usize>,
) -> anyhow::Result<String>;
```

### ReadArgs

Implements `Debug`, `Clone`, `Default`, `clap::Args`, `serde::Deserialize`, `serde::Serialize`, `schemars::JsonSchema`. Unknown fields are rejected and `None` fields are omitted when serialized.

```rust
pub struct ReadArgs {
    pub path: String,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    pub max_line_chars: Option<usize>,
}
```

## tools::edit

Edit supports single, sequential multi-edit and full overwrite modes. All replacements must succeed before committing. Missing targets require create/overwrite semantics, and an expected hash requires an existing match. Ambiguous replacement without `replace_all`, absent matches, no-ops, binary/non-UTF-8 data, protected paths and I/O errors fail. A successful write preserves existing permissions where applicable and uses a synced temp file plus rename. Edits understand CRLF and return a hash, byte delta and bounded diff. The skill-specific entry points require explicit human approval from the caller and retain scope and secret policy checks.

[Source](src/tools/edit.rs)

Related types in this crate include [`WorkspaceGuard`](#workspaceguard).

Free functions

```rust
pub fn write_atomic(guard: &WorkspaceGuard, path: &str, content: &str) -> anyhow::Result<PathBuf>;
pub fn write_atomic_skill(
    guard: &WorkspaceGuard,
    path: &str,
    content: &str,
) -> anyhow::Result<PathBuf>;
pub fn run_edit(guard: &WorkspaceGuard, args: EditArgs) -> anyhow::Result<String>;
pub fn run_edit_skill(guard: &WorkspaceGuard, args: EditArgs) -> anyhow::Result<String>;
```

### TextEdit

Implements `Debug`, `Clone`, `serde::Deserialize`, `serde::Serialize`, `schemars::JsonSchema`. Unknown fields are rejected.

```rust
pub struct TextEdit {
    pub old_text: String,
    pub new_text: String,
    pub replace_all: Option<bool>,
}
```

### EditArgs

Implements `Debug`, `Clone`, `Default`, `serde::Deserialize`, `serde::Serialize`, `schemars::JsonSchema`. Unknown fields are rejected; empty `old_text`/`new_text` and `None` options are omitted when serialized.

```rust
pub struct EditArgs {
    pub path: String,
    #[serde(default)]
    pub old_text: String,
    #[serde(default)]
    pub new_text: String,
    pub replace_all: Option<bool>,
    pub create_if_missing: Option<bool>,
    pub overwrite: Option<bool>,
    pub content: Option<String>,
    pub expected_hash: Option<String>,
    pub edits: Option<Vec<TextEdit>>,
}
```

### EditCliArgs

Implements `Debug`, `Clone`, `clap::Args`. CLI form of `edit`: `<path> --old <text> --new <text>`.

```rust
pub struct EditCliArgs {
    pub path: String,
    pub old_text: String,
    pub new_text: String,
}

impl EditCliArgs {
    /// Sets `create_if_missing = Some(true)`; every other optional field stays `None`.
    pub fn into_args(self) -> EditArgs;
}
```

## tools::search

Searches plain text (case-insensitive by default), a mini regex, paths by glob or a combination. Search skips secret files, binary files and large files, and caps output and context. Invalid patterns or path/scope errors are returned. `MiniRegex` compiles to a bounded Thompson NFA.

[Source](src/tools/search.rs)

Related types in this crate include [`WorkspaceGuard`](#workspaceguard).

Free functions

```rust
pub fn run_search(guard: &WorkspaceGuard, args: SearchArgs) -> anyhow::Result<String>;
```

### SearchArgs

Implements `Debug`, `Clone`, `Default`, `serde::Deserialize`, `serde::Serialize`, `schemars::JsonSchema`. Unknown fields are rejected and `None` fields are omitted when serialized.

```rust
pub struct SearchArgs {
    pub query: Option<String>,
    pub glob: Option<String>,
    pub path: Option<String>,
    pub case_sensitive: Option<bool>,
    pub regex: Option<bool>,
    pub context_lines: Option<usize>,
    pub files_only: Option<bool>,
    pub max_results: Option<usize>,
    pub respect_ignore: Option<bool>,
}
```

### SearchCliArgs

Implements `Debug`, `Clone`, `clap::Args`. CLI form of `search`: `--query`, `--glob`, `--path`, `--case-sensitive`, `--max-results`, `--regex`, `-C`/`--context`, `--files-only`.

```rust
pub struct SearchCliArgs {
    pub query: Option<String>,
    pub glob: Option<String>,
    pub path: Option<String>,
    pub case_sensitive: bool,
    pub max_results: Option<usize>,
    pub regex: bool,
    pub context_lines: Option<usize>,
    pub files_only: bool,
}

impl SearchCliArgs {
    /// Sends explicit `Some(bool)` for the three flags and leaves `respect_ignore` unset.
    pub fn into_args(self) -> SearchArgs;
}
```

### MiniRegex

Implements `Debug`, `Clone`.

```rust
pub struct MiniRegex { /* private fields */ }
```

Public methods

```rust
pub fn compile(pattern: &str, case_sensitive: bool) -> anyhow::Result<Self>;
pub fn is_match(&self, text: &str) -> bool;
```

## tools::ignore

Combines workspace-root ignore rules and default ignored directories when enabled. The glob matcher handles star, double star and question mark with path-aware matching.

[Source](src/tools/ignore.rs)

Public constants

```rust
pub const DEFAULT_IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "__pycache__",
    ".venv",
    ".hg",
    ".svn",
];
```

Free functions

```rust
pub fn glob_match(pattern: &str, text: &str) -> bool;
```

### IgnoreMatcher

Implements `Debug`, `Clone`.

```rust
pub struct IgnoreMatcher { /* private fields */ }
```

Public methods

```rust
pub fn from_root(root: &Path, respect_ignore: bool) -> Self;
pub fn respect_ignore(&self) -> bool;
pub fn is_ignored(&self, rel_path: &Path, is_dir: bool) -> bool;
```

## tools::secrets

Built-in patterns plus additive repo policy and host policy determine secret paths. Repo policy cannot grant exceptions. The host policy may allow configured exceptions. Match operations take the workspace root and target path. Masking inside bwrap covers secret files and directories. The policy files themselves are write protected through the guard.

[Source](src/tools/secrets.rs)

Public constants

```rust
pub const PROJECT_SECRETS_REL: &str = ".mini_harness/secrets.json";
pub const DEFAULT_SECRET_PATTERNS: &[&str] = &[
    ".env",
    ".env.*",
    "*.pem",
    "*.key",
    ".credentials.json",
    "serve.toml",
    "admin.token",
    "ctl.token",
    "tg_bot.token",
    "**/accounts/**",
];
```

Free functions

```rust
pub fn is_protected_secret_policy_path(path: &Path) -> bool;
```

### SecretPolicy

Implements `Debug`, `Clone`, `Default`.

```rust
pub struct SecretPolicy { /* private fields */ }
```

Public methods

```rust
pub fn defaults_only() -> Self;
pub fn load_for_workspace(workspace_root: &Path) -> Self;
pub fn is_secret(&self, workspace_root: &Path, path: &Path) -> bool;
pub fn matched_pattern(&self, workspace_root: &Path, path: &Path) -> Option<&str>;
```

## tools::shell

Confined callers cannot disable sandboxing. A `guard.confined()` shell also requires bwrap, gets a cleared environment and no rtk wrapping, and `TerminalManager::create` refuses it. `resolve_worktree_git_dirs` returns the private gitdir and common `.git` only for a worktree registered by the main repository and not overlapping the workspace, otherwise nothing. On Linux `bwrap_caps` caches probes. Elsewhere both capability fields are false. With bwrap, path masks follow the runtime/workspace mounts and a confined network-enabled launch requires supported user networking. The ordinary env-only fallback has host filesystem visibility. Interactive confinement, an active path grant or confined network access requires bwrap. Interactive builders return `None` if they cannot prepare the confined PTY command. The CLI's `--allow-outside-workspace` controls escape permission at session or worker startup. See [tool internals](src/tools/ARCH.md).

Buffered output is capped per stream. Streaming uses `mpsc::Sender<ShellChunk>` and `watch::Receiver<bool>`, sends without awaiting backpressure and reports dropped output through gaps and exit counters. Cancellation and timeout stop the streaming child and are represented in `StreamedExit`. The buffered runner returns a timeout error. Both can error on invalid arguments or cwd, denied sandbox configuration, spawn or pipe/wait failures. Terminal IDs returned by `create` are local to that manager. An unknown/released ID errors.

[Source](src/tools/shell.rs)

Related types in this crate include [`WorkspaceGuard`](#workspaceguard).

Free functions

```rust
pub fn rtk_enabled() -> bool;
pub fn set_rtk_enabled(enabled: bool);
pub fn resolve_rtk_binary() -> Option<PathBuf>;
pub fn maybe_wrap_with_rtk(command: &str, rtk_bin: Option<&Path>) -> String;
pub async fn run_shell(guard: &WorkspaceGuard, args: ShellArgs) -> anyhow::Result<String>;
pub async fn run_shell_streaming(
    guard: &WorkspaceGuard,
    args: ShellArgs,
    sink: tokio::sync::mpsc::Sender<ShellChunk>,
    mut cancel: watch::Receiver<bool>,
    chunk_bytes: usize,
    max_bytes: u64,
) -> anyhow::Result<StreamedExit>;
pub fn resolve_worktree_git_dirs(workspace_root: &Path) -> Vec<PathBuf>;
pub fn confined_workspace_args(
    guard: &WorkspaceGuard,
    writable: bool,
) -> anyhow::Result<Vec<OsString>>;
pub async fn build_interactive_shell_command(
    guard: &WorkspaceGuard,
) -> Option<(Command, &'static str)>;
#[cfg(target_os = "linux")]
pub async fn bwrap_caps() -> BwrapCaps;
#[cfg(not(target_os = "linux"))]
pub async fn bwrap_caps() -> BwrapCaps;
```

### BwrapCaps

Implements `Debug`, `Clone`, `Copy`, `Default`.

```rust
pub struct BwrapCaps {
    pub available: bool,
    pub unshare_net: bool,
}
```

### ShellArgs

Implements `Debug`, `Clone`, `Default`, `serde::Deserialize`, `serde::Serialize`, `schemars::JsonSchema`. Unknown fields are rejected and `None` fields are omitted when serialized.

```rust
pub struct ShellArgs {
    pub command: String,
    pub cwd: Option<String>,
    pub timeout_ms: Option<u64>,
    pub max_output: Option<usize>,
    pub sandbox: Option<bool>,
}
```

### ShellCliArgs

Implements `Debug`, `Clone`, `clap::Args`. CLI form of `shell`: `<COMMAND>... [--timeout-secs <n>]`.

```rust
pub struct ShellCliArgs {
    pub command: Vec<String>,
    pub timeout_secs: Option<u64>,
}

impl ShellCliArgs {
    /// Joins `command` with single spaces and sets `timeout_ms = timeout_secs * 1000`
    /// (saturating); `cwd`, `max_output` and `sandbox` stay `None`.
    pub fn into_args(self) -> ShellArgs;
}
```

### ShellStream

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`.

```rust
pub enum ShellStream {
    Stdout,
    Stderr,
}
```

Public methods

```rust
pub fn as_str(self) -> &'static str;
```

### ShellChunk

Implements `Debug`, `Clone`, `PartialEq`, `Eq`.

```rust
pub enum ShellChunk {
    Data(ShellStream, Vec<u8>),
    Gap(u64),
}
```

### StreamedExit

Implements `Debug`, `Clone`, `PartialEq`, `Eq`.

```rust
pub struct StreamedExit {
    pub exit_code: Option<i32>,
    pub summary: String,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
    pub sandbox: &'static str,
    pub total_bytes: u64,
    pub dropped_bytes: u64,
}
```

### TerminalExitStatus

Implements `Debug`, `Clone`, `serde::Serialize`, `serde::Deserialize`.

```rust
#[serde(rename_all = "camelCase")]
pub struct TerminalExitStatus {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
}
```

### TerminalOutputData

Implements `Debug`, `Clone`, `serde::Serialize`.

```rust
#[serde(rename_all = "camelCase")]
pub struct TerminalOutputData {
    pub output: String,
    pub truncated: bool,
    pub exit_status: Option<TerminalExitStatus>,
}
```

### TerminalManager

```rust
pub struct TerminalManager { /* private fields */ }
```

Public methods

```rust
pub fn new(guard: WorkspaceGuard) -> Self;
pub async fn create(
    &self,
    command: String,
    args: Vec<String>,
    cwd: Option<String>,
    env: Vec<(String, String)>,
    output_byte_limit: Option<usize>,
) -> anyhow::Result<String>;
pub async fn output(&self, terminal_id: &str) -> anyhow::Result<TerminalOutputData>;
pub async fn wait_for_exit(&self, terminal_id: &str) -> anyhow::Result<TerminalExitStatus>;
pub async fn kill(&self, terminal_id: &str) -> anyhow::Result<()>;
pub async fn release(&self, terminal_id: &str) -> anyhow::Result<()>;
```

## tools::toolset

Re-exported from `tools`. The root CLI uses `--toolset <read-only|worker|cli|interactive|all>` and `--tools <spec>`. The spec accepts comma-separated tools, toolsets and `@group` names. Invalid/unknown inputs fail. Telegram is explicitly opt-in via `@telegram` and is outside presets. Group and set names use kebab-case. See [CLI guide](../../src/agent_help.rs).

[Source](src/tools/toolset.rs)

Public constants

```rust
pub const SCOPE_REQUEST_TOOL: &str = "scope_request";
pub const DESIGN_REVIEW_TOOL: &str = "design_review";
pub const DESIGN_EDIT_TOOL: &str = "design_edit";
pub const SKILL_READ_TOOL: &str = "skill_read";
```

Free functions

```rust
pub fn canonicalize_harness_tools(names: &[String]) -> anyhow::Result<Vec<String>>;
pub fn parse_tool_spec(spec: &str) -> anyhow::Result<Vec<String>>;
pub fn parse_harness_tool_spec(spec: &str) -> anyhow::Result<Vec<String>>;
pub fn intersect_tools(base: &[String], allowed: &[String]) -> Vec<String>;
```

### ToolGroup

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `Hash`, `PartialOrd`, `Ord`, `serde::Serialize`, `serde::Deserialize`, `fmt::Display`.

```rust
#[serde(rename_all = "kebab-case")]
pub enum ToolGroup {
    WorkspaceRead,
    WorkspaceWrite,
    Exec,
    Subagent,
    Fleet,
    Admin,
    DesignReview,
    DesignEdit,
    Telegram,
}
```

Public methods

```rust
pub fn as_str(self) -> &'static str;
pub fn parse(s: &str) -> Option<Self>;
pub fn tools(self) -> &'static [&'static str];
```

### Toolset

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `Hash`, `clap::ValueEnum`, `serde::Serialize`, `serde::Deserialize`, `fmt::Display`.

```rust
#[serde(rename_all = "kebab-case")]
pub enum Toolset {
    Worker,
    Admin,
    Cli,
    Interactive,
    ReadOnly,
    All,
    #[value(skip)]
    DesignReview,
    #[value(skip)]
    DesignEdit,
}
```

Public methods

```rust
pub fn as_str(self) -> &'static str;
pub fn parse(s: &str) -> Option<Self>;
pub fn groups(self) -> &'static [ToolGroup];
pub fn tool_names(self) -> Vec<&'static str>;
pub fn design_tool(self) -> Option<&'static str>;
pub fn harness_tools(self) -> Vec<String>;
```

## tools::container

Image references must be fully qualified and allowed by registry policy. Arguments, environment and workdir are validated. Mount validation rejects protected roots, unsafe mount paths and a workspace root that has changed since it was opened. Runtime requires rootless Podman with cgroup v2, configured limits and a non-root user. Project policy, invalid requests, spawn/runtime failures and timeout can return errors. The agent adapter handles any required approval before calling core. Network is attached only when requested and permitted by `NetMode`.

The agent's MCP `container_run` schema requires a string `image` and an array `argv` of 1–64 strings. Optional properties are `workdir: string`, `env: object` (string values), `timeout_secs: integer ≥0` (default 300, zero requests unlimited subject to policy), and `want_net: boolean` (false). Additional properties are forbidden. See [agent schema](../harness-agent/src/tools/container.rs).

[Source](src/tools/container.rs)

Related types in this crate include [`NetMode`](#netmode), [`PodmanLimits`](#podmanlimits), [`WorkspaceGuard`](#workspaceguard).

Free functions

```rust
pub fn validate_image(image: &str, allowed_registries: &[String]) -> anyhow::Result<()>;
pub fn validate_container_env(env: &BTreeMap<String, String>) -> anyhow::Result<()>;
pub fn validate_mount_workspace(guard: &WorkspaceGuard) -> anyhow::Result<PathBuf>;
pub fn build_podman_argv(
    req: &ContainerRunRequest,
    ws: &Path,
    net_mode: NetMode,
    limits: &PodmanLimits,
    project_id: &str,
    container_name: &str,
) -> anyhow::Result<Vec<String>>;
pub async fn run_container(
    guard: &WorkspaceGuard,
    req: ContainerRunRequest,
    net_mode: NetMode,
    limits: &PodmanLimits,
    project_id: &str,
) -> anyhow::Result<String>;
```

### ContainerRunRequest

Implements `Debug`, `Clone`, `Deserialize`.

```rust
#[serde(deny_unknown_fields)]
pub struct ContainerRunRequest {
    pub image: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u32,
    #[serde(default)]
    pub want_net: bool,
}
```

## tools::browser

A Unix browser session requires a digest-pinned image and a live browser grant for its session ID. Core drives a rootless Podman driver through a private Unix socket/proxy. Action argument, grant, driver protocol, timeout and media validation failures return errors. Opening starts the driver on demand. Most actions require an open page and consume one grant action. Closing and idle expiry clean up the driver. Challenge state blocks click and type. Text is returned as untrusted data, and image entries carry a media type with bytes.

The agent's MCP `browser` schema requires `action` with the snake-case [BrowserAction](#browseraction) values. Optional strings are `url`, `ref_id`, `text`. Optional booleans are `submit`, `full_page`. Integers are `x` (0–1280), `y` (0–4000), `dy`, `seconds` (1–10), `fps` (1–2) and `max_chars` (1–20000). Additional properties are forbidden. See [agent schema](../harness-agent/src/tools/browser.rs).

[Source](src/tools/browser.rs)

Related types in this crate include [`ScopeSet`](#scopeset).

Public constants

```rust
pub const BROWSER_CALL_TIMEOUT: Duration = Duration::from_secs(30);
pub const BROWSER_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
pub const BROWSER_MAX_AGE: Duration = Duration::from_secs(900);
```

Free functions

```rust
pub fn build_browser_podman_argv(
    socket_path: &Path,
    image: &str,
    container_name: &str,
) -> anyhow::Result<Vec<String>>;
```

### BrowserAction

Implements `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `Deserialize`.

```rust
#[serde(rename_all = "snake_case")]
pub enum BrowserAction {
    Open,
    Click,
    Type,
    Scroll,
    Back,
    Screenshot,
    RecordClip,
    Dom,
    Close,
}
```

### BrowserArgs

Implements `Debug`, `Clone`, `Deserialize`.

```rust
#[serde(deny_unknown_fields)]
pub struct BrowserArgs {
    pub action: BrowserAction,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub ref_id: Option<String>,
    #[serde(default)]
    pub x: Option<u32>,
    #[serde(default)]
    pub y: Option<u32>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub submit: Option<bool>,
    #[serde(default)]
    pub dy: Option<i64>,
    #[serde(default)]
    pub full_page: Option<bool>,
    #[serde(default)]
    pub seconds: Option<u32>,
    #[serde(default)]
    pub fps: Option<u32>,
    #[serde(default)]
    pub max_chars: Option<usize>,
}
```

### BrowserOutput

Implements `Debug`, `Clone`, `Default`.

```rust
pub struct BrowserOutput {
    pub text: String,
    pub images: Vec<(String, Vec<u8>)>,
}
```

### BrowserSession

```rust
pub struct BrowserSession { /* private fields */ }
```

Public methods

```rust
pub fn new(scope: ScopeSet, session_id: String, image: String) -> anyhow::Result<Self>;
pub fn is_running(&self) -> bool;
pub fn close(&mut self);
pub fn expire_if_idle(&mut self);
pub async fn call(&mut self, args: BrowserArgs) -> anyhow::Result<BrowserOutput>;
```

## tools::web

Re-exports [web_fetch](#toolswebfetch) and [web_search](#toolswebsearch). Both return bounded, redacted, escaped `<data>` output. The agent MCP adapter checks project network policy and declares `web_fetch` with required `url: string` and optional `max_chars: integer 1..100000`, and `web_search` with required `query: string` and optional `max_results: integer 1..10`. Both schemas forbid additional properties. Core fetch accepts public HTTPS on port 443. See [agent schemas](../harness-agent/src/tools/web.rs).

[Source](src/tools/web.rs)

Public constants

```rust
pub const WEB_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const WEB_TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
pub const WEB_MAX_REDIRECTS: u8 = 3;
pub const WEB_MAX_CHARS_DEFAULT: usize = 20_000;
pub const WEB_MAX_CHARS_CAP: usize = 100_000;
pub const WEB_MAX_RESULTS_CAP: u8 = 10;
```

## tools::web::fetch

HTTPS-only, public port 443, with address pinning and redirect revalidation. Returns rendered text or an unsupported-content-type marker, with HTTP status in the data envelope. Errors include rejected URL/redirect/DNS, timeout/transport, excessive body, compression and detected challenges.

[Source](src/tools/web/fetch.rs)

Free functions

```rust
pub async fn web_fetch(url: &str, max_chars: Option<usize>) -> anyhow::Result<String>;
```

## tools::web::search

Uses the operator's `MINI_HARNESS_SEARXNG_URL` when configured or DuckDuckGo otherwise. The query must be nonempty and bounded, and secret-looking input is rejected. Returns errors on provider, response parse, challenge or timeout failure.

[Source](src/tools/web/search.rs)

Public constants

```rust
pub const SEARXNG_URL_ENV: &str = "MINI_HARNESS_SEARXNG_URL";
```

Free functions

```rust
pub async fn web_search(query: &str, max_results: Option<u8>) -> anyhow::Result<String>;
```

## tools::web::html

Converts HTML to readable text and resolves relative links with an optional [Url](#url) base. Challenge detection reports a recognized provider or `None`. The HTML extraction does not execute JavaScript.

[Source](src/tools/web/html.rs)

Related types in this crate include [`Url`](#url).

Free functions

```rust
pub fn html_to_text(html: &str, base: Option<&Url>) -> Extracted;
pub fn detect_challenge_text(title: &str, body: &str) -> Option<&'static str>;
```

### Extracted

Implements `Debug`, `Clone`, `Default`, `PartialEq`, `Eq`.

```rust
pub struct Extracted {
    pub title: String,
    pub text: String,
}
```

## tools::web::ssrf

Public URL validation rejects non-HTTPS schemes, ports other than 443, userinfo, disallowed hosts and secret-bearing input. The resolver rejects the whole result if any returned IP is forbidden and pins one accepted address. Typed rejections implement `Display` and `Error` without returning the raw URL.

[Source](src/tools/web/ssrf.rs)

Related types in this crate include [`Url`](#url).

Free functions

```rust
pub fn forbidden_ip(ip: IpAddr) -> Option<&'static str>;
pub fn validate_public_host(host: &str) -> Result<String, UrlRejection>;
pub fn validate_public_web_url(raw: &str) -> Result<Url, UrlRejection>;
pub async fn resolve_pinned(url: &Url) -> Result<PinnedTarget, UrlRejection>;
```

### UrlRejection

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `fmt::Display`, `std::error::Error`.

```rust
pub enum UrlRejection {
    Scheme,
    Userinfo,
    Port(u16),
    TooLong,
    Malformed,
    HostName(&'static str),
    ForbiddenIp(IpAddr, &'static str),
    DnsFailed,
    NoAddrs,
    OutboundSecret,
    Challenge(&'static str),
}
```

### PinnedTarget

Implements `Debug`, `Clone`, `PartialEq`, `Eq`.

```rust
pub struct PinnedTarget {
    pub url: Url,
    pub sni_host: String,
    pub addr: SocketAddr,
}
```

## tools::web::egress_proxy

`EgressProxyHandle` is exported only on Unix. Start in a Tokio runtime with an unused socket path. Start errors include bind or permissions failure. The server uses CONNECT on port 443, with optional port 80. It refuses untrusted peer credentials and forbidden destinations and enforces concurrent connection, byte and idle budgets. Dropping the handle aborts proxy work and removes the socket.

[Source](src/tools/web/egress_proxy.rs)

Public constants

```rust
pub const EGRESS_MAX_CONNECTIONS: usize = 64;
pub const EGRESS_SESSION_BYTES: u64 = 300 * 1024 * 1024;
pub const EGRESS_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
```

### EgressProxyOptions

Implements `Debug`, `Clone`, `Default`.

```rust
pub struct EgressProxyOptions {
    /// Also permit `CONNECT host:80`.
    pub allow_port_80: bool,
    pub max_connections: usize,
    /// Both directions of every connection of the session together.
    pub max_bytes: u64,
    pub idle_timeout: Duration,
}
```

### EgressProxyHandle

Available on Unix via the public re-export.

Implements `Drop`.

```rust
pub struct EgressProxyHandle { /* private fields */ }
```

Public methods

```rust
pub fn start(socket: &Path, options: EgressProxyOptions) -> anyhow::Result<Self>;
pub fn socket_path(&self) -> &Path;
pub fn bytes_used(&self) -> u64;
```

## update

Construct the manifest with `from_bytes` and pass those same exact bytes to `verify`. The signature authenticates the supplied bytes and `verify` applies the policy to the receiver. Manifest parsing caps input at 64 KiB and 64 artifacts. Invalid/missing signatures, timestamps, expiry, creation too far in the future, disallowed equal/lower versions, unsatisfied `min_from`, unknown targets and corrupt metadata fail. `verify_artifact_bytes` independently checks signed size and SHA-256. A signature may use base64 or 128 hex characters. Zero-valued compiled key slots are ignored, and the checked-in slots currently leave the usable set empty. `Version` implements ordering for numeric dotted versions with optional pre-release text. Validate before calling `compare_versions`, which treats invalid inputs as equal.

[Source](src/update.rs)

Public constants

```rust
pub const UPDATE_PUBKEYS: [[u8; 32]; 2] = [[0u8; 32]; 2];
pub const UPDATE_MANIFEST_MAX_BYTES: usize = 64 * 1024;
pub const UPDATE_CLOCK_SKEW_SECS: u64 = 5 * 60;
```

Free functions

```rust
pub fn sign_manifest_bytes(pkcs8: &[u8], manifest_bytes: &[u8]) -> anyhow::Result<String>;
pub fn verify_manifest_signature(
    manifest_bytes: &[u8],
    signature: &str,
    pubkeys: &[[u8; 32]],
) -> anyhow::Result<()>;
pub fn decode_signature(raw: &str) -> Option<Vec<u8>>;
pub fn configured_pubkeys() -> Vec<[u8; 32]>;
pub fn verify_artifact_bytes(bytes: &[u8], artifact: &UpdateArtifact) -> anyhow::Result<()>;
pub fn sha256_hex(bytes: &[u8]) -> String;
pub fn parse_version(raw: &str) -> Option<Version>;
pub fn compare_versions(a: &str, b: &str) -> Ordering;
```

### UpdateArtifact

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`, `PartialEq`, `Eq`.

```rust
pub struct UpdateArtifact {
    pub target: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}
```

### UpdateManifest

Implements `Debug`, `Clone`, `Serialize`, `Deserialize`, `PartialEq`, `Eq`.

```rust
pub struct UpdateManifest {
    pub version: String,
    pub channel: String,
    pub created: u64,
    pub expires: u64,
    #[serde(default)]
    pub min_from: Option<String>,
    #[serde(default)]
    pub allow_downgrade: bool,
    #[serde(default)]
    pub artifacts: Vec<UpdateArtifact>,
}
```

Public methods

```rust
pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self>;
pub fn verify(
    &self,
    signed_bytes: &[u8],
    signature: &str,
    pubkeys: &[[u8; 32]],
    current_version: &str,
    target: &str,
    now_unix: u64,
) -> anyhow::Result<UpdateArtifact>;
pub fn check_policy(&self, current_version: &str, now_unix: u64) -> anyhow::Result<()>;
```

### Version

Implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Ord`, `PartialOrd`.

```rust
pub struct Version { /* private fields */ }
```
