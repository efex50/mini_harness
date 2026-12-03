# crates/harness-diag — architecture

Code-grounded overview of the **harness-diag** package. Scope:
**crates/harness-diag/Cargo.toml**, **src/*.rs**, and **tests/*.rs**.
Cross-crate behavior is identified as a boundary rather than claimed as code in
this crate.

## 1. Purpose & Role in Workspace

**harness-diag** is the in-process diagnostics pipeline: a **tracing** layer that
redacts every captured event, keeps it in a bounded in-memory ring, and
broadcasts it live. It also supplies a panic hook and a Unix guard that turns
stray stdout/stderr writes into log records.

**Zero-bloat design.** This is the only workspace crate that depends on
**tracing-subscriber** as a normal dependency (**client** uses it for tests
only). Other crates, including **harness-core**, use just the **tracing**
facade. Binaries that do not depend on harness-diag, such as **worker-lite**,
therefore do not pick up the subscriber, the ring, or their cost.

The crate does not decide where records are shown or persisted. Console output,
the **bridge-diag.jsonl** file sink, the **/debug** command, and live forwarding
to Neovim all live in **client**. Nothing here writes to stdout or stderr, and
the crate root denies **clippy::print_stdout** and **clippy::print_stderr**.

## 2. Dependencies & Boundaries

| Dependency | Use in this crate |
|---|---|
| **harness-core** | **fleet::redact::redact_secrets** |
| **tracing** | Event, span, and level types |
| **tracing-subscriber** | **Registry**, **Targets** filter, **reload** layer |
| **tokio** | **sync::broadcast** for live subscribers |
| **serde / serde_json** | Record, query, and statistics types; JSONL export |
| **anyhow** | Configuration and installation errors |
| **libc** (Unix only) | **fcntl**, **dup2**, and open flags in **stdio_guard** |
| **tempfile** (dev only) | Crash-log test |

~~~text
harness-core / harness-agent / client / repl-core ... (tracing macros)
  |
  v
Registry -> Targets (reloadable) -> LogLayer -> LogStore
                                                 |-- ring (query / get / export)
                                                 '-- broadcast (subscribe)
                                                        '-- consumers in client
~~~

## 3. Module Map

| Path | Responsibility |
|---|---|
| **src/lib.rs** | **DiagConfig**, capture-spec parsing, **CaptureHandle**, **Diag**, **build_layer**, **init**. |
| **src/record.rs** | **LogLevel**, **LogRecord**, **LogQuery**, **ExportFmt**, **LogStats**. |
| **src/store.rs** | **LogStore**: bounded ring, sequence numbers, counters, broadcast, query, export, UTC formatting. |
| **src/layer.rs** | **LogLayer**: field visiting, bounded formatting, redaction, recursion guard, panic containment, span **tab** inheritance. |
| **src/panic.rs** | **install_panic_hook**. |
| **src/stdio_guard.rs** (Unix) | **take_stdout**, **redirect_stdout_to_logger**, **redirect_stderr_to_logger**. |
| **src/tests.rs** | Unit tests for the pipeline. |

## 4. Architecture

### 4.1 Configuration and installation

**DiagConfig** defaults:

| Field | Default | Meaning |
|---|---|---|
| **capture** | **info,mh=debug** | Comma-separated **Targets** spec |
| **ring_records** | 10,000 | Maximum retained records |
| **ring_bytes** | 4 MiB | Approximate maximum retained bytes |
| **msg_max** | 8 KiB | Cap for a message or field value |
| **broadcast_cap** | 1024 | Live channel capacity |

- **from_env_or_default** takes the capture spec from **MINI_HARNESS_LOG** when
  it is valid; an invalid value is silently ignored here, and the caller can
  explain why through **check_capture**.
- **build_layer** returns the filter-plus-layer stack and a **Diag** without
  touching global state, which is what tests use.
- **init** installs it as the global subscriber and fails if one already exists.
- **CaptureHandle::set** reloads the filter at runtime. An invalid spec leaves
  the previous filter active. **current** returns the normalized spec.

### 4.2 Capture path

**LogLayer** handles **on_new_span**, **on_record**, and **on_event**, each
through one guarded wrapper:

1. A thread-local **IN_LAYER** flag rejects re-entrant events (for example a
   **Debug** implementation that logs while being formatted). They are counted
   in **dropped_reentrant**.
2. **catch_unwind** contains panics raised while formatting; they are counted in
   **dropped_panic**.

Formatting and redaction are bounded and mandatory:

- Values are formatted into a **LimitedWriter** of **msg_max** plus 4 KiB, so
  redaction can see a secret that straddles the cap. If that raw cap was hit,
  the trailing partial word is dropped.
- ANSI CSI sequences are stripped first, then **redact_secrets** runs on the
  text with real newlines.
- Afterwards newlines become **⏎**, other control characters except tab are
  removed, and the result is capped with a **…** suffix.
- A field whose name contains a sensitive word (token, secret, password,
  authorization, api key, private key, cookie, bearer, ...) is replaced with
  **[REDACTED]** without formatting its value. Known usage counters such as
  **input_tokens** and **max_tokens** are exempt.
- Only the **tab** field of a span is read. It is inherited by events inside
  that span; no other span field is formatted.

### 4.3 LogStore

- Records are **Arc<LogRecord>** in a deque. **push** assigns a monotonically
  increasing **seq**, updates counters, evicts oldest records until both the
  count and byte limits hold, and then broadcasts. Evicted records are dropped
  after the lock is released.
- **subscribe** delivers records from now on; a slow receiver sees **Lagged**.
- **query** snapshots under the lock and filters outside it. **LogQuery**
  filters by minimum level, targets (including **::** children),
  case-insensitive substring, start time, **tab**, and newest-N limit.
- **get(seq)** is a binary search. **clear** empties the ring; counters and
  sequence numbers continue.
- **export** writes text (UTC timestamps) or JSONL to a caller-supplied writer.
  Opening files, and their permissions, are the caller's responsibility.

### 4.4 Panic hook

**install_panic_hook(store, pre)** wraps the existing hook. It runs **pre** (for
example restoring the terminal), pushes an **mh::panic** error with a forced
backtrace directly into the store, so no capture filter can hide it, and then
calls the previous hook. Panics contained inside the layer reach only the
previous hook.

### 4.5 stdio_guard (Unix)

- **take_stdout** duplicates fd 1 close-on-exec, giving the caller exclusive use
  of the real stdout.
- **redirect_stdout_to_logger** and **redirect_stderr_to_logger** replace fd 1
  or 2 with a pipe drained by a named thread. Lines become **mh::stray_stdout**
  or **mh::stderr** warnings; lines are split at 8 KiB.
- Multi-line private-key blocks are tracked across lines and collapsed to one
  **[REDACTED]**.
- The optional stderr crash log is appended redacted, opened with
  **O_NOFOLLOW**, required to be a regular file, forced to **0600**, and capped
  at 4 MiB of writes per process.
- Required order: install the subscriber, call **take_stdout**, then redirect,
  all before other threads write. Child processes inheriting fd 1/2 are
  captured too. Output still in the pipe at abort or exit may be lost.

## 5. Public API & Data Flow

| Item | Purpose |
|---|---|
| **init**, **build_layer** | Install, or build, the pipeline |
| **Diag { store, capture }** | Cloneable handles |
| **LogStore** | **subscribe**, **query**, **get**, **clear**, **stats**, **export** |
| **CaptureHandle** | **set**, **current** |
| **LogLayer** | The layer itself, for custom stacks |
| **LogRecord**, **LogLevel**, **LogQuery**, **LogStats**, **ExportFmt** | Data types |
| **install_panic_hook** | Panic capture |
| **stdio_guard** | Unix fd redirection |
| **CAPTURE_ENV**, **DEFAULT_CAPTURE** | **MINI_HARNESS_LOG** and its default |

**LogStats** counters (**total**, **by_level**, drop counts) are cumulative;
**ring_len** and **ring_bytes** describe current contents.

## 6. Invariants

- A record is redacted before it enters the ring or the broadcast channel.
- The ring is bounded by both record count and approximate bytes.
- Logging never recurses on one thread and never propagates a formatting panic.
- The crate itself writes nothing to stdout or stderr.
- Only one global subscriber is installed per process.
- Redaction is pattern and field-name based; it reduces exposure but cannot
  guarantee that every secret format is recognized.

## 7. Testing

- **src/tests.rs** (10): eviction by count and by bytes; query filters; secret
  and sensitive-key redaction; token-counter exemption; caps and control
  characters; panic containment; filter reload; text and JSONL export; panic
  hook.
- **tests/recursion.rs** (1): re-entrant events are dropped and counted, using a
  global subscriber.
- **tests/stdio_guard.rs** (**harness = false**, because it rewires the
  process's own fds): second **init** fails; stray output from this process and
  a child is captured and redacted; crash log content and mode.

Run with **cargo test -p harness-diag**.
