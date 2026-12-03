# Isolated Neovim UI v2: Embedded REPL, Multi-Server Sidebars, Bidirectional Host RPC & Asciinema

> **Status:** Design Plan (reviewed with `agy/opus` for architecture/security and `deepseek/deepseek-flash` for Lua/REPL UX audit)
> **Target:** Neovim `>= 0.10`, zero external Neovim plugins, pure embedded Lua + Rust (`crates/client`, `crates/harness-core`, `crates/server`)
> **Scope:** Replaces the `vim.ui.input` scratch-buffer chat in `crates/client/nvim/` with our real interactive REPL running inside a Neovim `:terminal` buffer, while turning Neovim into a multi-tab workspace with native pickers, server/profile switching, `diffthis` approvals, and embedded asciinema v2 (`.cast`) recording & playback.

---

## 1. Executive Summary & Core Decisions

| Concern | Decision | Why |
|---|---|---|
| **Primary workspace** | Run the existing interactive REPL (`crates/client/src/repl.rs`, via `MINI_HARNESS_UI=repl`) inside a Neovim `:terminal` buffer (`jobstart{term=true}` on 0.11+, `termopen` on 0.10). | Zero duplication of `/model`, `/mode`, `/settings`, `/primer`, `/compact`, `/role`, `/history`, `/stats`, streaming, or history. Standalone terminal UX stays 100% intact. |
| **Session ownership** | **One owner per ACP session = one REPL process.** `nvim-bridge` runs with `--no-connect` as a read-only control plane, UI broker, sidebar data provider, and `.cast` playback engine. | Eliminates split-brain / duplicate ACP sessions between `nvim-bridge` and REPL. |
| **REPL ↔ Neovim IPC** | **Authenticated out-of-band NDJSON JSON-RPC 2.0 socket hosted by Neovim (`vim.uv.new_pipe()`)** (Unix domain socket in `$XDG_RUNTIME_DIR/mini-harness/` on Unix; named pipe on Windows) with one-shot `0600` handoff token + closed method allowlist. | Fewer moving parts than routing through `nvim-bridge`, while still **rejecting `--listen`/msgpack-rpc** (`$NVIM` leaks to child processes → sandbox escape via `nvim_exec_lua`) and **rejecting OSC escape sequences** (forgeable by untrusted agent/shell/cast bytes). |
| **Terminal escape** | Buffer-local Lua state machine for `<Esc><Esc>` → `<C-\><C-n>` with a configurable 250 ms window + `<C-\><C-r>` raw-mode toggle. | Avoids lowering global `timeoutlen` while keeping single `<Esc>` working for REPL popup dismissal and inner TUIs. |
| **Server/Profile switcher** | Fixed left sidebar (`winfixwidth`, 34 cols; floating overlay `<100` cols) with 6 switchable scratch buffers (`1`–`6`), reading `~/.mini_harness/fleet_profiles.json` (`0600`). | Switch/inspect servers, workers, and recordings without disturbing the active REPL; open new REPL tabs per profile/worker (`t`) or switch current tab (`s`, with confirmation). |
| **Native UI from REPL** | `UiHost` trait in `repl.rs` (`NvimUiHost` wrapping `TerminalUiHost` fallback) + closed `UiMethod` allowlist (`ui/pick`, `ui/open`, `ui/diff`, `ui/panel`, `ui/replay`, `ui/show`, `ui/approve`, `ui/status`). | Typing `/model` in REPL opens a native floating Neovim `modelPicker` with fuzzy filter & preview, returning selection to the REPL; falls back seamlessly to inline text if bridge drops or standalone. |
| **Asciinema v2 (`.cast`)** | Extract shared `cast` module (`harness-core::cast`) from `crates/server/src/admin/recording.rs`. Rust playback engine in `nvim-bridge` (sanitized byte stream + `vt100` keyframes) writing into a process-less `nvim_open_term(buf, {})` + Lua floating HUD. | Safe pixel-only playback (strips OSC 52/DCS/queries), fast seeking, handles 64 MiB server recordings without freezing Lua, and shares exact `.cast` format with server + local REPL `--record`. |

---

## 2. Audit of Current UI Friction (Grounded in Code)

Before adding new capabilities, the following existing gaps in `crates/client/` need fixing:

1. **Modal single-line chat (`crates/client/nvim/init.lua:56-62, 96-109`):** `vim.ui.input` / `vim.ui.select` replace the rich REPL and lose history, multi-line input, completion, reasoning picker, and `/slash` commands.
2. **Broken `open_term` buffer tracking (`crates/client/nvim/panels.lua:152-171`):** Creates a scratch buffer, opens it, then `jobstart(term=true)` creates a second terminal buffer in that window — leaving `bufs.term` pointing at the unused buffer and breaking toggle/visibility/title updates.
3. **Single global session state (`crates/client/nvim/rpc.lua:7-9`, `nvim_bridge.rs:40, 751-758`):** Single `session_id = 's1'` and global Lua state prevent multiple REPL tabs; per-tab state must move to `vim.t.repl` and a bridge tab registry.
4. **Disruptive approval diff UX (`crates/client/nvim/diff.lua:74-102`):** `M.open` refuses when mode ≠ normal (broken while typing in terminal mode!), opens a `tabnew` per approval, and `M.close` deletes buffers without closing the tab or restoring origin window/insert mode.
5. **Approvals coupled to bridge (`crates/client/src/repl.rs:4170`):** When the REPL owns the session, `handle_permission_prompt` needs `WorkspaceGuard` so it can call `build_diff` and delegate approvals to Neovim's `diffthis` UI.
6. **Hardcoded 4-file Lua bundle (`crates/client/src/nvim_launcher.rs:15-20`):** Needs to embed the new modular Lua files (`term.lua`, `picker.lua`, `sidebar.lua`, `cast.lua`, `winbar.lua`) and set `MINI_HARNESS_UI=repl` (already respected by `src/main.rs:1082-1095`).
7. **Unexposed server recordings & profiles:** Server already exposes `GET /api/recordings` and `GET /api/recordings/{id}` (`crates/server/src/admin/api.rs:4540-4584`, admin RBAC) and client already has `~/.mini_harness/fleet_profiles.json` (`harness-agent/src/fleet/profiles.rs`), but neither is wired into the Neovim UI yet.

---

## 3. Process & IPC Architecture

### 3.1 Topology

```text
┌─────────────────── Neovim (--clean -i NONE, NVIM_APPNAME=mini-harness) ───────────────────┐
│  init.lua  (serverstop, layout, tabline, winbar, keymaps)                                 │
│  rpc.lua   (NDJSON over job stdio ◄─────────────────────────────┐)                        │
│  sidebar.lua (1:workers 2:servers 3:approvals 4:recordings 5:logs 6:settings)             │
│  picker.lua (generic fuzzy list + preview float) · diff.lua · cast.lua (HUD)              │
│                                                                                           │
│  ┌─ Tab 1: :terminal (pty) ─┐  ┌─ Tab 2: :terminal (pty) ─┐  ┌─ Cast Float/Tab ────────┐ │
│  │ mini_harness (local REPL)│  │ mini_harness connect prod │  │ nvim_open_term (no pty) │ │
│  └────────────┬─────────────┘  └────────────┬─────────────┘  └────────────▲────────────┘ │
└───────────────┼─────────────────────────────┼─────────────────────────────┼──────────────┘
                │ pty (keys & display ONLY)   │ pty                         │ stdio NDJSON
                ▼                             ▼                             │
       ┌─────────────────┐           ┌─────────────────┐           ┌────────┴───────────────┐
       │  REPL #1 (local)│── UDS ───►│  REPL #2 (prod) │── UDS ───►│ nvim-bridge            │
       │  UiClient task  │ (0600 +   │  UiClient task  │ (0600 +   │ (--no-connect)         │
       │  owns ACP sess  │  token)   │  owns ACP sess  │  token)   │ • UI socket broker     │
       └────────┬────────┘           └────────┬────────┘           │ • schema/path guard    │
                ▼                             ▼                    │ • fleet/admin reader   │
          Local ACP                     Remote Server              │ • tab registry         │
                                                                   │ • mh-cast player eng.  │
                                                                   └────────────────────────┘
```

### 3.2 Bootstrap & Authenticated Handoff

1. **Disable Neovim's built-in RPC server:** At the top of `init.lua`, run `pcall(vim.fn.serverstop, vim.v.servername)`. Never pass `--listen`.
2. **Bridge creates per-tab rendezvous:**
   - Runtime dir: `$XDG_RUNTIME_DIR/mini-harness/` (fallback `~/.mini_harness/run/`), created `0700`, verified via `lstat` (not a symlink, owned by current UID). Never inside workspace or `/tmp` (so `bwrap` sandboxes cannot reach it).
   - Socket: `ui-<bridge-pid>-<128bit-rand>.sock` bound under `umask 077` (`0600`).
   - One-shot handoff file: `handoff-<tab_id>-<rand>.json` (`O_CREAT|O_EXCL`, `0600`) containing `{sock, token (256-bit), tab_id, proto: "mh-ui/1"}`.
3. **Lua spawns REPL terminal:**
   - Strips `NVIM`, `NVIM_LISTEN_ADDRESS`, `MINI_HARNESS_UI_HANDOFF` from env; injects only `MINI_HARNESS_UI_HANDOFF=<path>`, `MINI_HARNESS_UI=repl`, `TERM=xterm-256color`, `COLORTERM=truecolor`.
   - Tokens are **never** passed on `argv` or in env vars — remote tabs receive `--profile <name>` and read `~/.mini_harness/fleet_profiles.json` (`0600`) themselves.
4. **REPL early startup (before threads/tokio):**
   - Reads handoff file, immediately `unlink`s it, removes `MINI_HARNESS_UI_HANDOFF`, `NVIM`, `NVIM_LISTEN_ADDRESS` from its own process env.
   - All subprocess spawners (shell tool, subagents, fleet exec) call a central `scrub_env()`.
5. **Handshake:**
   - Bridge checks peer credentials (`SO_PEERCRED` on Linux, `getpeereid` on macOS, creator-only ACL + `reject_remote_clients` on Windows).
   - REPL sends `hello {proto, token, tab_id, pid, workspace_root, capabilities}`.
   - Bridge validates token in constant time, marks it consumed (1 live connection per tab), returns `{capabilities, resume_ticket}` (in-memory only, for bridge-restart reconnect).
   - **Detection rule:** UI mode is active **only** if handoff + handshake succeed (never sniff `$NVIM` or `$TERM`).

### 3.3 Bidirectional JSON-RPC 2.0 Protocol (NDJSON, max 1 MiB/line)

```jsonc
// REPL -> bridge -> Neovim (requests awaiting user result)
{"jsonrpc":"2.0","id":7,"method":"ui/pick","params":{
  "kind":"model","title":"Select model","current":"sonnet",
  "items":[{"id":"sonnet","label":"claude-sonnet","detail":"200k ctx","preview":["..."]}],
  "timeout_ms":120000}}
{"jsonrpc":"2.0","id":8,"method":"ui/open","params":{"path":"src/lib.rs","line":42,"split":"vertical"}}
{"jsonrpc":"2.0","id":9,"method":"ui/diff","params":{"left":{"path":"a.rs"},"right":{"content":"...","name":"proposed"}}}
{"jsonrpc":"2.0","id":10,"method":"ui/approve","params":{"title":"edit src/a.rs","kind":"edit","summary":"...","options":[...],"diff":{...}}}
{"jsonrpc":"2.0","id":11,"method":"ui/panel","params":{"panel":"workers","action":"toggle"}}
{"jsonrpc":"2.0","id":12,"method":"ui/replay","params":{"source":{"remote":{"profile":"prod","id":"rec_123"}}}}
{"jsonrpc":"2.0","id":13,"method":"ui/show","params":{"title":"/history","filetype":"markdown","lines":["..."]}}

// REPL -> bridge (notifications)
{"jsonrpc":"2.0","method":"ui/status","params":{"target":"local","backend":"claude","model":"sonnet","mode":"auto-read","tokens":12345,"busy":true,"recording":false}}
{"jsonrpc":"2.0","method":"session/changed","params":{"session_id":"s_abc","target":"profile:prod"}}
{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":7}}

// bridge -> REPL (Neovim-originated user intent)
{"jsonrpc":"2.0","id":"n1","method":"repl/submit","params":{"text":"multi-line prompt from compose float"}}
{"jsonrpc":"2.0","id":"n2","method":"repl/attach","params":{"path":"src/lib.rs","start_line":10,"end_line":42,"text":"..."}}
{"jsonrpc":"2.0","id":"n3","method":"repl/switchTarget","params":{"profile":"staging","confirm":true}}
{"jsonrpc":"2.0","method":"ui/shutdown","params":{}}
```

### 3.4 Deadlock-Free Request/Response & Fallbacks

- **REPL (`UiClient` task):** Dedicated tokio task holds the socket + `HashMap<id, oneshot::Sender>`. Slash commands call a `UiHost` trait (`NvimUiHost` wrapping `TerminalUiHost`).
- While waiting on a Neovim modal (e.g., `/model` picker):
  - `tokio::select!` races `rx`, `sleep(timeout)`, and `SIGINT` (`Ctrl-C` sends `$/cancelRequest` to close the float).
  - A `host_modal` flag pauses background stream printing so terminal output doesn't interleave behind the float.
  - On socket drop, timeout, or bridge crash → `NvimUiHost` logs one warning line and falls back cleanly to `TerminalUiHost` (existing inline text UX).
- **Bridge:** Never blocks on Neovim; forwards requests with correlation IDs and receives `ui/result` notifications asynchronously.
- **Neovim:** Lua handlers only open floats and register callbacks (never `vim.fn.input`, `vim.wait`, or `getchar` loops). Closing any float restores the origin window/tab and calls `vim.schedule(vim.cmd.startinsert)` if origin was a terminal buffer.

---

## 4. Windowing, Layout & Terminal Ergonomics

### 4.1 Multi-Tab & Sidebar Layout

```text
┌ tabline (showtabline=2): [1 local·sonnet ●] [2 prod/w3·opus ○ rec●] [3 diff:a.rs] ────┐
├ winbar: local │ claude/sonnet[high] │ auto-read │ 12.3k tok │ ⧗ busy │ W:3 │ rec ● ───┤
│ Sidebar (34 cols, winfixwidth)    │                                                    │
│ [1]W [2]Srv [3]Apr [4]Rec [5]L [6]│   REPL Terminal Buffer (buftype=terminal)          │
│ ▾ local                           │   > /model                                         │
│    ● repl#1 claude/sonnet  s_abc  │   ┌ model picker ─────────┐ ┌ preview ──────────┐ │
│ ▾ prod (profile)          ✓ 12ms  │   │ > sonnet-4.5  claude *│ │ ctx: 200k         │ │
│    ▸ worker-3  idle               │   │   deepseek    opencode│ │ reasoning: high   │ │
│    ▸ recordings (14)              │   └───────────────────────┘ └───────────────────┘ │
│ ▸ staging (profile)       ✗ auth  │                                                    │
├───────────────────────────────────┴────────────────────────────────────────────────────┤
│ statusline (laststatus=3): TERM/NORMAL/RAW │ ui-link ✓ │ <Esc><Esc> normal · <C-\>?   │
└────────────────────────────────────────────────────────────────────────────────────────┘
```

- **Global options (`init.lua`):** `showtabline=2`, `laststatus=3`, `termguicolors=true`, `splitkeep="screen"`, `mouse="a"`, `scrollback=100000`, `ttimeoutlen=10`, `exrc=false`, `modeline=false`, `modelineexpr=false`, `swapfile=false`, `undofile=false`, `shadafile="NONE"`.
- **Responsive sidebar:** Fixed left split (`winfixwidth=true`, width `min(34, columns/4)`) on wide terminals; switches to a **floating overlay** when `columns < 100` so the REPL PTY width never reflows.
- **Sidebar panels (`1`–`6`):**
  1. `workers` — live fleet workers (`<CR>`/`t` remote shell, `i` inspect float, `d` drain, `R` refresh).
  2. `servers` — `~/.mini_harness/fleet_profiles.json` + local (`t` open new REPL tab for profile/worker, `s` switch current tab target with confirmation, `<CR>`/`i` inspect latency/auth/workers).
  3. `approvals` — pending approvals across REPL tabs (`<CR>` open `diffthis`, `a`/`s`/`r` allow once/session/reject).
  4. `recordings` — local casts + server `GET /api/recordings` (`<CR>`/`p` play in Neovim cast player, `i` header/metadata, `d` delete local).
  5. `logs` — bridge & host RPC diagnostics (`g` tail, `/` filter).
  6. `settings` — harness settings summary (`e` edit `settings.json`).
- **Duplicate session protection:** Selecting a target/session already owned by a live tab focuses that tab instead; across Neovim instances, REPL acquires an advisory `flock` on `~/.mini_harness/locks/session-<id>.lock`.
- **Dead tab handling:** On `on_exit` / `TermClose`, mark tab `[exited N]`, preserve scrollback, and show virtual-text footer `[exited 0] r restart · q close`.
- **Resize safety:** `BufWinEnter` guard prevents showing the same REPL terminal in two windows simultaneously (avoids Neovim shrinking PTY to the smallest window).

### 4.2 `<Esc><Esc>` State Machine & Keymaps

Instead of a global `tnoremap <Esc><Esc>` (which relies on global `timeoutlen` and hurts normal-mode mappings), attach a **buffer-local 250 ms Lua state machine** to every REPL terminal buffer:

- Single `<Esc>`: starts a 250 ms `vim.uv` timer; if no second `<Esc>` arrives, forwards `\27` directly to the terminal channel via `nvim_chan_send`.
- Second `<Esc>` within 250 ms: cancels timer and feeds `<C-\><C-n>` to enter Normal mode (copy/search mode: `/`, `v`, `y`).
- **Raw mode toggle (`<C-\><C-r>`):** sets `b:mh_raw = true` for immediate single-`<Esc>` passthrough (for nested full-screen programs like `/shell vim`); winbar shows `RAW`. Built-in `<C-\><C-n>` always works as guaranteed escape.
- **Terminal-mode keymaps (minimal to avoid clashes):**
  - `<Esc><Esc>` → Normal mode
  - `<C-\><C-r>` → Toggle raw mode
  - `<C-\>c` → Open multi-line Markdown compose float (`<C-CR>` submits via `repl/submit`, avoiding bracketed-paste breakout)
  - `<C-\>1`–`<C-\>9` → Switch REPL tabs
  - `<C-\>?` → Floating keymap cheat sheet
- **Normal-mode keymaps (`<leader>` = `<Space>`):**
  - `<Space>1`–`6` → Toggle/focus sidebar panel (`workers`, `servers`, `approvals`, `recordings`, `logs`, `settings`)
  - `<Space>b` → Toggle sidebar visibility
  - `<Space>s` (Visual mode in file buffer) → Send selection to active REPL (`repl/attach`)
  - `<Space>r` → Refresh active sidebar panel

### 4.3 Native Floating Picker (`picker.lua`)

Single reusable two-pane float (list + preview; stacks vertically if `<100` cols) backed by `ui/pick`:
- Zero domain logic in Lua: REPL sends `{kind, title, current, items[{id, label, detail, preview}]}`.
- Lua subsequence fuzzy filter over `label + detail` (capped at 5,000 items, 200 rendered rows), extmark match highlighting, 30 ms debounced preview update.
- Keys: `<CR>` select, `<Esc>`/`q` cancel (`{cancelled: true}`), `<C-n>`/`<C-p>`/arrows navigate, `<C-d>`/`<C-u>` page.

### 4.4 REPL Slash-Command Delegation (`repl.rs`)

| Command | With Neovim Host | Standalone / Fallback |
|---|---|---|
| `/model` (no args) | `ui/pick` (model + reasoning preview) → reuses `handle_model_command` | Existing grouped text list |
| `/mode` (no args) | `ui/pick` (`plan`, `auto-read`, `ask`, `auto-all`) | Existing usage text |
| `/backend` (no args) | `ui/pick` (installed backends) | Existing backend list |
| `/role` / `/session` (no args) | `ui/pick` (roles / saved sessions with preview) | Existing text list |
| `/workers` / `/fleet` (no args) | `ui/panel` (`workers`) | Existing workers table |
| `/servers` / `/profile` (new) | `ui/panel` (`servers`) or `ui/pick` | Profile list text |
| `/open <path>` (new) | `ui/open` (opens file in vertical split, workspace-confined) | Hint to use `/read` |
| `/diff [path]` (new) | `ui/diff` (native `diffthis` split/tab with origin restore) | Inline diff summary |
| `/recordings` / `/replay <id\|file>` (new) | `ui/panel` (`recordings`) / `ui/replay` (cast player float) | Cast directory / CLI hint |
| `/record start\|stop` (new) | Local `TeeWriter` cast recording + winbar `rec ●` | Local `.cast` file recording (works standalone too) |
| `/history` / `/thoughts` / `/stats` / `/primer` | Optional `ui/show` scratch viewer (or inline) | Existing inline output |
| Permission approvals (`handle_permission_prompt`) | `ui/approve` (opens `diffthis` + `a`/`s`/`r` prompt) | Existing inline `[y/n/a]` prompt |

---

## 5. Embedded Asciinema v2 (`.cast`) Architecture

### 5.1 Shared `harness-core::cast` Module

Extract `Utf8ChunkDecoder` and `CastWriterState` from `crates/server/src/admin/recording.rs` into `crates/harness-core/src/cast.rs` (header validation, `o`/`i`/`m`/`r` events, streaming reader with 64 MiB & line limits, writer). Shared by:
- `crates/server` (remote shell recording — no behavior change),
- `crates/client` REPL (`--record <path>` / `/record start|stop` via `TeeWriter` around stdout; **`i` input events off by default** so typed secrets are never recorded; approvals logged as `m` markers),
- `crates/client` `nvim-bridge` (playback engine).

### 5.2 Rust Playback Engine + Process-Less `nvim_open_term`

- **Why Rust engine in `nvim-bridge` (not `asciinema play` CLI or pure Lua):**
  - Zero external CLI dependency.
  - Handles 64 MiB server `.cast` files incrementally without loading giant tables into Lua.
  - **Keyframe seeking (`vt100` crate):** snapshots terminal screen every N seconds / M bytes; seeking sends RIS (`\ec`) + nearest keyframe `state_formatted()` + delta events → `O(interval)` instead of `O(file)`.
  - **Strict escape-sequence sanitizer (before bytes reach libvterm):** allowlists printable UTF-8, BS/HT/LF/CR, CSI cursor/erase/SGR/scroll-region, DEC private modes 25/1049/47/7, and charset designators. **Drops** all OSC (including OSC 52 clipboard, title, OSC 7/8/133), DCS/APC/PM/SOS, mouse-tracking enables, bracketed-paste enables, and terminal query sequences (DECRQSS).
- **Neovim rendering:**
  - Lua creates a scratch buffer + `nvim_open_term(buf, { on_input = function() end })` (no child process, no PTY).
  - Bridge streams sanitized frames (`cast/write`) at ≤60 fps (16 ms coalescing); Lua calls `pcall(vim.api.nvim_chan_send, chan, bytes)`.
  - Player stays in **Normal mode** with a 1-line **floating HUD** anchored below:
    ```text
    ▶ 01:12.4 / 03:45.0  ━━━━━━━━━●──────────────  1.5×  idle≤2s  ⚑3   [␣]pause [←→]±5s [⇧←→]±30s [<>]speed [0-9]% []m]marker [q]quit
    ```
  - Bridge pushes `cast/state` at 4 Hz; `m` markers populate the location list (`]m` / `[m`).
- **Remote source:** Bridge fetches `GET /api/recordings/{id}` using the profile's admin credentials, streams to `~/.mini_harness/cache/casts/<server>/<id>.cast` (`0600`, 1 GiB LRU cap), and supports progressive playback while downloading.

---

## 6. Security & Isolation Invariants

| # | Invariant | Enforcement & Verification |
|---|---|---|
| **S1** | **Terminal bytes never trigger actions.** | Zero `TermRequest`/OSC action handlers. Test: mock agent prints forged OSC, JSON-RPC, and `/open ~/.ssh/id_rsa`; assert zero `ui/*` calls. |
| **S2** | **Only user-typed input triggers UI requests.** | Slash command parser accepts only `InputSource::User`; agent-initiated diffs go through `handle_permission_prompt`. |
| **S3** | **No Neovim RPC server reachable.** | `serverstop(v:servername)` at startup; never `--listen`; scrub `NVIM*` & `MINI_HARNESS_UI*` in `scrub_env()`. Test: `/shell env` inside REPL shows none. |
| **S4** | **Socket & handoff hygiene.** | `$XDG_RUNTIME_DIR/mini-harness/` (`0700`, `lstat` UID check), socket `0600`, `SO_PEERCRED` UID check, one-shot `O_EXCL` `0600` handoff unlinked on read, constant-time 256-bit token compare. Test: `bwrap` shell gets `ENOENT`. |
| **S5** | **Closed capability allowlist.** | `enum UiMethod` with `#[serde(deny_unknown_fields)]`; never a generic Lua/Ex-command/keys method. |
| **S6** | **Data stays data in Lua.** | Strip C1/control/bidi-override chars from labels; open files via `vim.cmd.edit({ args = { path } })`, never string concatenation; cap picker ≤5,000 items, `ui/show` ≤1 MiB. |
| **S7** | **Path confinement for `/open` & `/diff`.** | Canonicalize (`realpath`) against handshake `workspace_root`; reject non-regular files (devices/FIFOs/sockets) and files >50 MiB; outside-root requires native confirm + opens `readonly`. |
| **S8** | **Cast files only change pixels.** | Strict allowlist sanitizer + process-less `nvim_open_term` + 64 MiB cap + hostile `.cast` corpus tests (OSC 52, DCS, queries). |
| **S9** | **No credential leakage.** | Profile tokens read from `0600` file by bridge/REPL directly — never on `argv`, terminal env, Neovim vars, or logs. |
| **S10** | **Isolated runtime preserved.** | `--clean -i NONE`, `NVIM_APPNAME=mini-harness`, `exrc=false`, `modeline=false`, `noswapfile`, `noundofile`; verified by `:MhHealth`. |

---

## 7. Phased Implementation Plan

| Milestone | Scope | Key Deliverables |
|---|---|---|
| **M0 — Groundwork** | Shared primitives & traits | Extract `crates/harness-core/src/cast.rs` from `recording.rs`; add `UiHost` trait (`TerminalUiHost` default) in `repl.rs`; add central `scrub_env()`; add `open_term` 0.10/0.11+ Lua shim; fix `panels.lua` `open_term` bug. |
| **M1 — Embedded REPL & Terminal UX** | Immediate UX win | Launch real REPL (`MINI_HARNESS_UI=repl`) in `:terminal` by default (keep old chat behind `--legacy-chat` temporarily); `serverstop`; `<Esc><Esc>` 250 ms state machine + `<C-\><C-r>` raw toggle; auto-insert, scrollback, OSC 52, `winbar`/`tabline`/`statusline` skeleton. |
| **M2 — Secure UI Host Channel** | Rust broker + REPL client | `nvim-bridge --no-connect` UDS/named-pipe broker, handoff/token/`SO_PEERCRED` auth, `UiClient` task in `repl.rs`, `ui/status` & `session/changed` feeding winbar; security tests S1–S5 (including `bwrap` isolation test). |
| **M3 — Native Pickers, Diff & Compose** | Bidirectional REPL ↔ Neovim | `picker.lua` (`ui/pick`) wired to `/model`, `/mode`, `/backend`, `/role`, `/session`; `ui/open` (confined), `ui/diff` + `ui/approve` (refactor `diff.lua` with origin-tab/insert restore); `ui/show`; `<C-\>c` compose float (`repl/submit`) & visual `<leader>s` (`repl/attach`). |
| **M4 — Multi-Tab & Server/Profile Switcher** | Fleet & profile UX | Bridge tab registry; 6-panel responsive sidebar (`workers`, `servers`, `approvals`, `recordings`, `logs`, `settings`); spawn new REPL tabs via `--profile`/`--worker`; `repl/switchTarget` with confirm; duplicate-session focus + `flock`; dead-tab restart footer. |
| **M5 — Local Asciinema Player** | Cast engine & HUD | Rust playback engine in `nvim-bridge` (streaming reader, sanitizer, `vt100` keyframes, clock/speed/idle limit) + `cast.lua` (`nvim_open_term` + floating HUD + marker loclist); `:MhReplay` & `/replay <file>`; hostile `.cast` test suite. |
| **M6 — Remote Replay & Live Recording** | End-to-end recordings | Fetch `GET /api/recordings` & `/api/recordings/{id}` (admin RBAC) into `0600` LRU cache with progressive playback; REPL `--record` / `/record start\|stop` via `TeeWriter` (input off by default) + winbar `rec ●`. |
| **M7 — Hardening & Polish** | Verification & docs | Headless Neovim Lua tests (`nvim --headless -l`), protocol/cast fuzz targets, `:MhHealth` self-check, `<C-\>?` cheat sheet float. |

---

## 8. Finalized Decisions

1. **Socket host:** **Neovim (`vim.uv.new_pipe()`)** — fewer moving parts; Neovim still disables its built-in server (`serverstop(v:servername)`), enforces `0700`/`0600` runtime dir/socket + one-shot `0600` handoff token + closed method allowlist + path canonicalization/confinement.
2. **Single `<Esc>` delay:** **250 ms `<Esc><Esc>`** (configurable, buffer-local state machine) + `<C-\><C-r>` raw-mode toggle for nested TUIs.
3. **`vt100` crate dependency:** **Include `vt100`** in `crates/client` for `O(interval)` keyframe seeking on large (up to 64 MiB) `.cast` recordings.
4. **Duplicate session lock:** **Local advisory `flock`** (`~/.mini_harness/locks/session-<id>.lock`) is sufficient for now; server-side lease deferred.
