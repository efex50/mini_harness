# Architecture Plan: `ReplCore` Abstraction, Dual Frontends (Terminal + Native Neovim Buffers) & `tracing` Diagnostics

> **Status: Historical Plan** — This architecture plan has been implemented. See [`crates/repl-core/ARCHITECTURE.md`](../crates/repl-core/ARCHITECTURE.md), [`crates/client/ARCHITECTURE.md`](../crates/client/ARCHITECTURE.md), and [`crates/harness-diag/ARCHITECTURE.md`](../crates/harness-diag/ARCHITECTURE.md) for the current implementation.

> **Status:** ✅ **Implemented** on `feat/nvim-repl-ui` (2026-12-03). Sections 1–8 are the original design; see the two sections below for what was added and where the code differs. Open follow-ups live in [`TODO.md`](../TODO.md).
> **Branch:** `feat/nvim-repl-ui` (separate from `main`)
> **Reviewed with:** `agy/opus` (architecture, IPC, `tracing` safety, migration strategy) & `deepseek/deepseek-flash` (line-by-line `repl.rs`/`nvim_bridge.rs` decomposition & Lua UX audit)
> **Target:** Neovim `>= 0.10`, zero external Neovim plugins, pure embedded Lua + Rust (`crates/repl-core`, `crates/harness-diag`, `crates/client`, `crates/harness-core`)

---

## Implemented Additions Beyond Original Plan

| Addition | Where (`crates/client/`) | Notes |
|---|---|---|
| Vendored `nvzone/volt` dashboard, `<Space>d` (`:MhDashboard`) | `nvim/lua/volt/`, `nvim/volt_dashboard.lua` | Tabs: Overview, Settings, Workers. |
| OpenCode-style grouped model/reasoning picker, `<Space>m` | `nvim/picker.lua` | Grouped by backend; `←`/`→` picks reasoning, `<C-b>` switches backend. |
| Keep-alive floating terminal, `<Space>t` | `nvim/float_term.lua` | A real Neovim terminal job (not the Rust `PtyRelay`); hiding (`<M-t>`, `q`/`<Esc>` in normal mode) keeps it running. |
| Rofi-style 2-stage command palette, `<Space>c` | `nvim/palette.lua` | Command, then argument candidates; `<C-e>` edits in the prompt. |
| Two-pane session resume picker, `<Space>h` | `nvim/init.lua`, `src/nvim_bridge.rs` | `sessions/list`, `sessions/preview`, `sessions/resume`; `<CR>` resumes, `<C-t>` opens in a new tab. |
| Markdown fenced-code highlighting and `<details>` / code folding | `nvim/init.lua`, `nvim/chat.lua` | Uses Neovim's bundled regex syntax files. |
| `ui --debug-cinema[=<path>]` recorder | `src/nvim_launcher.rs` | Native Unix PTY, writes an asciinema v2 `.cast` (`0600`). |
| Auto-persisted diagnostics | `nvim/logger.lua`, `src/diag.rs` | `nvim-ui.jsonl` and `bridge-diag.jsonl` (`WARN`/`ERROR`; `MINI_HARNESS_NO_DIAG_FILE=1` disables) under `$XDG_STATE_HOME/mini_harness/`, falling back to `~/.mini_harness/logs/`. |

Supporting modules: `nvim/store.lua` (Mini-Elm chrome store with a 16 ms dirty-bit coalescer, spinner and unread tab badges) and `nvim/logger.lua`.

## Differences From the Original Design

- The terminal REPL (`crates/client/src/repl.rs`) does **not** run on `ReplCore` yet; only `nvim-bridge` does. There is no `CoreDriver`, no `client/src/term/` module and no I/O-count ratchet, so the "both frontends share 100%" goal and parts of the §7 migration plan are not met.
- `nvim_bridge` is a single file (`src/nvim_bridge.rs`), not a directory.
- Chat highlighting uses regex `syntax=markdown` rather than Treesitter.
- The crate boundaries are as planned: [`crates/repl-core`](../crates/repl-core/ARCHITECTURE.md) and [`crates/harness-diag`](../crates/harness-diag/ARCHITECTURE.md).

---

## 1. Executive Summary & Core Architectural Decisions

Instead of embedding the terminal REPL inside a Neovim `:terminal` buffer (which would require an extra UDS socket, handoff protocol, and `<Esc><Esc>` workarounds), we **abstract the REPL core (`ReplCore`)** cleanly away from terminal I/O and drive **two first-class frontends** plus a **unified `tracing` diagnostics subsystem**:

| # | Concern | Decision | Why |
|---|---|---|---|
| **1** | **Core abstraction** | Extract a Sans-IO **`ReplCore`** (`handle(CoreInput) -> Effects`) + thin async **`CoreDriver`** into a dedicated `crates/repl-core` crate (zero `crossterm`, `#![deny(clippy::print_stdout, clippy::print_stderr)]`). | Compile-time UI-free boundary; golden/property testable with no PTY; both frontends share 100% of slash commands, completion, approvals, history, and streaming state. |
| **2** | **Dual frontends** | **(a) Terminal (`crossterm`)** keeps standalone CLI REPL UX; **(b) Neovim Native Buffer (`nvim-bridge` + pure Lua)** renders a read-only Markdown chat buffer (`mh_chat`) + editable multi-line prompt buffer (`mh_prompt`). | **Zero `<Esc>` conflict**, real Vim editing/yank/search/`gf`/folding/Treesitter syntax highlighting, and a **single NDJSON stdio channel** (no separate UDS socket or handoff needed). |
| **3** | **Multi-tab & servers** | One `nvim-bridge` process hosts **N `CoreActor`s** (1 per Neovim tabpage) over one stdio NDJSON stream with priority writer lanes (`control` > `view` > lossy `bulk`). Local advisory `flock` prevents duplicate session writers across tabs/CLI. | Switch servers/profiles/workers in sidebars or new tabs without breaking active sessions; zero split-brain. |
| **4** | **Diagnostics (`tracing`)** | Add lightweight `tracing` facade (`default-features = false, features = ["std"]`) to `harness-core`, and a dedicated **`crates/harness-diag`** crate (the *only* crate depending on `tracing-subscriber` with `["std", "registry"]`, no `regex`/`env-filter` bloat). | Keeps `worker-lite` tiny; centralizes secret redaction, panic hooks, and `stdio_guard`; separates diagnostics (`tracing`) from user-facing output (`ReplEvent`). |
| **5** | **Frontend log UX** | **Terminal:** `WARN`/`ERROR` printed cleanly *above* the live prompt region + `/debug` interactive log viewer. **Neovim:** live `mh_log` debug buffer with bridge-side filtering, highlights, follow-tail, search, clear, and export. | Logs never corrupt active prompts or the NDJSON RPC stream, and deep debug/trace inspection works in both frontends. |
| **6** | **Interactive `/shell` & Asciinema (`.cast`)** | `PtyRelay` + `AnsiFilter` in Rust feeding `nvim_open_term`; chat turns recorded losslessly as `.mhrec.jsonl` (deterministic `.cast` export); server & local `.cast` playback via `vt100` keyframes + sanitized `nvim_open_term` + floating HUD. | Safe pixel-only playback, fast `O(interval)` seeking on 64 MiB server recordings, and recording works cleanly without a REPL PTY. |

---

## 2. Crate Layout & Process Topology

### 2.1 Process Topology

```text
STANDALONE CLI (crossterm)                       NEOVIM NATIVE FRONTEND (nvim >= 0.10, pure Lua)
┌──────────── mini_harness ───────────────┐      ┌────────── nvim (--clean -i NONE) ──────────────┐
│ term::Frontend                          │      │ rpc.lua ⇄ tabs / chat / prompt / picker / diff │
│  KeyReader ─► LineEditor ──ReplCommand─┐│      │           sidebar / debug / cast / shell       │
│                                        ▼│      └──────────────▲───────────────────┬─────────────┘
│  TermOutput ◄──ReplEvent── CoreActor    │       stdout (NDJSON only)        stdin (NDJSON)
│  (ONLY stdout writer)       │Session    │      ┌──────────────┴── nvim-bridge ────▼─────────────┐
│  ConsoleLogPrinter ◄─ LogStore(diag)    │      │ StdinReader ──► UiActor(AppState) ──► NdjsonW  │
└─────────────────────────────────────────┘      │                  ▲   │try_send        ▲ (lanes)│
                                                 │   TabSink(tab) ──┘   ▼                │        │
                                                 │   CoreActor[1..N] (ReplCore+Driver)   │        │
                                                 │   LogStore ──► LogForwarder ──────────┘        │
                                                 │   PtyRelay / CastPlayer (vt100) ──────┘        │
                                                 └────────────────────────────────────────────────┘
```

### 2.2 Workspace Crate Boundaries

- **`crates/harness-core`** *(existing)*: gains `tracing` facade only (`default-features = false, features = ["std"]`) + extracted `cast.rs` (`.cast` v2 reader/writer/decoder from `recording.rs`). `worker-lite` stays minimal (no `tracing-subscriber`).
- **`crates/harness-diag`** *(new)*: `LogLayer`, `LogStore` (bounded ring + `broadcast`), `LogQuery`, `CaptureHandle` (`reload::Handle<Targets, Registry>`), `install_panic_hook`, Unix `stdio_guard`. **Only** crate depending on `tracing-subscriber`.
- **`crates/repl-core`** *(new)*: Sans-IO `ReplCore`, `CoreDriver`, `ReplCommand` / `ReplEvent` / `UiIntent` / `Effect`, `TranscriptReducer`, `SlashSpec` registry, `CompletionProvider`, `ApprovalQueue`, `HistoryStore`, `SessionLock` (`flock`), path `Confiner`, `.mhrec.jsonl` recorder. **Zero `crossterm` / `std::io::stdout`**.
- **`crates/client`** *(existing)*:
  - `term/` — `crossterm` frontend (`TermOutput` live-region writer, `ConsoleLogPrinter`, `/debug` viewer, inline picker/approval).
  - `nvim_bridge/` — multi-tab `UiActor` hosting `CoreActor[1..N]`, `DeltaCoalescer`, `LogForwarder`, `PtyRelay` + `AnsiFilter`, `CastPlayer` (`vt100`).
  - `nvim/` — embedded pure-Lua runtime (`init.lua`, `rpc.lua`, `chat.lua`, `prompt.lua`, `picker.lua`, `sidebar.lua`, `diff.lua`, `debug.lua`, `cast.lua`, `shell.lua`, `health.lua`).

---

## 3. `ReplCore` Architecture & `repl.rs` Decomposition

### 3.1 Sans-IO Core + Async Driver

```rust
pub enum CoreInput {
    Cmd(ReplCommand),
    Session(SessionEvent),
    Reply(ReqId, Result<SessionReply, SessionError>),
    Timer(TimerToken),
}

pub enum Effect {
    Emit(ReplEvent),
    Session(ReqId, SessionOp),          // SendPrompt, Cancel, Decide, ListModels, SetModel, ...
    Timer { token: TimerToken, after: Duration },
    Persist(PersistOp),                 // O_APPEND JSONL history, atomic settings
    Diag(DiagOp),                       // SetCapture, Clear, Export
}

impl ReplCore {
    pub fn handle(&mut self, input: CoreInput) -> Vec<Effect>; // sync, pure, no I/O
    pub fn completer(&self) -> Arc<dyn CompletionProvider>;
    pub fn snapshot(&self) -> CoreSnapshot;                    // full resync
}
```

- **State machine:** `Idle` → `Turn{Streaming}` ⇄ `Turn{AwaitingApproval(queue)}` → `Idle`; `Cancel` → `Cancelling{5s deadline}` → `Idle` (finalizes open blocks as `Interrupted` and dismisses turn-scoped pickers/diffs).
- **Per-command `BusyPolicy`:** `Immediate` (`/debug`, `/panel`, `/status`, `/help`), `QueueUntilIdle` (plain prompts, cap 8), `Reject` (`/session`, `/server` unless opening a new tab).
- **`TranscriptReducer` invariants (proptest-verified):**
  1. Every `Append` eventually gets exactly one `Finish` (even on cancel/error).
  2. Open blocks keyed by `(turn, call_id | item_idx)` for interleaved parallel tool calls.
  3. Partial UTF-8 buffered so deltas never split mid-codepoint; split-invariant final output.
- **Slash registry + completion:** One `SlashSpec` table drives parsing, `/help`, terminal completion, and the `Catalog` pushed to Neovim (`ReplEvent::Catalog`). Neovim completes `/` commands & cached models/modes locally; only `Path` args round-trip via `repl/complete`.
- **Approvals ("approve what you saw"):** `ApprovalView` carries `{id, tool, summary, diff: Option<{path, old, new, hash}>}`. `Decide` is accepted only if `shown_hash == pending.hash`.

### 3.2 Decomposition Map of Current `crates/client/src/repl.rs` (5,058 lines, 242 I/O calls)

Key existing coupling points identified in code audit and their resolution:

| Existing Area in `repl.rs` | Current Coupling | Target Home |
|---|---|---|
| `Palette`, `StreamState`, `RawModeGuard`, `clear_editor_display`, `render_editor`, `read_interactive_line` (`:53–180, 1211–1671`) | Direct ANSI & crossterm raw-mode I/O | `client::term` (`TermOutput` + `TermFrontend`) |
| `LineEditor`, `sanitize_pasted_text`, width helpers (`:184–586`) | `prev_cursor_row` mixed with editing logic | `repl_core::prompt` (pure editing/history); cursor row stays in `term` |
| `compute_repl_suggestions` (`:588–1209`) | Awaits live `session.models()` per keystroke | Pure `CompletionProvider` over cached `SuggestionSnapshot` / `Catalog` |
| `handle_slash_command` & handlers (`:2180–3902`) | Parse + network + `println!` in one function | `SlashSpec` registry in `repl_core` emitting `Effect`s + semantic `StyledLine`s |
| `handle_permission_prompt` (`:4170–4350`) | Blocking raw-mode coroutine inside turn loop | Non-blocking `ApprovalQueue` + `ReplEvent::ApprovalRequested` + `Effect::ReplyPermission` |
| `tokio::signal::ctrl_c()` (`:1817, 2354, 2752, 3691, 3988`) | Process-global Ctrl-C | Per-tab cancellation token / `ReplCommand::Cancel` |
| `session_turns`, `backend_label`, `events_open` | Duplicated across `repl.rs` & `nvim_bridge.rs` | Single source of truth inside `ReplCore` |

### 3.3 Multi-Tab `nvim-bridge` & Deadlock Prevention

`nvim_bridge.rs` already has a unidirectional `UiActor`/`AppState`, JSON-RPC framing, `exclusive_stdout`, and `build_diff`. We evolve `AppState` from single `UI_SESSION_ID = "s1"` to `tabs: BTreeMap<TabId, TabState>`:
- **Actor-cycle rule (zero deadlocks):**
  - `CoreActor → UiActor`: bounded `.await` (backpressure to TCP/ACP stream).
  - `UiActor → CoreActor`: **always `try_send`** (full queue → `tab_busy` error).
  - `UiActor → NdjsonWriter`: prioritized `biased select!` over 3 lanes: `control` (never dropped), `view` (coalesced every 16–33 ms / 8 KiB, flushed before non-delta events), `bulk` (logs/panels, lossy & counted).
- **Append-only chat patches:** Fix the current `nvim_bridge.rs:540–583` `O(chat_len)` full-prefix diff by tracking `BlockId` extmarks and emitting O(1) tail appends (`nvim_buf_set_text`) for streaming deltas.
- **Local `flock` lock:** `$XDG_RUNTIME_DIR/mini_harness/locks/<sha256(server|session)[..16]>.lock` (`0700` dir, `0600` file, `O_NOFOLLOW | O_CLOEXEC`, never unlinked on drop to avoid inode races). Shared by both CLI and Neovim tabs; contention prompts `focus tab / read-only observer / fork`.

---

## 4. Unified `tracing` Diagnostics Architecture

### 4.1 Crates & Minimal Footprint

```toml
[workspace.dependencies]
tracing            = { version = "0.1", default-features = false, features = ["std"] }
tracing-subscriber = { version = "0.3", default-features = false, features = ["std", "registry"] }
```
- **No `env-filter` (avoids `regex`), no `fmt`/`ansi`, no `tracing-appender`, no `release_max_level_*`** (so `/debug level trace` works in release builds).
- `filter::Targets` + `reload::Layer` provides runtime capture filtering (default `info,mh=debug`).
- `worker-lite` pulls at most the tiny `tracing` facade with zero subscriber overhead.

### 4.2 `LogLayer` & `LogStore` (`crates/harness-diag`)

- **Bounded ring buffer:** 10,000 records **and** 4 MiB byte budget; `LogRecord { seq, ts_ms, level, target, file_line, message, fields, scope }`.
- **Safety guarantees in `on_event`:**
  1. Thread-local `IN_LAYER` recursion guard (`try_with` for thread-exit safety) → re-entrant logs dropped & counted, **impossible to deadlock** even if `harness-core::fleet::redact` logs.
  2. `std::panic::catch_unwind` containment.
  3. `LimitedWriter` caps each message at 8 KiB, strips control chars (`\n` → `⏎`).
  4. **Mandatory redaction:** sensitive field keys (`token|secret|password|authorization|api[_-]?key|cookie|bearer`) replaced with `[REDACTED]`, then `harness_core::fleet::redact` runs on message & remaining values.
  5. Short mutex lock for ring push + `seq` assignment, released **before** non-blocking `broadcast::send`.

### 4.3 Stdout Hygiene in `nvim-bridge`

Before tokio/threads start in `nvim-bridge`:
1. `stdio_guard::take_stdout()` dups fd 1 (`CLOEXEC`) exclusively for `NdjsonWriter`.
2. Redirects fd 1 → logger pipe (`warn!(target: "mh::stray_stdout")`) and fd 2 → logger pipe + `$XDG_STATE_HOME/mini_harness/bridge-stderr.log` (`0600`).
3. `install_panic_hook` logs backtrace via `error!(target: "mh::panic")` + writes redacted ring tail to crash file.
4. Enforced via `#![deny(clippy::print_stdout, clippy::print_stderr)]` across `repl-core`, `harness-diag`, and `client` (allowed only in `client/src/term/output.rs`).

### 4.4 Dual Frontend Presentations

#### A) Terminal Frontend (`crossterm`)
- Single `TermOutput` actor owns a bottom **live region** (`[partial streaming line] + [prompt rows]`).
- `ConsoleLogPrinter` subscribes to `LogStore` (`WARN`/`ERROR` by default): wraps output in `BeginSynchronizedUpdate` → `MoveUp(live_rows)` → `Clear(FromCursorDown)` → print styled log → redraw live region → `EndSynchronizedUpdate`.
- Deduplicates consecutive identical logs `(×N)` and rate-limits to 10 lines/s (`⚠ N more warnings — /debug tail`).
- **`/debug` command (shared parser in `repl-core`):**
  - `/debug` — status (capture spec, console threshold, ring usage, dropped counts, last 20 ≥INFO)
  - `/debug level <trace|debug|info|warn|error> [target]` — live `reload::Handle` update
  - `/debug console <warn|error|off>`
  - `/debug tail [N=50] [-f]` — follow mode until `<C-c>`/`<Esc>`
  - `/debug grep <text> [--level L] [--target T] [--since 5m] [--tab N]`
  - `/debug clear`
  - `/debug export [path] [--json]` — writes redacted ring (`O_CREAT|O_EXCL|O_NOFOLLOW`, `0600`)

#### B) Neovim Native Frontend (`debug.lua`)
- `LogForwarder` task in `nvim-bridge` applies per-subscription `{min_level, targets, grep}`, batches every 100 ms / 256 records, merges duplicates `(×N)`, rate-limits (2k/s sustained, 5k burst), and sends `log/append` via the lossy **`bulk` lane**.
- Excludes `mh::bridge::io*` from live forwarding (prevents write-error feedback loops; still stored in ring).
- Uses `{prev_sent, records}` for gap detection under filtering (`log/resync` → `log/snapshot`); overflow renders `… N suppressed (storm)`.
- When the debug buffer is closed, bridge sends only 1 Hz `log/stats` counters for sidebar badges.
- **Buffer (`mh_log`, `buftype=nofile`, trimmed at 20k lines):** extmark level highlights (`MhError`, `MhWarn`, `MhInfo`, `MhDebug`, `MhTrace`), bottom-only follow-tail (`▼ N new` winbar badge when scrolled up), keys: `1`–`5` / `L` level filter, `T` target filter, `/` native search, `F` follow-tail, `<CR>` record detail float (`log/get`), `gf` confined `file:line`, `C` clear, `E` export.

---

## 5. Neovim Native Buffer UX & Windowing

### 5.1 Multi-Tab Layout

```text
┌ tabline: [1 local·sonnet ●] [2 prod/w3·opus ○] [3 diff:a.rs] ──────────────────────┐
│ chat: mh://t1/chat (RO, mh_chat + markdown TS) │ sidebar (responsive)              │
│   ▍assistant · sonnet · 12:03 · 1.2k tok       │ [1]W [2]Srv [3]Apr [4]Rec [5]L [6]│
│   Markdown + Treesitter fenced code            │ ▾ local                           │
│   ▸ ⚙ shell: cargo test … (42 lines) [fold]    │    ● tab#1 sonnet  idle           │
├────────────────────────────────────────────────┤ ▾ prod (profile)         ✓ 12ms   │
│ winbar: local │ sonnet[high] │ auto-read │ ⠋   │    ▸ worker-3  idle               │
│ prompt: mh://t1/prompt (3–12 lines auto-grow)  │    ▸ recordings (14)              │
│ ❯ /model                                       │ ▸ staging (profile)      ✗ auth   │
└ statusline (laststatus=3): NORMAL/INSERT │ W:3 │ E:0 W:2 │ <Space>? help ──────────┘
```

- **Responsive sidebar:** `≥160` cols → 42-col right/left split; `100–159` cols → 32-col single-panel split (`1`–`6` switches panel); `<100` cols → hidden, opens as 80% floating overlay.
- **Chat buffer (`mh_chat`):**
  - `vim.treesitter.language.register('markdown', 'mh_chat')` → fenced code gets full Treesitter highlighting without attaching user markdown LSPs (e.g. `marksman`).
  - Headers rendered via `virt_lines_above` (yanking gives clean content).
  - CommonMark fence healing (auto-closes unbalanced fences; wraps tool output in N+1 backticks) so one broken block never recolors the buffer.
  - Binary-searched Lua `foldexpr` on tool/thought blocks (`za` / `<CR>` toggles fold); `gf` opens workspace-confined file paths; bottom-only auto-scroll.
- **Prompt buffer (`mh_prompt`, `buftype=nofile`, `modifiable=true`, 3–12 lines auto-grow):**
  - Native Vim Insert/Normal mode (**zero `<Esc>` conflict**!).
  - `<C-p>` / `<C-n>` navigate local history mirror (zero round-trip).
  - `completefunc` (`v:lua.MhComplete`) completes `/slash` commands & cached models/modes locally; async `repl/complete` for file paths.
- **Floating pickers (`picker.lua`):** Generic two-pane float (list + preview, fuzzy filter, 30 ms debounce) serving `/model`, `/mode`, `/backend`, `/role`, `/session`, `/server`.
- **Approvals (`diff.lua`):** Native `diffthis` with origin-tab/window restoration, hash-bound `AllowOnce` / `AllowSession` / `AllowEdited` / `Deny`, works regardless of current mode.
- **Interactive `/shell` & Asciinema (`shell.lua`, `cast.lua`):**
  - Local/remote `/shell` runs through Rust `PtyRelay` + `AnsiFilter` → `nvim_open_term(buf, {on_input=...})` in a split.
  - `.cast` playback runs through Rust `CastPlayer` (`harness-core::cast` + `vt100` keyframes + strict escape sanitizer) → process-less `nvim_open_term` + 1-line floating HUD (`Space` pause, `←/→` ±5s, `Shift+←/→` ±30s, `<>` speed, `0–9` %, `]m`/`[m` markers, `q` quit).

---

## 6. Security & Isolation Invariants

| # | Invariant | Enforcement |
|---|---|---|
| **S1** | **No Neovim RPC server exposed.** | `pcall(vim.fn.serverstop, vim.v.servername)` at startup; never `--listen`; `scrub_env()` strips `NVIM*` from all child processes. |
| **S2** | **Single typed NDJSON channel.** | Closed `enum` RPC schema with `serde(deny_unknown_fields)`; no arbitrary Lua/Ex-command execution. |
| **S3** | **Stdout purity in `nvim-bridge`.** | `stdio_guard` owns fd 1 (`CLOEXEC`); stray stdout/stderr redirected to logger; `#![deny(clippy::print_stdout, clippy::print_stderr)]`. |
| **S4** | **Approve exactly what you saw.** | `ApprovalView.diff.hash` verified on `approval/decide`; stale diffs rejected and re-requested. |
| **S5** | **Path confinement.** | `/open`, `/diff`, and `gf` canonicalize (`realpath`) against tab `workspace_root`; reject non-regular files & >50 MiB; outside-root requires confirm + opens `readonly`. |
| **S6** | **Redacted diagnostics & recordings.** | Sensitive keys + `fleet::redact` applied inside `LogLayer` before ring/broadcast/export; `.cast` `"i"` (input) events off by default. |
| **S7** | **Sanitized terminal/cast streams.** | `AnsiFilter` strips OSC (including OSC 52 clipboard), DCS/APC/PM/SOS, mouse enables, and terminal queries before bytes reach `nvim_open_term`. |
| **S8** | **Isolated Neovim runtime.** | `--clean -i NONE`, `NVIM_APPNAME=mini-harness`, `exrc=false`, `modeline=false`, `noswapfile`, `noundofile`; verified by `:checkhealth mini_harness`. |

---

## 7. Incremental Strangler-Pattern Migration Plan (242 → 0 I/O Ratchet)

A CI ratchet script counts direct terminal I/O calls in `repl.rs` / `core/` and fails if the count ever increases (242 → 0). Every PR compiles and passes all tests:

| PR | Milestone | Scope & Exit Check |
|---|---|---|
| **PR 0** | Characterization harness | Add `ReplIo` seam + scripted `FakeSession` + 20–30 `insta` ANSI snapshots of current REPL behavior. |
| **PR 1** | `tracing` foundation | Add workspace `tracing`/`tracing-subscriber`, create `crates/harness-diag`, init in CLI, migrate debug `eprintln!` sites; CI check verifies `worker-lite` tree unchanged. |
| **PR 2** | `TermOutput` + `/debug` | Single live-region stdout writer, `ConsoleLogPrinter` (WARN/ERROR above prompt + dedup/rate-limit), `LogQuery`, `/debug` command & viewer. |
| **PR 3** | `ReplEvent` + `EventSink` seam | Define API types; `TermSink` calls existing renderers synchronously (byte-identical snapshots); `TeeSink` enables frontend-independent golden tests. |
| **PR 4** | `TranscriptReducer` | Extract pure streaming reducer with proptest invariants (split invariance, `Append`→`Finish` pairing). |
| **PR 5** | Slash registry + `CompletionProvider` | Move slash commands incrementally into `SlashSpec`; shared Rust/Lua completion fixture. |
| **PR 6** | Approvals, pickers, `UiIntent` | Extract `ApprovalQueue` (hash-bound) and `UiIntent`; terminal inline pickers become intent handlers. |
| **PR 7** | Extract `crates/repl-core` | Sans-IO `ReplCore` + `CoreDriver`; `repl.rs` shrinks to `term/frontend.rs`; ratchet = 0 in core, zero `crossterm` in `repl-core`. |
| **PR 8** | Bridge hosts 1 `ReplCore` | `TabState`, `view/patch` (extmark O(1) append), `DeltaCoalescer`, priority writer lanes, `stdio_guard`; Lua `chat.lua` + `prompt.lua`; stdout-hygiene integration test. |
| **PR 9** | Multi-tab + `flock` | `TabId` ↔ tabpage mapping, `ServerPool`, `SessionLock` (`flock`), `try_send` cycle rule; duplicate-lock tests. |
| **PR 10** | Pickers, `diff.lua`, 6-panel sidebar | Floating `picker.lua`, `diff.lua` (`AllowEdited` + origin restore), responsive 6-panel sidebar (`workers`, `servers`, `approvals`, `recordings`, `debug`, `settings`). |
| **PR 11** | Live Neovim `debug` buffer | `LogForwarder`, `log/subscribe`/`resync`/`dropped`, `debug.lua` with highlights/filters/export; 100k-event storm test. |
| **PR 12** | `/shell` & Asciinema (`.cast`) | `PtyRelay` + `AnsiFilter`, `harness-core::cast`, `.mhrec.jsonl` + `.cast` export, `vt100` `CastPlayer` + `cast.lua` HUD; hostile-cast fuzz/corpus tests. |
| **PR 13** | Cleanup & visual verification | Remove legacy single-session chat code, add headless Lua test runner (`nvim --headless -l`) + PTY/PNG visual smoke checks + `:checkhealth mini_harness`. |

---

## 8. Finalized UX Decisions

1. **Prompt send key in Neovim (`prompt.lua`):** Insert `<C-CR>` + Normal `<CR>` submits; Insert `<CR>` inserts a newline (multi-line friendly, with `<S-CR>` / `<C-j>` also inserting a newline; optional `submit_on_enter` setting supported).
2. **Remote worker shell sanitizing:** Default `AnsiFilter` (strips OSC/DCS/APC/PM/SOS while keeping CSI/SGR fidelity for `htop`/`vim`). Standalone terminal REPL remains 100% usable throughout every PR.
3. **Legacy UI removal:** Delete the old `vim.ui.input` chat path cleanly when native `chat.lua` + `prompt.lua` lands (no `--legacy-ui` compatibility flag).
