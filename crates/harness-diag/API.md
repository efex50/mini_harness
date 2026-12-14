<!-- synced_at: 970cefe -->
# harness-diag — API

Public contract, verified from `crates/harness-diag/src`. Items in `src/lib.rs` are crate-root
re-exports or root definitions; module items are reachable via their module path. `pub(crate)`
helpers (`LogStore::new`, `LogRecord::approx_bytes`, `sanitize`, `format_utc`, ...) and test helpers
are excluded.

External type links:
- `redact_secrets` → crates/harness-core/API.md#redact_secrets (behavior reference only)

## Crate root (`src/lib.rs`)

### Constants
```rust
pub const CAPTURE_ENV: &str = "MINI_HARNESS_LOG";
pub const DEFAULT_CAPTURE: &str = "info,mh=debug";
```

### `struct DiagConfig`
```rust
pub struct DiagConfig {
    pub capture: String,        // comma-separated Targets spec, e.g. "info,mh=debug"
    pub ring_records: usize,    // max records in the ring (default 10_000)
    pub ring_bytes: usize,      // approx max bytes in the ring (default 4 MiB)
    pub msg_max: usize,         // max bytes of a message/field value (default 8 KiB)
    pub broadcast_cap: usize,   // live channel capacity (default 1024)
}
impl Default for DiagConfig { /* defaults above */ }
impl DiagConfig {
    pub fn from_env_or_default() -> Self;       // captures CAPTURE_ENV when valid
    pub fn check_capture(spec: &str) -> anyhow::Result<()>;
}
```

### `struct CaptureHandle` (`Clone`)
```rust
impl CaptureHandle {
    pub fn set(&self, spec: &str) -> anyhow::Result<()>;  // invalid spec leaves old filter active
    pub fn current(&self) -> String;                      // normalized spec
}
```

### `struct Diag` (`Clone`)
```rust
pub struct Diag { pub store: LogStore, pub capture: CaptureHandle }
```

### `struct LogLayer`
```rust
pub struct LogLayer { /* opaque */ }
impl LogLayer { pub fn new(store: LogStore) -> Self; }
impl<S> tracing_subscriber::Layer<S> for LogLayer where S: Subscriber + for<'a> LookupSpan<'a>;
```
Captures events into a `LogStore`. Use it for custom stacks (see `build_layer`).

### Installation
```rust
pub fn build_layer(
    cfg: DiagConfig,
) -> anyhow::Result<(impl Layer<Registry> + Send + Sync + 'static, Diag)>;
pub fn init(cfg: DiagConfig) -> anyhow::Result<Diag>;
```
`build_layer` builds the filter-plus-layer stack without touching global state; the returned `Diag`
works only while the subscriber is alive. Compose with `registry().with(layer)`.
`init` installs the global subscriber and errors if one already exists.

## Module `record` (`src/record.rs`) — re-exported

### `enum LogLevel`
```rust
pub enum LogLevel { Error, Warn, Info, Debug, Trace } // #[serde(rename_all = "lowercase")]
impl LogLevel { pub fn as_str(self) -> &'static str; } // "ERROR".."TRACE"
impl From<&tracing::Level> for LogLevel;
```
Ordered most-severe (`Error`) to most-verbose (`Trace`).

### `struct LogRecord`
```rust
pub struct LogRecord {
    pub seq: u64,
    pub ts_ms: u64,                                 // ms since Unix epoch
    pub level: LogLevel,
    pub target: String,
    pub file_line: Option<String>,
    pub message: String,
    pub fields: BTreeMap<String, String>,           // event fields + inherited `tab`
    pub scope: Option<String>,                      // enclosing span names, `:`-joined
}
```

### `struct LogQuery`
```rust
#[serde(default)]
pub struct LogQuery {                               // Default; unset members match everything
    pub min_level: Option<LogLevel>,
    pub targets: Vec<String>,                       // each also matches its `::` children
    pub grep: Option<String>,                       // case-insensitive, message/target/fields
    pub since_ms: Option<u64>,
    pub tab: Option<u64>,                           // value of the `tab` field
    pub limit: Option<usize>,                       // newest N matches
}
impl LogQuery { pub fn matches(&self, record: &LogRecord) -> bool; }
```

### `enum ExportFmt`
`Text | Jsonl` (`#[serde(rename_all = "lowercase")]`).

### `struct LogStats`
```rust
pub struct LogStats {                               // Default
    pub total: u64,
    pub by_level: BTreeMap<LogLevel, u64>,
    pub ring_len: usize, pub ring_bytes: usize,
    pub dropped_reentrant: u64, pub dropped_panic: u64,
}
```
Counters are cumulative and survive `clear`; `ring_*` describe current contents.

## Module `store` (`src/store.rs`) — `LogStore` re-exported

```rust
pub struct LogStore { /* opaque, Clone */ }
impl LogStore {
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Arc<LogRecord>>;
    pub fn query(&self, query: &LogQuery) -> Vec<Arc<LogRecord>>;   // oldest first
    pub fn get(&self, seq: u64) -> Option<Arc<LogRecord>>;
    pub fn clear(&self);                                            // counters/seq continue
    pub fn stats(&self) -> LogStats;
    pub fn export<W: Write + ?Sized>(&self, query: &LogQuery, w: &mut W, fmt: ExportFmt)
        -> std::io::Result<usize>;                                  // returns records written
}
```
`subscribe` delivers records captured from now on; a slow receiver observes `Lagged`.

## Module `panic` (`src/panic.rs`) — `install_panic_hook` re-exported

```rust
pub fn install_panic_hook(store: LogStore, pre: impl Fn() + Send + Sync + 'static);
```
Wraps the current panic hook: runs `pre`, records an `mh::panic` error (with a forced backtrace)
directly into `store`, then calls the previous hook.

## Module `stdio_guard` (`src/stdio_guard.rs`, `#[cfg(unix)]`)

```rust
pub fn take_stdout() -> std::io::Result<std::fs::File>;
pub fn redirect_stdout_to_logger() -> std::io::Result<()>;
pub fn redirect_stderr_to_logger(crash_log: Option<std::path::PathBuf>) -> std::io::Result<()>;
```
`redirect_stdout_to_logger` logs lines as `mh::stray_stdout` warnings;
`redirect_stderr_to_logger` logs as `mh::stderr` warnings and, if `crash_log` is given, appends
redacted lines to that `0600` regular file (capped at 4 MiB per process).

## Error conditions & preconditions

- `init` errors if a global subscriber is already installed.
- `DiagConfig::check_capture`, `CaptureHandle::set` and `build_layer` error on an empty or invalid
  capture spec (`level` or `target=level` entries, level one of
  `trace|debug|info|warn|error|off`).
- `redirect_stderr_to_logger` errors if `crash_log` cannot be opened as a regular file with
  `O_NOFOLLOW` or permissions cannot be forced to `0600`.
- `stdio_guard` order: install subscriber → `take_stdout` → redirect, all before other threads
  write.
- Redaction runs before a record enters the ring or broadcast channel; redaction is pattern- and
  field-name based and cannot catch every secret format.
