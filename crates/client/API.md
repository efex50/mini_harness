<!-- synced_at: HEAD_AFTER_COMMIT -->
# Client API

Rust paths are relative to `client`. Signatures list public fields and variants and show inherent methods under their owning type. Imports, private fields, and bodies are omitted. Fallible operations use `anyhow::Result` unless the signature specifies a different result. Async bridges and executors use Tokio. Conditional platform behavior is called out with the relevant module. Internal and test helpers are outside this contract.

## Re-exports

- `accounts`, `acp`, `backends`, `config`, `fleet`, `history`, `mcp`, `settings`, and `tools` are → [`crates/harness-agent/API.md`](../harness-agent/API.md) re-exports.
- `permission`, `rpc`, and `tls` come from [harness-core](../harness-core/API.md). `resolve_allowed_tools` also has the crate-root path.
- `repl::OutputFilter` re-exports the [session type](#outputfilter). `diag::Diag` re-exports → [`crates/harness-diag/API.md#Diag`](../harness-diag/API.md#struct-diag-clone).

## admin_http

`AdminSecret` derives `Clone`, `PartialEq`, `Eq`, implements redacted `Debug` and `Display`, and clears its owned string on `Drop`. `as_str` exposes the bearer to the caller. `new` trims and rejects empty values or interior whitespace/control characters. An auth file takes precedence over the environment token and is unlinked even after a failed read. Safe IDs match `[A-Za-z0-9_-]{1,128}`. `CreateTokenResponse` and `ProvisionClaimResult` have redacted `Debug`. The latter clears its command on drop. Keep returned credentials and claimed install commands out of logs.

`AdminHttpClient` is cloneable with redacted `Debug`. It uses Bearer authentication, a 10 s default timeout, and HTTP(S) with an optional base path. Construction rejects invalid URLs, queries and TLS-only options for HTTP. Calls propagate DNS, transport, timeout, response size and JSON errors. Non-2xx statuses return redacted `anyhow::Error`. List methods decode the corresponding response array and generally use an empty list if its key is absent.

| Async method | HTTP contract |
|---|---|
| `list_workers`, `worker_control` | `GET /api/workers`; `POST /api/workers/{worker_id}/{approve,reject,freeze,unfreeze,revoke}` or `POST /api/workers/{worker_id}/control` with `{action}` for drain, undrain, restart, shutdown, update. Worker IDs use the shared fleet validator. |
| `list_approvals`, `decide_approval` | `GET /api/approvals`; `POST /api/approvals/{id}` with `{allow}`. An `apr_` ID uses `POST /api/agent/approve` with `{req_id,allow}`. |
| `list_recordings`, `fetch_recording` | `GET /api/recordings`; `GET /api/recordings/{id}` returns bytes with a 16 MiB cap. |
| `list_tokens`, `create_token`, `token_action` | `GET /api/tokens`; `POST /api/tokens` with `CreateTokenRequest` and a nonempty name; `POST /api/tokens/{id}/{action}` for freeze, unfreeze, revoke or renew. The creation response may carry a one-time secret. |
| `list_connections`, `disconnect_connection` | `GET /api/connections`; `POST /api/connections/{conn_id}/disconnect`. |
| `list_provisions`, `approve_provision`, `deny_provision`, `claim_provision` | `GET /api/provision`; `POST /api/provision/{id}/{approve,deny,claim}`. Claim requires a usable install command in the response. |
| `accounts_usage` | `GET /api/accounts[?refresh=1]`. Read-only. |
| `list_pairings`, `approve_pairing`, `deny_pairing` | `GET /api/pairings`; `POST /api/pairings/{id}/approve` with `pair_code` and optional `expected_fingerprint` and `approved_tags`; `POST /api/pairings/{id}/deny`. Invalid codes and server authorization or pairing verification failures return errors. |
| `main_config`, `set_main_mode` | `GET /api/main/config`; `PUT /api/main/mode` with `{mode,confirm?}`. Modes are `ask`, `auto-safe`, `auto-all`, `full-auto`; the last two require matching confirmation. |
| `list_schedules`, `cancel_schedule` | `GET /api/main/schedules`; `DELETE /api/main/schedules/{id}`. |
| `query_audit` | `GET /api/audit?limit=N[&action=PREFIX][&outcome=OUTCOME]`. Limit clamps to 1–500; nonempty outcome must be `ok`, `error` or `denied`. |

Types from dependencies → [`crates/harness-core/API.md#TlsClientOptions`](../harness-core/API.md#tlsclientoptions).

```rust
pub const ADMIN_AUTH_FILE_ENV: &str = "MINI_HARNESS_ADMIN_AUTH_FILE";
pub const ADMIN_TOKEN_ENV: &str = "MINI_HARNESS_ADMIN_TOKEN";
pub const DEFAULT_ADMIN_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_RECORDING_BYTES: usize = 16 * 1024 * 1024;
```

### AdminSecret

```rust
#[derive(Clone, PartialEq, Eq)]
pub struct AdminSecret { /* private fields */ }

impl AdminSecret {
    pub fn new(raw: impl Into<String>) -> anyhow::Result<Self>;
    pub fn as_str(&self) -> &str;
}

pub fn validate_safe_id(id: &str, label: &str) -> anyhow::Result<()>;
pub fn consume_auth_file(path: &Path) -> anyhow::Result<AdminSecret>;
pub fn resolve_admin_secret_from_env() -> anyhow::Result<AdminSecret>;
```

### AdminWorker

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminWorker {
    pub id: String,
    pub status: String,
    pub online: bool,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub tags: Vec<String>,
    pub active_tasks: usize,
    pub inflight: usize,
    pub draining: bool,
    pub approved: bool,
    pub control: bool,
    pub rtt_ms: Option<u64>,
}
```

### AdminApproval

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminApproval {
    pub approval_id: String,
    pub task_id: String,
    pub worker_id: String,
    pub title: String,
    pub kind: Option<String>,
    pub summary: String,
    pub created_ms: u64,
    pub expires_ms: u64,
}
```

### AdminRecording

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminRecording {
    pub id: String,
    pub shell_id: String,
    pub worker: String,
    pub actor: String,
    pub started_ms: u64,
    pub duration_ms: u64,
    pub bytes: u64,
    pub width: u16,
    pub height: u16,
}
```

### AdminToken

```rust
/// Type alias; the struct lives in `harness-wire` (→ crates/harness-wire/API.md#TokenView) and is
/// shared with the server, so `effective_status`, `expiring_soon`, `scope`, use limits, ... are kept.
pub type AdminToken = harness_wire::tokens::TokenView;
```

### CreateTokenRequest

```rust
#[derive(Debug, Clone, Serialize)]
pub struct CreateTokenRequest {
    pub name: String,
    pub role: String,
    pub ttl_secs: Option<u64>,
    pub admin_level: Option<String>,
    pub debug_unlimited: bool,
}
```

### CreateTokenResponse

```rust
pub struct CreateTokenResponse {
    pub token: AdminToken,
    pub secret: Option<AdminSecret>,
}
```

### AdminConnection

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminConnection {
    pub conn_id: u64,
    pub kind: String,
    pub label: String,
    pub peer: String,
    pub worker_id: Option<String>,
    pub token_id: String,
    pub token_name: String,
    pub connected_secs: u64,
    pub status: String,
}
```

### AdminAuditRecord

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminAuditRecord {
    pub seq: u64,
    pub ts_ms: u64,
    pub action: String,
    pub outcome: String,
    pub actor: Value,
    pub target: Option<String>,
    pub error: Option<String>,
}
```

### AdminProvision

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminProvision {
    pub id: String,
    pub name: String,
    pub kind: Value,
    pub status: Value,
    pub origin: Value,
    pub note: String,
    pub ttl_secs: u64,
    pub expires_at: u64,
    pub token_id: Option<String>,
}

impl AdminProvision {
    pub fn status_label(&self) -> String;
    pub fn card_line(&self) -> String;
}
```

### ProvisionClaimResult

```rust
#[derive(Deserialize)]
pub struct ProvisionClaimResult {
    pub command: String,
    pub expires_at: u64,
}
```

### AdminUsageWindow

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminUsageWindow {
    pub turns: u64,
    pub input: u64,
    pub output: u64,
    pub cost_usd: f64,
}
```

### AdminQuotaBucket

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminQuotaBucket {
    pub label: String,
    pub remaining_pct: Option<f64>,
    pub resets_at: Option<String>,
    pub disabled: bool,
    pub detail: Option<String>,
}
```

### AdminAccountUsage

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminAccountUsage {
    pub name: String,
    pub backend: String,
    pub enabled: bool,
    pub tags: Vec<String>,
    pub priority: i32,
    pub last_5h: AdminUsageWindow,
    pub day: AdminUsageWindow,
    pub week: AdminUsageWindow,
    pub cooldown_until: Option<u64>,
    pub quotas: Vec<AdminQuotaBucket>,
    pub provider_label: Option<String>,
}
```

### AdminPairing

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminPairing {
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

### AdminCompactTtl

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminCompactTtl {
    pub stored: Value,
    pub effective: Value,
}
```

### AdminMainConfig

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminMainConfig {
    pub approval_mode: String,
    pub backend: String,
    pub model: Option<String>,
    pub compact_stale_ttl_secs: AdminCompactTtl,
    pub subagent_default_backend: String,
}
```

### AdminSchedule

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminSchedule {
    pub id: String,
    pub label: String,
    pub prompt: String,
    pub next_fire_unix: u64,
    pub interval_secs: Option<u64>,
    pub created_by: String,
}
```

### AdminHttpClient

```rust
#[derive(Clone)]
pub struct AdminHttpClient { /* private fields */ }

impl AdminHttpClient {
    pub fn from_env(base_url: &str, tls: TlsClientOptions) -> anyhow::Result<Self>;
    pub fn new(base_url: &str, secret: AdminSecret, tls: TlsClientOptions) -> anyhow::Result<Self>;
    pub fn with_timeout(mut self, timeout: Duration) -> Self;
    pub async fn list_workers(&self) -> anyhow::Result<Vec<AdminWorker>>;
    pub async fn worker_control(&self, worker_id: &str, action: &str) -> anyhow::Result<Value>;
    pub async fn list_approvals(&self) -> anyhow::Result<Vec<AdminApproval>>;
    pub async fn decide_approval(&self, id: &str, allow: bool) -> anyhow::Result<Value>;
    pub async fn list_recordings(&self) -> anyhow::Result<Vec<AdminRecording>>;
    pub async fn fetch_recording(&self, id: &str) -> anyhow::Result<Vec<u8>>;
    pub async fn list_tokens(&self) -> anyhow::Result<Vec<AdminToken>>;
    pub async fn create_token(&self, req: &CreateTokenRequest) -> anyhow::Result<CreateTokenResponse>;
    pub async fn token_action(&self, id: &str, action: &str) -> anyhow::Result<Value>;
    pub async fn list_connections(&self) -> anyhow::Result<Vec<AdminConnection>>;
    pub async fn disconnect_connection(&self, conn_id: u64) -> anyhow::Result<Value>;
    pub async fn list_provisions(&self) -> anyhow::Result<Vec<AdminProvision>>;
    pub async fn approve_provision(&self, id: &str) -> anyhow::Result<Value>;
    pub async fn deny_provision(&self, id: &str) -> anyhow::Result<Value>;
    pub async fn claim_provision(&self, id: &str) -> anyhow::Result<ProvisionClaimResult>;
    pub async fn accounts_usage(&self, refresh: bool) -> anyhow::Result<Vec<AdminAccountUsage>>;
    pub async fn list_pairings(&self) -> anyhow::Result<Vec<AdminPairing>>;
    pub async fn approve_pairing(
        &self,
        id: &str,
        pair_code: &str,
        expected_fingerprint: Option<&str>,
        approved_tags: Option<&[String]>,
    ) -> anyhow::Result<()>;
    pub async fn deny_pairing(&self, id: &str) -> anyhow::Result<()>;
    pub async fn main_config(&self) -> anyhow::Result<AdminMainConfig>;
    pub async fn set_main_mode(&self, mode: &str, confirm: Option<&str>) -> anyhow::Result<()>;
    pub async fn list_schedules(&self) -> anyhow::Result<Vec<AdminSchedule>>;
    pub async fn cancel_schedule(&self, id: &str) -> anyhow::Result<()>;
    pub async fn query_audit(
        &self,
        limit: usize,
        action_prefix: Option<&str>,
        outcome: Option<&str>,
    ) -> anyhow::Result<Vec<AdminAuditRecord>>;
}
```

## ansi_filter

`AnsiFilter: Default`. Keep one filter per byte stream so a split escape sequence is recognized across calls. `push` passes ordinary text and allowlisted terminal controls while dropping OSC, DCS, APC, queries, and mouse/paste enables. `reset` discards pending parser state.

### AnsiFilter

```rust
#[derive(Debug, Clone)]
pub struct AnsiFilter { /* private fields */ }

impl AnsiFilter {
    pub fn new() -> Self;
    pub fn reset(&mut self);
    pub fn push(&mut self, input: &[u8]) -> Vec<u8>;
}
```

## cast_player

`load`, `open` and `new` load the same bounded asciicast v2 format. Reader constructors require `Read`. Invalid headers, oversized input or I/O failures return errors. Dimensions clamp to 500×200. Frames carry sanitized output or a redraw from a keyframe. Time and duration are seconds, speed clamps to 0.25–16, and marker or tick calls may return no frame. `base64` renders bytes for the wire and `text_lossy` decodes as UTF-8 with replacement.

Types from dependencies → [`crates/harness-core/API.md#CastHeader`](../harness-core/API.md#castheader).

```rust
pub const MAX_CAST_WIDTH: u16 = 500;
pub const MAX_CAST_HEIGHT: u16 = 200;
pub const MAX_CAST_FILE_BYTES: u64 = DEFAULT_MAX_CAST_BYTES;
pub const KEYFRAME_INTERVAL_SECS: f64 = 5.0;
pub const KEYFRAME_OUTPUT_BYTES: usize = 64 * 1024;
```

### CastMarker

```rust
#[derive(Debug, Clone, PartialEq)]
pub struct CastMarker {
    pub time: f64,
    pub label: String,
}
```

### CastFrame

```rust
#[derive(Debug, Clone, PartialEq)]
pub struct CastFrame {
    pub data: Vec<u8>,
    pub elapsed: f64,
    pub duration: f64,
    pub playing: bool,
}

impl CastFrame {
    pub fn base64(&self) -> String;
    pub fn text_lossy(&self) -> String;
}
```

### CastHudState

```rust
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CastHudState {
    pub playing: bool,
    pub elapsed: f64,
    pub duration: f64,
    pub speed: f64,
    pub idle_limit: Option<f64>,
    pub markers_count: usize,
    pub width: u16,
    pub height: u16,
    pub clipped: bool,
}
```

### CastPlayer

```rust
pub struct CastPlayer {
    pub idle_time_limit: Option<f64>,
}

impl CastPlayer {
    pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Self>;
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self>;
    pub fn new(path: impl AsRef<Path>) -> anyhow::Result<Self>;
    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self>;
    pub fn from_reader<R: Read>(reader: R) -> anyhow::Result<Self>;
    pub fn header(&self) -> &CastHeader;
    pub fn events_len(&self) -> usize;
    pub fn keyframe_count(&self) -> usize;
    pub fn markers(&self) -> &[CastMarker];
    pub fn duration(&self) -> f64;
    pub fn elapsed(&self) -> f64;
    pub fn is_playing(&self) -> bool;
    pub fn speed(&self) -> f64;
    pub fn clipped(&self) -> bool;
    pub fn width(&self) -> u16;
    pub fn height(&self) -> u16;
    pub fn play(&mut self);
    pub fn pause(&mut self);
    pub fn toggle_pause(&mut self) -> bool;
    pub fn set_speed(&mut self, speed: f64) -> f64;
    pub fn set_idle_time_limit(&mut self, limit: Option<f64>);
    pub fn idle_time_limit(&self) -> Option<f64>;
    pub fn tick(&mut self, dt_secs: f64) -> Option<CastFrame>;
    pub fn seek(&mut self, target_secs: f64) -> CastFrame;
    pub fn seek_relative(&mut self, delta_secs: f64) -> CastFrame;
    pub fn seek_percent(&mut self, percent: u8) -> CastFrame;
    pub fn next_marker(&mut self) -> Option<CastFrame>;
    pub fn prev_marker(&mut self) -> Option<CastFrame>;
    pub fn hud_state(&self) -> CastHudState;
}

pub fn encode_base64(bytes: &[u8]) -> String;
```

## debug_cmd

`ConsoleThreshold::Warn` is the default. `ConsoleLogFilter: Default` folds repeated lines and rate-limits console output. Pass a consistent monotonic clock to the batching methods. `DebugCommand::parse` takes text after `/debug` and returns usage/option errors. `execute` may update the capture filter or console threshold, inspect or clear the store, or export to a new owner-only file. Invalid filters, missing capture where required and export I/O failures return errors.

Types from dependencies → [`crates/harness-diag/API.md#Diag`](../harness-diag/API.md#struct-diag-clone), → [`crates/harness-diag/API.md#LogLevel`](../harness-diag/API.md#enum-loglevel), → [`crates/harness-diag/API.md#LogRecord`](../harness-diag/API.md#struct-logrecord).

```rust
pub const USAGE: &str = "Usage: /debug [level <trace|debug|info|warn|error> [target] | console <warn|error|off> | tail [N] | grep <text> [--level L] [--target T] | clear | export [path] [--json]]";
```

### ConsoleThreshold

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConsoleThreshold {
    Warn,
    Error,
    Off,
}

impl ConsoleThreshold {
    pub fn allows(self, level: LogLevel) -> bool;
    pub fn as_str(self) -> &'static str;
}
```

### ConsoleLine

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleLine {
    pub level: LogLevel,
    pub text: String,
}
```

### ConsoleLogFilter

```rust
pub struct ConsoleLogFilter { /* private fields */ }

impl ConsoleLogFilter {
    pub fn suppressed_total(&self) -> u64;
    pub fn push(&mut self, line: ConsoleLine, now: Instant) -> Vec<ConsoleLine>;
    pub fn next_deadline(&self) -> Option<Instant>;
    pub fn flush_due(&mut self, now: Instant) -> Vec<ConsoleLine>;
    pub fn flush_all(&mut self, now: Instant) -> Vec<ConsoleLine>;
}

pub fn console_line(record: &LogRecord) -> ConsoleLine;
```

### DebugCommand

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DebugCommand {
    Status,
    Level {
        level: String,
        target: Option<String>,
    },
    Console(ConsoleThreshold),
    Tail(usize),
    Grep {
        text: String,
        level: Option<LogLevel>,
        target: Option<String>,
    },
    Clear,
    Export {
        path: Option<String>,
        json: bool,
    },
}

impl DebugCommand {
    pub fn parse(rest: &str) -> anyhow::Result<Self>;
    pub fn execute(
        &self,
        diag: &Diag,
        threshold: &mut ConsoleThreshold,
        console_dropped: u64,
    ) -> anyhow::Result<String>;
}
```

## design

The executor drives an external `DesignLoop` (passing `DesignPromptConfig` from `DesignTool::name()`), with a task and channels in `DesignHandle`. Start it on a Tokio runtime. `load` validates the brief, settings/panel/roles, limits and workspace output path. `preserving_design` accepts a one-shot save callback and preserves the design section when saving other settings. `parse_answer` converts a human choice or text to a reply tied to the active ask. Updates carry drafts, ledger and completion. The report describes artifact paths and any error copying the adopted plan to `--out`. Loading, setup, channel or terminal failures return `anyhow::Error`.

Types from dependencies → [`crates/workflow-core/API.md#Outcome`](../workflow-core/API.md#enum-outcome).

```rust
pub const DESIGN_USAGE: &str = "usage: /design [--panel NAME] [--panelist [ID=]TARGET]... [--chair TARGET|ID] [--read-only] [--max-rounds N] [--budget-usd X] [--out PATH] <brief>";
```

### DesignArgs

```rust
#[derive(clap::Args, Debug, Clone, Default, PartialEq)]
pub struct DesignArgs {
    pub brief: Vec<String>,
    pub panel: Option<String>,
    pub panelists: Vec<String>,
    pub chair: Option<String>,
    pub read_only: bool,
    pub max_rounds: Option<u32>,
    pub budget_usd: Option<f64>,
    pub out: Option<PathBuf>,
}

impl DesignArgs {
    pub fn parse_line(line: &str) -> anyhow::Result<Self>;
}

pub fn preserving_design<T>(path: &Path, save: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T>;
```

### DesignPlan

```rust
#[derive(Debug, Clone)]
pub struct DesignPlan { /* private fields */ }

impl DesignPlan {
    pub fn load(args: &DesignArgs, cwd: &Path, settings_path: Option<&Path>) -> anyhow::Result<Self>;
}
```

### DesignAsk

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesignAsk {
    pub ask_id: String,
    pub question: String,
    pub options: Vec<String>,
}
```

### DesignReport

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesignReport {
    pub outcome: Outcome,
    pub dir: PathBuf,
    pub final_path: Option<PathBuf>,
    pub out_path: Option<PathBuf>,
    pub out_error: Option<String>,
}

impl DesignReport {
    pub fn summary(&self) -> String;
}
```

### DesignUpdate

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesignUpdate {
    Progress {
        phase: String,
        summary: String,
    },
    Draft {
        rev: u32,
        markdown: String,
    },
    Ledger(String),
    Ask(DesignAsk),
    Done(DesignReport),
}
```

### DesignReply

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesignReply {
    Answer {
        ask_id: String,
        choice: Option<usize>,
        text: Option<String>,
    },
    Cancel,
}
```

### DesignHandle

```rust
pub struct DesignHandle {
    pub id: String,
    pub dir: PathBuf,
    pub replies: mpsc::UnboundedSender<DesignReply>,
    pub updates: mpsc::UnboundedReceiver<DesignUpdate>,
    pub task: JoinHandle<()>,
}
pub fn start_design(plan: DesignPlan) -> anyhow::Result<DesignHandle>;
```

### DesignInput

```rust
pub enum DesignInput<'a> {
    Tty,
    Lines(&'a mut mpsc::UnboundedReceiver<Option<String>>),
    None,
}
pub fn parse_answer(ask: &DesignAsk, line: &str) -> Option<DesignReply>;
pub async fn drive_design_terminal(mut handle: DesignHandle, mut input: DesignInput<'_>) -> anyhow::Result<DesignReport>;
pub async fn run_design_cli(args: DesignArgs, cwd: &Path) -> anyhow::Result<()>;
```

## diag

Initialization is process-wide and optional. `init_global` installs capture if available and returns a handle. `global_diag` returns an existing handle. The path helper returns `None` when a usable state directory cannot be determined. Set `MINI_HARNESS_NO_DIAG_FILE=1` to disable sink startup.

Types from dependencies → [`crates/harness-diag/API.md#Diag`](../harness-diag/API.md#struct-diag-clone).

```rust
pub use harness_diag::Diag;
pub const NO_DIAG_FILE_ENV: &str = "MINI_HARNESS_NO_DIAG_FILE";
pub fn init_global() -> Option<Diag>;
pub fn global_diag() -> Option<Diag>;
pub fn default_diag_log_path() -> Option<PathBuf>;
```

## escalation

The context sends local subagent `ask` and `scope_request` as `HarnessEvent::PermissionPrompt` via `ChannelEscalator::with_receiver()` (`EscalationReceiver` / `EscalationReply`) and the caller's event channel. Decisions are allow-once or deny, bind to the presented request, and drop prompt forwarding if the requester closes. Channel closure or an unavailable decision resolves as denial.

Types from dependencies → [`crates/harness-agent/API.md#HarnessEvent`](../harness-agent/API.md#acpcallbacks), → [`crates/harness-agent/API.md#EscalationContext`](../harness-agent/API.md#toolssubagent_broker).

```rust
pub const ESCALATION_KIND: &str = "escalation";
pub fn local_escalation_context(events: mpsc::UnboundedSender<HarnessEvent>) -> EscalationContext;
```

## log_forwarder

`LogSubscription: Default` filters by minimum level, targets and text. `recv` waits for store activity. Caller-driven `drain`, `take`, and `snapshot` expose JSON stats, a snapshot and `log/append`, `log/dropped`, `log/stats` notifications. Use one forwarder per subscription stream, with monotonic `Instant` values. `get` looks up a retained sequence. Export requires an absolute new path and returns I/O errors.

Types from dependencies → [`crates/harness-diag/API.md#LogLevel`](../harness-diag/API.md#enum-loglevel), → [`crates/harness-diag/API.md#LogStore`](../harness-diag/API.md#module-store-srcstorers--logstore-re-exported), → [`crates/harness-diag/API.md#LogRecord`](../harness-diag/API.md#struct-logrecord).

```rust
pub const BATCH_RECORDS: usize = 256;
pub const BATCH_INTERVAL: Duration = Duration::from_millis(100);
pub const STATS_INTERVAL: Duration = Duration::from_secs(1);
pub const SUSTAINED_PER_SEC: f64 = 2000.0;
pub const BURST: usize = 5000;
```

### LogSubscription

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogSubscription {
    pub min_level: LogLevel,
    pub targets: Vec<String>,
    pub grep: Option<String>,
}
```

### LogForwarder

```rust
pub struct LogForwarder { /* private fields */ }

impl LogForwarder {
    pub fn new(store: LogStore) -> Self;
    pub fn subscription(&self) -> Arc<RwLock<LogSubscription>>;
    pub fn subscribe(&mut self, subscription: LogSubscription);
    pub fn unsubscribe(&mut self);
    pub async fn recv(&mut self);
    pub fn drain(&mut self, now: Instant);
    pub fn stats(&self) -> Value;
    pub fn take(&mut self, now: Instant) -> Vec<(&'static str, Value)>;
    pub fn snapshot(&mut self, limit: usize) -> Value;
    pub fn get(&self, seq: u64) -> Option<Arc<LogRecord>>;
    pub fn clear(&mut self);
    pub fn export(&self, path: &Path, json: bool) -> io::Result<usize>;
}
```

## main_client

`MainClient` is a cloneable view of the server-owned Main Agent. `connect` returns the client, an event receiver that closes on disconnect, and the raw attach payload. The auth file takes precedence over the environment token. `run_main_repl` can also accept an explicit token. Connection, attachment and RPC failures propagate as `anyhow::Error`. The server checks authorization; `parse_main_event` decodes [`harness_wire::main_events::MainEventBody`](../harness-wire/API.md#maineventbody) via `from_parts` (preferring frame `kind`, falling back to `payload.kind` for bare payloads; `Unknown` and un-decodable payloads yield no events; `ProvisionCard` extracts `request.profile` / `request.tags` with status `"pending"`).

| JSON-RPC method | Payload and result |
|---|---|
| `main/attach` | `{}`; attach metadata including pending approvals. |
| `main/prompt` | `{text}`; schedules a turn. |
| `main/cancel` | `{}`; requests cancellation. |
| `main/approve` | `{req_id,allow}`; resolves an approval. |
| `main/history` | `{limit}`; decoded into replay events. |
| `main/event` | Server [`MainEventFrame`](../harness-wire/API.md#maineventframe) decoded via `MainEventBody` into `MainEvent`; may expand a payload into multiple events. |

Types from dependencies → [`crates/harness-core/API.md#TlsClientOptions`](../harness-core/API.md#tlsclientoptions), [`crates/harness-wire/API.md#MainEventFrame`](../harness-wire/API.md#maineventframe).

```rust
pub const MAIN_TOKEN_ENV: &str = "MINI_HARNESS_MAIN_TOKEN";
pub const MAIN_AUTH_FILE_ENV: &str = "MINI_HARNESS_MAIN_AUTH_FILE";
pub fn main_token_from_env() -> Option<String>;
pub fn resolve_main_secret() -> anyhow::Result<AdminSecret>;
```

### MainTarget

```rust
#[derive(Debug, Clone)]
pub struct MainTarget {
    pub server: String,
    pub token: AdminSecret,
    pub tls: Option<TlsClientOptions>,
}

impl MainTarget {
    pub fn new(server: &str, token: AdminSecret, tls: Option<TlsClientOptions>) -> Self;
}
```

### MainApproval

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainApproval {
    pub req_id: String,
    pub tool: String,
    pub summary: String,
    pub required_level: String,
}
```

### ProvisionCard

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionCard {
    pub id: String,
    pub name: String,
    pub profile: String,
    pub tags: Vec<String>,
    pub origin: String,
    pub status: String,
}

impl ProvisionCard {
    pub fn line(&self) -> String;
}
```

### MainEvent

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MainEvent {
    User(String),
    TurnStart,
    Text(String),
    Thought(String),
    ToolStart {
        call_id: String,
        title: String,
    },
    ToolEnd {
        call_id: String,
        ok: bool,
        output: Option<String>,
    },
    TurnDone {
        ok: bool,
        stop_reason: String,
        error: Option<String>,
    },
    ApprovalRequest(MainApproval),
    ApprovalResolved {
        req_id: String,
        allowed: bool,
        by: String,
    },
    Provision(ProvisionCard),
    Notice(String),
    Error(String),
    Reset,
}
pub fn parse_main_event(params: &Value) -> Vec<MainEvent>;
pub fn history_events(result: &Value) -> Vec<MainEvent>;
pub fn pending_approvals(attach: &Value) -> Vec<MainApproval>;
```

### MainClient

```rust
#[derive(Clone)]
pub struct MainClient { /* private fields */ }

impl MainClient {
    pub async fn connect(target: &MainTarget) -> anyhow::Result<(Self, mpsc::UnboundedReceiver<MainEvent>, Value)>;
    pub async fn prompt(&self, text: &str) -> anyhow::Result<()>;
    pub async fn cancel(&self) -> anyhow::Result<()>;
    pub async fn approve(&self, req_id: &str, allow: bool) -> anyhow::Result<()>;
    pub async fn history(&self, limit: usize) -> anyhow::Result<Vec<MainEvent>>;
}

pub async fn run_main_repl(
    server: &str,
    token: Option<String>,
    tls: Option<TlsClientOptions>,
) -> anyhow::Result<()>;
```

## nvim_bridge

`start` launches reader, actor and writer tasks. Both stream types must be `Send + Unpin + 'static`, and the caller supplies a Tokio runtime. Keep protocol stdout exclusive to the writer. `BridgeHandle.inbound` accepts background events, and its task resolves to `ExitReason` at EOF or writer closure. `UiActor` and `Compacted` have opaque construction. `BridgeConfig::default()` enables auto-all switching, applies `APPROVAL_TTL`, takes the binary name from the running executable, and has no optional bindings except the home-derived data directory. `BridgeArgs` derives `clap::Parser`. `validate_for_launch` checks options without consuming auth files. `into_config` initializes targets and can fail on workspace, permission, backend, network policy, tools, URL or authentication configuration. `build_diff` returns an approval preview, with a raw request fallback.

Types from dependencies → [`crates/harness-agent/API.md#AcpSession`](../harness-agent/API.md#acp), → [`crates/harness-agent/API.md#HarnessConfig`](../harness-agent/API.md#harnessconfig), → [`crates/harness-agent/API.md#HarnessEvent`](../harness-agent/API.md#acpcallbacks), → [`crates/harness-agent/API.md#PendingPermission`](../harness-agent/API.md#acpcallbacks), → [`crates/harness-agent/API.md#FleetListSnapshot`](../harness-agent/API.md#fleetctl), → [`crates/harness-agent/API.md#FleetClientTarget`](../harness-agent/API.md#fleetctl), → [`crates/harness-agent/API.md#HarnessSettings`](../harness-agent/API.md#harnesssettings), → [`crates/harness-agent/API.md#BackendPreset`](../harness-agent/API.md#backendpreset), → [`crates/harness-core/API.md#WorkspaceGuard`](../harness-core/API.md#workspaceguard), → [`crates/harness-core/API.md#TlsClientOptions`](../harness-core/API.md#tlsclientoptions), → [`crates/harness-core/API.md#Toolset`](../harness-core/API.md#toolset), → [`crates/harness-diag/API.md#LogStore`](../harness-diag/API.md#module-store-srcstorers--logstore-re-exported), → [`crates/harness-diag/API.md#CaptureHandle`](../harness-diag/API.md#struct-capturehandle-clone). Related local types are under [Admin HTTP](#admin_http), [Main Agent](#main_client), and [design](#design). `Event::AccountsUsage` carries inferred items from a private module. Their serialized fields are `name`, `enabled`, `priority`, `badge`, `quota_hint`, and `exhausted`.


```rust
pub const PROTOCOL_VERSION: u64 = 1;
pub const MAX_LINE_BYTES: usize = 1024 * 1024;
pub const APPROVAL_TTL: Duration = Duration::from_secs(600);
pub const UI_SESSION_ID: &str = "s1";
pub const ERR_PARSE: i64 = -32700;
pub const ERR_INVALID_REQUEST: i64 = -32600;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_STALE_APPROVAL: i64 = -32001;
pub const ERR_DENIED: i64 = -32002;
pub const ERR_STALE_HASH: i64 = -32003;
pub const ERR_STALE_REV: i64 = -32004;
pub const DEFAULT_TAB: &str = "t1";
```

### ApproveScope

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum ApproveScope {
    Once,
    Session,
}
```

### WorkerOp

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum WorkerOp {
    Pause,
    Resume,
    Drain,
    Restart,
}
```

### UiAction

```rust
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub enum UiAction {
    SendPrompt {
        session_id: String,
        text: String,
    },
    Cancel {
        session_id: String,
    },
    Approve {
        approval_id: String,
        scope: ApproveScope,
    },
    Reject {
        approval_id: String,
        reason: Option<String>,
    },
    SwitchModel {
        session_id: String,
        model: String,
    },
    SwitchMode {
        session_id: String,
        mode: String,
    },
    WorkerControl {
        worker_id: String,
        op: WorkerOp,
    },
    OpenShell {
        worker_id: String,
    },
    TogglePanel {
        panel: String,
    },
    Refresh {
        panel: Option<String>,
    },
}
```

### DiffData

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffData {
    pub path: String,
    pub filetype: String,
    pub old: String,
    pub new: String,
}
```

### Event

```rust
pub enum Event {
    SessionReady(Arc<AcpSession>),
    SessionFailed(String),
    Harness(HarnessEvent),
    Permission {
        pending: PendingPermission,
        diff: DiffData,
    },
    PromptDone(Result<String, String>),
    ModelSwitched(Result<String, String>),
    Workers(Result<FleetListSnapshot, String>),
    Settings {
        data: Box<HarnessSettings>,
        show_thoughts: Option<bool>,
        lines: Vec<String>,
    },
    AdminWorkers(Result<Vec<AdminWorker>, String>),
    AdminApprovals(Result<Vec<AdminApproval>, String>),
    AdminRecordings(Result<Vec<AdminRecording>, String>),
    AdminTokens(Result<Vec<AdminToken>, String>),
    AdminConnections(Result<Vec<AdminConnection>, String>),
    AdminAudit(Result<Vec<AdminAuditRecord>, String>),
    AdminAccounts(Result<Vec<AdminAccountUsage>, String>),
    AdminPairings(Result<Vec<AdminPairing>, String>),
    AdminMainConfig(Result<AdminMainConfig, String>),
    AdminSchedules(Result<Vec<AdminSchedule>, String>),
    AdminActionDone {
        tab: String,
        label: String,
        refresh_panel: Option<&'static str>,
        result: Result<String, String>,
        token_created: Option<(String, String, String, String)>,
    },
    AdminRecordingFetched {
        tab: String,
        id: String,
        result: Result<Vec<u8>, String>,
    },
    ProvisionClaimed {
        tab: String,
        id: String,
        result: Result<crate::admin_http::ProvisionClaimResult, String>,
    },
    AccountsUsage {
        request: Option<Value>,
        accounts: Vec<accounts::PickerAccount>,
    },
    Tab {
        tab: String,
        event: TabEvent,
    },
}
```

### SessionInfo

```rust
#[derive(Debug, Clone, Default)]
pub struct SessionInfo {
    pub backend: String,
    pub session_id: String,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub models: Vec<String>,
    pub reasoning_levels: Vec<String>,
    pub usage: Vec<String>,
}
```

### TabEvent

```rust
pub enum TabEvent {
    Ready(Arc<AcpSession>, SessionInfo),
    Failed(String),
    Harness(HarnessEvent),
    Permission {
        pending: PendingPermission,
        diff: DiffData,
    },
    PromptDone {
        turn: u64,
        result: Result<String, String>,
    },
    Info(Result<SessionInfo, String>),
    Timer(u64),
    MainReady {
        client: crate::main_client::MainClient,
        history: Vec<crate::main_client::MainEvent>,
        approvals: Vec<crate::main_client::MainApproval>,
    },
    Main(crate::main_client::MainEvent),
    MainClosed,
    Design {
        id: String,
        update: crate::design::DesignUpdate,
    },
    Output {
        label: String,
        lang: &'static str,
        result: Result<String, String>,
    },
    Compacted {
        generation: u64,
        result: Result<Option<Box<Compacted>>, String>,
        done_tx: mpsc::UnboundedSender<(u64, Result<String, String>)>,
    },
}
```

### Compacted

```rust
pub struct Compacted { /* private fields */ }
```

### Inbound

```rust
pub enum Inbound {
    Line(Vec<u8>),
    Oversized,
    Eof,
    Event(Box<Event>),
}

impl Inbound {
    pub fn event(event: Event) -> Self;
}
```

### SessionSpec

```rust
#[derive(Clone)]
pub struct SessionSpec {
    pub config: HarnessConfig,
    pub guard: WorkspaceGuard,
    pub remote_addr: Option<String>,
    pub remote_token: Option<String>,
    pub remote_tls: Option<TlsClientOptions>,
    pub remote_backend_override: Option<BackendPreset>,
}
```

### BridgeConfig

```rust
#[derive(Clone)]
pub struct BridgeConfig {
    pub harness_bin: String,
    pub session: Option<SessionSpec>,
    pub fleet: Option<FleetClientTarget>,
    pub admin: Option<Arc<AdminHttpClient>>,
    pub allow_auto_all: bool,
    pub approval_ttl: Duration,
    pub logs: Option<LogStore>,
    pub data_dir: Option<PathBuf>,
    pub history_dir: Option<PathBuf>,
    pub settings_path: Option<PathBuf>,
    pub accounts_dir: Option<PathBuf>,
    pub capture: Option<CaptureHandle>,
    pub main: Option<crate::main_client::MainTarget>,
    pub screen_recorded: bool,
}
```

### ExitReason

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    Eof,
    WriterClosed,
}
```

### UiActor

```rust
pub struct UiActor { /* private fields */ }
```

### Bridge entry points and arguments

### BridgeHandle

```rust
pub struct BridgeHandle {
    pub inbound: mpsc::Sender<Inbound>,
    pub task: JoinHandle<ExitReason>,
}
pub fn start<R, W>(reader: R, writer: W, cfg: BridgeConfig) -> anyhow::Result<BridgeHandle>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static;
pub const SCREEN_RECORDED_ENV: &str = "MINI_HARNESS_SCREEN_RECORDED";
```

### BridgeArgs

```rust
#[derive(Parser, Debug, Clone)]
pub struct BridgeArgs {
    pub backend: Option<String>,
    pub cmd: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub permission: String,
    pub cwd: PathBuf,
    pub server: Option<String>,
    pub connect: Option<String>,
    pub main: Option<String>,
    pub tls: bool,
    pub tls_insecure: bool,
    pub fleet_server: Option<String>,
    pub admin_url: Option<String>,
    pub tls_ca: Option<PathBuf>,
    pub tls_server_name: Option<String>,
    pub admin_insecure: bool,
    pub allow_agent_tools: bool,
    pub toolset: Option<Toolset>,
    pub tools: Option<String>,
    pub allow_outside_workspace: bool,
    pub show_thoughts: bool,
    pub no_history: bool,
    pub no_connect: bool,
    pub no_fleet: bool,
    pub deny_auto_all: bool,
    pub net: Option<String>,
    pub shell: Option<String>,
}

impl BridgeArgs {
    pub fn parse_args(args: &[String]) -> Result<Self, clap::Error>;
    pub fn validate_for_launch(&self) -> anyhow::Result<()>;
    pub fn into_config(self) -> anyhow::Result<BridgeConfig>;
}

pub async fn run_from_args(args: &[String]) -> anyhow::Result<()>;
```

```rust
pub fn build_diff(guard: &WorkspaceGuard, title: &str, summary: &str, input: &Value) -> DiffData;
```

### Bridge JSON-RPC

One JSON-RPC 2.0 message per line, with a 1 MiB line cap. IDs can be strings, numbers or null. Requests with no ID are notifications. Initialize with `ui/init` and protocol `1`. The Lua client supplies `nvim_version`, `width`, `height`, `panels`, and `tab`. A `nvim_version` or `panels` key selects native mode. Init and the ID-creating `tab/open`, `sessions/resume`, `cast/open` and `shell/open` responses precede the related notifications queued by the request. Other responses are appended after synchronous notifications. `accounts/usage` with a request ID is answered after the background refresh. Legacy `ui/action` deserializes `UiAction` as `{action,args}` with snake_case tags and rejects unknown fields.

| Methods | Arguments and effects |
|---|---|
| `tab/open`, `tab/close`, `tab/focus` | Open accepts optional `cwd`, `profile` or `server`, and `session`, returning `{tab,workspace_root}`. Close/focus use `tab`. Worker targets are denied. Resume acquires an advisory lock for the target server and session. |
| `repl/submit`, `repl/cancel`, `repl/complete` | Use `tab`. Submit takes `text` up to 64 KiB and optional `now`, returning acceptance. Complete takes `line` and optional byte `cursor`, returning `start`, `end`, `items`, and `path_prefix`. |
| `repl/queue_send_now`, `repl/queue_drop` | `tab` and stable `id` (alias `item_id`) or 0-based `index`. Main Agent tabs refuse queue controls. |
| `approval/decide` | `tab`, `id` (alias `approval_id`), `decision`, `shown` (alias `shown_hash`), and `content` for `AllowEdited`. Decisions are AllowOnce, AllowSession, AllowEdited or Deny (snake_case aliases accepted). Hash mismatch keeps the approval pending. Edited approval must match the original proposal. |
| `ui/pick_result`, `view/resync`, `panel/action` | Picker takes `tab`, `pick_id` (alias `picker_id`), and `kind` (`model`, `account`, or `cancel`). Resync uses `tab` and emits a snapshot. Panel dispatch uses `panel` and its action parameters. |
| `sessions/list`, `sessions/preview`, `sessions/resume` | List accepts `tab?` and `limit?` (50 by default, at most 200). Preview resolves `id` or a unique prefix. Resume accepts `id` and a target `tab` or `new_tab: true`. Lock conflicts are denied. |
| `settings/get`, `settings/update` | Schema-driven by `harness_agent::settings::SETTINGS_DESCRIPTORS`. Get returns `{rev,values,schema}`: `schema` is `neovim_ui_schema()` (8-field `UiFieldSpec` rows `key,section,label,help,kind,default,applies,read_only` for the Neovim-editable, non-structured keys, including UI-only `show_thoughts`; backend/reasoning enum options come from `backends::selection::{settings_ids, settings_levels}`), `values` come from `effective_json_value` (strings redacted) and `rev` is the SHA-256 of `settings.json` (`none` when missing). Update takes `{key,value,rev}`, validates with `validate_ui_field_value` (`null` or the enum value `auto` removes the key) and rejects unknown keys, structured/human-only keys (`ERR_DENIED`/invalid params) and stale revisions (`ERR_STALE_REV`); it patches the raw JSON object atomically (unknown keys preserved) and returns the fresh view. `Live` keys re-emit tab status; `rtk_condense` and `show_thoughts` take effect immediately. |
| `accounts/usage` | Takes `backend` and returns picker account quota data. Account selection is read-only with respect to profiles. |
| `log/subscribe`, `log/unsubscribe`, `log/resync`, `log/clear`, `log/export`, `log/get` | Subscribe accepts `LogSubscription` filters plus optional `tab` and `limit`. Resync and clear can send a snapshot. Export takes absolute new `path` and `json?`. Get takes retained `seq`. Diagnostic operations require the store. |
| `cast/open`, `cast/ctl`, `cast/close` | Open takes `path` or recording `id`, with optional `tab`. Control takes `op` or `action` and optional `value`. Operations are play, pause, toggle_pause, seek, seek_relative, seek_percent, speed, next_marker, prev_marker, marker. Marker takes `value.position`. Close selects the open cast. |
| `shell/open`, `shell/input`, `shell/resize`, `shell/close` | Open accepts local `tab?`, `id?`, `cwd?`, `cmd?`, `cols?`, `rows?`, and `record_cast?` (true or a bare name). Default PTY dimensions are 80×24. Remaining methods take shell `id`. Input takes `data` and/or `b64` up to 64 KiB decoded. Resize takes `cols` and `rows`. |
| `design/start`, `design/reply` | Start takes `tab` and `brief` or a parsed command `line`, returning the design ID. Reply takes `{id,ask_id,choice?,text?}` (zero-based choice) or `{id,cancel:true}`. |
| `admin/workers_refresh`, `admin/worker_control`, `admin/approval_decide`, `admin/recording_open`, `admin/tokens_list`, `admin/token_create`, `admin/token_action` | Bridge adapters over the corresponding [Admin HTTP](#admin_http) operations. Requests with side effects validate their IDs and action or decision data. |
| `admin/provision_list`, `admin/provision_approve`, `admin/provision_deny`, `admin/provision_claim`, `admin/connections_list`, `admin/connection_disconnect`, `admin/audit_query`, `admin/accounts_usage` | Admin configuration is required. Provision decisions and claims take `id`. Claim is denied when the screen is recorded. |
| `admin/pairings_list`, `admin/pairing_approve`, `admin/pairing_deny`, `admin/main_config`, `admin/main_mode_set`, `admin/schedules_list`, `admin/schedule_cancel` | Pairing approval includes the human-supplied pair code. Main mode and confirmation use the [HTTP contract](#admin_http). |

Notifications include `view/patch {tab,rev,ops}`, `view/snapshot`, `status/update`, `activity/update`, `catalog/update` (carrying `backends` from `backends::primary_backends()`, forwarded in `init.lua` to `picker/preview.lua` so the `<C-b> to switch` hint renders catalog backends or falls back to `(<C-b> to switch)` when absent), `history/append`, `ui/intent` (with grouped model picker items from `primary_backends()`), `ui/dismiss`, `ui/quit`, `approval/requested`, `approval/resolved`, `panel/update`, `log/snapshot`, `log/append`, `log/dropped`, `log/stats`, `cast/opened`, `cast/frame`, `cast/hud`, `shell/opened`, `shell/output`, `shell/exit`, `design/ask`, `design/done`, `admin/token_created`, `admin/provision_claimed`, and the legacy `view/toast`, `view/open_diff`, and `view/open_term`. Media notifications identify the cast or shell by `id` and carry binary output as base64 when applicable. Keep one-time secrets received for operator display out of the transcript and logs.

The error constants distinguish malformed JSON, malformed or pre-init requests, unknown methods, invalid parameters, stale approvals, denied operations, stale approval hashes, and stale settings revisions. Oversize lines return invalid request. Local PTY shell, recording, tab and diff paths follow the configured workspace guards and media roots. See [bridge internals](src/nvim_bridge/ARCH.md) for bounds and lifecycle.

## nvim_launcher

`bundle_hash` returns a 16-hex-character digest of embedded names and contents. Cache resolution requires an absolute XDG path or a usable home directory. Extraction validates ownership and rejects unsafe directories or files. `write_ephemeral_admin_token` writes an exclusive file (mode `0600` on Unix) whose path guard unlinks it on `Drop`; empty input or I/O failures return errors. `nvim_command` supplies the runtime path and serialized bridge args to a clean process. `run_ui` validates options, consumes launcher flags and reports spawn or child-status errors. Debug cinema is Unix-only and records raw keystrokes.

```rust
pub const APPNAME: &str = "mini-harness";
pub fn bundle_hash() -> String;
pub fn default_cache_base() -> anyhow::Result<PathBuf>;
pub fn extract_runtime(cache_base: &Path) -> anyhow::Result<PathBuf>;
```

### TempAuthFile

```rust
pub struct TempAuthFile { /* private fields */ }

impl TempAuthFile {
    pub fn path(&self) -> &Path;
}

pub fn write_ephemeral_admin_token(dir: &Path, token: &str) -> anyhow::Result<TempAuthFile>;
pub fn nvim_command(
    runtime: &Path,
    harness_bin: &Path,
    bridge_args: &[String],
    nvim_args: &[String],
) -> anyhow::Result<Command>;
pub fn run_ui(args: &[String]) -> anyhow::Result<()>;
```

## pty_relay

Unix supplies the PTY implementation, `scrub_env`, and `Drop` cleanup. The non-Unix stub has the same relay methods and returns an unsupported-platform error from `spawn`. Spawn and resize can fail on OS/I/O errors. `next_output` blocks; `try_next_output` polls. Bytes are filtered and exit status is delivered as `PtyEvent::Exit`. Input recording is opt-in. The spawned shell runs with the user's permissions and the supplied cwd.

### PtyEvent

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyEvent {
    Output(Vec<u8>),
    Exit(i32),
}
```

### PtyRelay

```rust
pub struct PtyRelay { /* private fields */ }
pub fn scrub_env(cmd: &mut Command);

impl PtyRelay {
    pub fn spawn(
        cmd: Option<&str>,
        cwd: &Path,
        cols: u16,
        rows: u16,
        record_cast: Option<&Path>,
    ) -> anyhow::Result<Self>;
    pub fn write_input(&self, data: &[u8]) -> anyhow::Result<()>;
    pub fn resize(&self, cols: u16, rows: u16) -> anyhow::Result<()>;
    pub fn next_output(&self) -> Option<PtyEvent>;
    pub fn try_next_output(&self) -> Option<PtyEvent>;
    pub fn set_record_input(&self, enabled: bool);
    pub fn record_input(&self) -> bool;
    pub fn pid(&self) -> u32;
    pub fn terminate(&self);
    pub fn is_exited(&self) -> bool;
}
```

## repl

`run_repl` expects the receiver paired with the switcher's event sender, plus a workspace guard for tool operations. It accepts an optional connected session. Interactive use owns stdio and the terminal state. Connection and I/O errors propagate. `parse_permission_choice` maps user input to a backend option or rejection and returns `None` for an unrecognized choice. `parse_subagent_args` returns static usage/argument errors. Provisioning uses the optional authenticated client and reports invalid commands, missing Admin configuration and HTTP failures.

Types from dependencies → [`crates/harness-agent/API.md#AcpSession`](../harness-agent/API.md#acp), → [`crates/harness-agent/API.md#HarnessEvent`](../harness-agent/API.md#acpcallbacks), → [`crates/harness-agent/API.md#PermissionOption`](../harness-agent/API.md#acptypes), → [`crates/harness-agent/API.md#PermissionDecision`](../harness-agent/API.md#acpcallbacks), → [`crates/harness-agent/API.md#SubagentArgs`](../harness-agent/API.md#toolssubagent), → [`crates/harness-core/API.md#WorkspaceGuard`](../harness-core/API.md#workspaceguard).

```rust
pub use crate::session::OutputFilter;
pub use args::{ admin_client_from_env, parse_permission_choice, parse_subagent_args, run_provision_command, };
pub async fn run_repl(
    initial_session: Option<AcpSession>,
    switcher: SessionSwitcher,
    guard: WorkspaceGuard,
    events: mpsc::UnboundedReceiver<HarnessEvent>,
    backend_label: String,
    remote_addr: Option<String>,
    show_thoughts: bool,
) -> anyhow::Result<()>;
pub fn admin_client_from_env() -> anyhow::Result<AdminHttpClient>;
pub async fn run_provision_command(args: &str, admin: Option<&AdminHttpClient>) -> anyhow::Result<()>;
pub fn parse_permission_choice(input: &str, options: &[PermissionOption]) -> Option<PermissionDecision>;
pub fn parse_subagent_args(rest: &str) -> Result<SubagentArgs, &'static str>;
```

## session

`SessionSwitcher` selects remote ACP if `remote_addr` is present, local ACP otherwise. Callers supply the active workspace guard and drain the paired unbounded event receiver. The explicit-event entry points take a per-attempt sender. The ephemeral connection uses auto-read, disables MCP and history, and does not resume. Connection, handshake, backend and I/O failures propagate. The harness-agent handshake sends `hello` with the token, backend pin and workspace path, optionally adding role, model, reasoning, account selection, parent account and requested tools. `harness/account` updates the active remote account. Raw one-shot output includes the remote routing status.

Role/account parsers validate remote selections. Roles normalize aliases and may include a backend suffix; custom or conflicting backend pins are errors. Accounts use the validated profile-name format. `resolve_allowed_tools` rejects simultaneous `--toolset` and `--tools` or an invalid spec. `resolve_session_target` handles a 1-based 1–50 list index or an ID/unique prefix, with errors for empty, missing or ambiguous targets. Model resolution returns an error for invalid or ambiguous picks. Reasoning helpers prefer supported live options where available.

`try_native_compact` returns `None` when unsupported or disabled, `Some(Ok(()))` on success, and `Some(Err(_))` for a failed attempt. The fallback summarizes the transcript through an ephemeral session, creates a replacement, and returns it with the summary and turn count. It can fail on unavailable history, connections, summary generation or seeding. Callers replace the active session only on success. Backend-switch replay helpers derive optional bounded context from history. Permission replies consume the pending sender.

`OutputFilter` derives Clap's `ValueEnum`; `Raw` is the default. Raw streams assistant text to stdout and status/tools/errors and optional thoughts to stderr. Clean streams assistant text and prints errors only to stderr. Final prints accumulated assistant text once and suppresses filter diagnostics. `run_oneshot` rejects interactive permission requests, cancels on Ctrl+C and drains events as the prompt runs. The quota wrapper retries only `InBandQuotaError`, at most four attempts, stopping for a pinned account, custom command or exhausted pool. The standalone binary maps an unhandled in-band quota error to exit 75.

Types from dependencies → [`crates/harness-agent/API.md#HarnessConfig`](../harness-agent/API.md#harnessconfig), → [`crates/harness-agent/API.md#BackendPreset`](../harness-agent/API.md#backendpreset), → [`crates/harness-agent/API.md#AcpSession`](../harness-agent/API.md#acp), → [`crates/harness-agent/API.md#HarnessEvent`](../harness-agent/API.md#acpcallbacks), → [`crates/harness-agent/API.md#PendingPermission`](../harness-agent/API.md#acpcallbacks), → [`crates/harness-agent/API.md#PermissionDecision`](../harness-agent/API.md#acpcallbacks), → [`crates/harness-agent/API.md#HistoryStore`](../harness-agent/API.md#history-cratehistory), → [`crates/harness-agent/API.md#HistoryEntry`](../harness-agent/API.md#history-cratehistory), → [`crates/harness-agent/API.md#HarnessSettings`](../harness-agent/API.md#harnesssettings), → [`crates/harness-agent/API.md#ModelInfo`](../harness-agent/API.md#acptypes), → [`crates/harness-agent/API.md#AccountStore`](../harness-agent/API.md#accounts-mod), → [`crates/harness-agent/API.md#InBandQuotaError`](../harness-agent/API.md#accountsusage), → [`crates/harness-core/API.md#WorkspaceGuard`](../harness-core/API.md#workspaceguard), → [`crates/harness-core/API.md#Toolset`](../harness-core/API.md#toolset), → [`crates/harness-core/API.md#TlsClientOptions`](../harness-core/API.md#tlsclientoptions), → [`crates/harness-core/API.md#PermissionMode`](../harness-core/API.md#permissionmode).

### SessionSwitcher

```rust
#[derive(Clone)]
pub struct SessionSwitcher {
    pub base_config: HarnessConfig,
    pub remote_addr: Option<String>,
    pub remote_token: Option<String>,
    pub remote_tls: Option<TlsClientOptions>,
    pub remote_backend_override: Option<BackendPreset>,
    pub remote_role: Option<String>,
    pub events_tx: mpsc::UnboundedSender<HarnessEvent>,
    pub interactive: bool,
}

impl SessionSwitcher {
    pub async fn connect_initial(&self, guard: &WorkspaceGuard) -> anyhow::Result<AcpSession>;
    pub async fn connect_initial_with_events(
        &self,
        guard: &WorkspaceGuard,
        cfg: &HarnessConfig,
        events_tx: mpsc::UnboundedSender<HarnessEvent>,
    ) -> anyhow::Result<AcpSession>;
    pub async fn connect_session(
        &self,
        guard: &WorkspaceGuard,
        backend: BackendPreset,
        model: Option<String>,
        reasoning: Option<String>,
        permission: PermissionMode,
        resume_session: Option<String>,
        persist_history: bool,
        disable_mcp: bool,
    ) -> anyhow::Result<AcpSession>;
    pub async fn connect_ephemeral_session(
        &self,
        guard: &WorkspaceGuard,
        backend: BackendPreset,
        model: Option<String>,
        reasoning: Option<String>,
        events_tx: mpsc::UnboundedSender<HarnessEvent>,
    ) -> anyhow::Result<AcpSession>;
    pub async fn connect_backend(
        &self,
        guard: &WorkspaceGuard,
        backend: BackendPreset,
        model: Option<String>,
        permission: PermissionMode,
    ) -> anyhow::Result<AcpSession>;
    pub async fn connect_backend_with_reasoning(
        &self,
        guard: &WorkspaceGuard,
        backend: BackendPreset,
        model: Option<String>,
        reasoning: Option<String>,
        permission: PermissionMode,
    ) -> anyhow::Result<AcpSession>;
}

pub fn parse_remote_role_arg(raw: &str) -> anyhow::Result<String>;
pub fn parse_remote_account_arg(raw: &str) -> anyhow::Result<String>;
pub fn resolve_remote_role_and_backend(role: Option<String>, backend: Option<BackendPreset>) -> anyhow::Result<(Option<String>, Option<BackendPreset>)>;
pub fn resolve_allowed_tools(
    toolset: Option<Toolset>,
    tools_spec: Option<&str>,
    default_toolset: Toolset,
) -> anyhow::Result<Vec<String>>;
pub fn resolve_session_target(store: &HistoryStore, raw: &str) -> anyhow::Result<String>;
pub async fn try_native_compact(
    session: &AcpSession,
    settings: &HarnessSettings,
    focus: Option<&str>,
) -> Option<anyhow::Result<()>>;
```

### CompactResult

```rust
pub struct CompactResult {
    pub new_session: AcpSession,
    pub summary: String,
    pub summarizer_label: String,
    pub turn_count: usize,
}
pub async fn compact_active_session(
    session: &AcpSession,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    fallback_turns: &[(String, String)],
    focus: Option<&str>,
) -> anyhow::Result<CompactResult>;
pub fn backends_equivalent(a: BackendPreset, b: BackendPreset) -> bool;
pub fn parse_backend_switch_args(rest: &str) -> anyhow::Result<(BackendPreset, Option<String>)>;
pub fn reasoning_levels_for_session(
    preset: BackendPreset,
    model_id: Option<&str>,
    live_available: &[ModelInfo],
    has_live_config: bool,
) -> Vec<ModelInfo>;
pub fn resolve_compact_target(
    settings: &HarnessSettings,
    active_backend: BackendPreset,
    active_model: Option<&str>,
) -> (BackendPreset, Option<String>);
pub fn compact_reasoning_levels(
    settings: &HarnessSettings,
    active_backend: BackendPreset,
    active_model: Option<&str>,
    live_available: &[ModelInfo],
    has_live_config: bool,
) -> Vec<ModelInfo>;
pub fn resolve_model_target_by_name(
    arg: &str,
    current_preset: BackendPreset,
    live_models: &[ModelInfo],
) -> Result<(Option<BackendPreset>, String), String>;
```

### OutputFilter

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum OutputFilter {
    #[default]
    Raw,
    Clean,
    Final,
}
pub fn format_remote_status_line(backend: BackendPreset, model: Option<&str>, account: Option<&str>) -> String;
pub async fn emit_remote_oneshot_status(session: &AcpSession, output_filter: OutputFilter);
pub async fn run_oneshot(
    mut session: AcpSession,
    mut events: mpsc::UnboundedReceiver<HarnessEvent>,
    prompt: String,
    show_thoughts: bool,
    output_filter: OutputFilter,
) -> anyhow::Result<()>;
pub const MAX_ONESHOT_QUOTA_ATTEMPTS: usize = 4;
pub fn is_account_pool_exhausted_error(err: &anyhow::Error) -> bool;
pub fn local_has_eligible_account_outside(
    store: &AccountStore,
    cfg: &HarnessConfig,
    seen_accounts: &[String],
) -> bool;
pub async fn run_oneshot_with_quota_failover(
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    prompt: String,
    show_thoughts: bool,
    output_filter: OutputFilter,
) -> anyhow::Result<()>;
pub fn split_first_token(s: &str) -> Option<(&str, &str)>;
pub fn respond_permission(pending: PendingPermission, decision: PermissionDecision);
pub fn compact_preview(s: &str, max_chars: usize) -> String;
pub const MODEL_CHANGE_CACHE_NOTICE: &str = "Note: prompt cache will be rebuilt on the next request (full input price).";
pub const REASONING_CHANGE_CACHE_NOTICE: &str = "Note: thinking change may invalidate part of the cache.";
pub fn cache_change_notice(
    has_turns: bool,
    model_changed: bool,
    reasoning_changed: bool,
) -> Option<&'static str>;
pub fn setting_value_changed(current: Option<&str>, requested: &str) -> bool;
pub fn backend_switch_replay_from_entries(entries: &[HistoryEntry], settings: &HarnessSettings) -> Option<String>;
pub fn backend_switch_replay_context(session: &AcpSession) -> Option<String>;
```

## session::file_transfer

The caller runs `check_approval` before opening transfer I/O. Plan denies both directions. Auto-read permits downloads and denies uploads. Ask invokes the `FnMut` callback and requires true. Auto-all permits both. `requires_prompt` returns true for Ask and auto-read uploads. Use the approval check to enforce policy.

Uploads require a regular workspace file at most 32 MiB and should keep its contents stable between hashing and reading. Downloads accept an `IntoIterator<Item = Vec<u8>>` with a 128 KiB chunk cap. The helper strips path components, replaces hostile characters and rejects empty, dot-only or over-200-byte names. It verifies exact bytes and case-insensitive SHA-256, fsyncs and renames a workspace temp file. Size, digest, workspace and I/O errors propagate. The destination suffix avoids existing paths when selected. Concurrent receives of the same name in the same workspace need caller serialization because temp and destination names are selected before the final rename.

The corresponding server RPCs are `remote/file_transfer_start {transfer_id,direction,name,size,sha256,overwrite?}`, `remote/file_transfer_chunk {transfer_id,offset,b64?}`, and `remote/file_transfer_finish {transfer_id,sha256?,total_size?}`. Direction is `upload` or `download`. Chunks use an offset and upload bytes in base64. The helpers prepare and consume local chunks. The server owns remote negotiation and enforcement.

```rust
pub const CHUNK_BYTES: usize = 128 * 1024;
pub const MAX_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction { Upload, Download }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferRequest {
    pub direction: Direction,
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

pub struct UploadSource {
    pub name: String,
    pub size: u64,
    pub sha256: String,
    // Private reader and offset.
}

impl UploadSource {
    pub fn open(guard: &WorkspaceGuard, path: &str) -> anyhow::Result<Self>;
    pub fn next_chunk(&mut self) -> anyhow::Result<Option<Vec<u8>>>;
    pub fn reset(&mut self) -> anyhow::Result<()>;
}

pub fn requires_prompt(mode: PermissionMode, direction: Direction) -> bool;
pub fn check_approval(
    mode: PermissionMode,
    req: &TransferRequest,
    confirm: impl FnMut(&TransferRequest) -> bool,
) -> anyhow::Result<()>;
pub fn sanitize_name(raw: &str) -> anyhow::Result<String>;
pub fn receive_chunks(
    guard: &WorkspaceGuard,
    name: &str,
    size: u64,
    sha256: &str,
    chunks: impl IntoIterator<Item = Vec<u8>>,
) -> anyhow::Result<PathBuf>;
pub fn unique_target(guard: &WorkspaceGuard, name: &str) -> anyhow::Result<PathBuf>;
```

## CLI

- **Standalone `client HOST[:PORT]`** uses `MINI_HARNESS_SERVER` if the positional address is omitted, defaults to port 7878, and brackets bare IPv6 addresses. Connection options are `--token` (environment `MINI_HARNESS_TOKEN`), `--tls`, `--tls-ca PATH`, `--tls-server-name HOST`, and `--tls-insecure` (corresponding `MINI_HARNESS_TLS*` variables). Target options are `--backend`, `--role`, `--account` (select-only), `--model`, `--reasoning`, and `--cwd` (default `.`).
- **Prompt and policy options** are `-p/--prompt`, `--repl`, `--output-filter raw|clean|final`, `--final-only`, `--quiet-tools`, `--permission auto-read|plan|ask|auto-all` (default auto-read), `--allow-agent-tools`, `--toolset`, `--tools`, `--allow-outside-workspace`, `--show-thoughts`, `--no-history`, `--rtk`, and `--no-rtk`. Final-only wins over quiet-tools, which wins over the filter flag. Explicit RTK enable wins over disable, then settings apply. With no prompt, a forced REPL or two terminal streams selects interactive mode. Otherwise one-shot reads stdin and fails on blank input.
- **`ui [bridge options] [-- nvim args]`** takes launcher option `--debug-cinema[=PATH]` and rejects `--shell`. **`nvim-bridge`** accepts `--backend`, `--cmd`, `--model`, `--reasoning`, `--permission`, `--cwd`, `--server`, `--connect`, `--main`, `--fleet-server`, `--admin-url`, `--tls`, `--tls-ca`, `--tls-server-name`, `--tls-insecure`, `--admin-insecure`, `--allow-agent-tools`, `--toolset`, `--tools`, `--allow-outside-workspace`, `--show-thoughts`, `--no-history`, `--no-connect`, `--no-fleet`, `--deny-auto-all`, `--net off|ask|on`, and `--shell WORKER_ID`. Connect conflicts with server and no-connect. Local network policy defaults to ask. Admin URL also comes from `MINI_HARNESS_ADMIN_URL`. The bridge's ACP token comes from `MINI_HARNESS_TOKEN`. Admin/Main auth use their respective environment or one-shot auth files. TLS uses explicit options or the environment fallback.
- **Hidden `mcp-proxy --connect ADDRESS [--tools SPEC]`** or `MINI_HARNESS_MCP_TOOLS` dispatches to the re-exported MCP proxy. Tool definitions, schemas, and protocol are owned by [harness-agent](../harness-agent/API.md#mcp-cratemcp).
- **Workspace CLI** behind root feature `client` uses the same frontend for `ui` and `nvim-bridge`. The root UI additionally parses the human-only `--dangerously-skip-permissions`. `mini_harness connect` supports `-s/--server` as an alternative to positional address, `--effort` as a reasoning alias, and `-r/--resume` or `-c/--continue` for history. `mini_harness main HOST[:PORT]` accepts `--token` (or `MINI_HARNESS_MAIN_TOKEN`) and the shared TLS flags. `mini_harness design` accepts a positional brief or `-p/--prompt`, `--panel`, repeatable `--panelist [ID=]TARGET`, `--chair`, `--read-only`, `--max-rounds`, `--budget-usd`, `--out`, and `--cwd`. Fleet flag parsing lives at the workspace root and calls the [harness-agent fleet API](../harness-agent/API.md#fleet-cratefleet).
