# crates/client — architecture

Code-grounded overview of the **client** package (the **client** binary and its
library). Scope: **crates/client/Cargo.toml**, **src/*.rs**, and
**nvim/\*\*/\*.lua**. Cross-crate behavior is identified as a boundary rather than
claimed as code in this crate.

## 1. Purpose & Role in Workspace

**client** is the operator-facing frontend for the ACP harness. It provides:

- an interactive terminal REPL and a non-interactive one-shot prompt mode;
- an isolated, multi-tab Neovim UI, with an embedded Lua runtime and a Rust
  NDJSON bridge;
- recording playback, interactive PTY shells, and diagnostics for that UI;
- library surfaces for remote connection switching, one-shot filtering,
  native or summarizer-based compaction, and serve/connect file transfer;
- a re-export of the harness-agent fleet surface used by the workspace-level
  fleet CLI.

It does **not** implement agents, ACP protocol internals, backends, the fleet
server, or workers. Those live in **harness-agent**, **harness-core**, and other
crates. Frontend-independent REPL logic lives in **repl-core** and the log
pipeline in **harness-diag**.

The workspace root package **mini_harness** depends on this crate behind its
**client** feature and re-exports it. In other words, this crate is the
implementation of the root binary's interactive/UI side.

Connection posture:

- The REPL and one-shot CLI are **remote-first**: the normal CLI requires a
  server address and always populates **SessionSwitcher.remote_addr**.
- The Neovim UI can run **locally** when **--server** is omitted, or remotely
  when it is supplied.

## 2. Dependencies & Boundaries

Dependencies from **crates/client/Cargo.toml**:

| Dependency | Use in this crate |
|---|---|
| **harness-core** | permission modes, **rpc** types, TLS options, fleet helpers, **cast**, **console** |
| **harness-agent** | **acp**, **backends**, **config**, **fleet**, **history**, **mcp**, **primer**, **settings**, **tools** |
| **harness-diag** | log store, capture handle, panic hook, **stdio_guard** |
| **workflow-core** | **DesignLoop** effects run by **design.rs** |
| **repl-core** | **ReplCore**, approvals, session locks, path confinement, recording (bridge only) |
| **anyhow** | Error propagation at CLI and I/O boundaries |
| **clap** | CLI and bridge argument parsing; environment fallbacks |
| **crossterm** | Raw-mode keyboard input, key events, bracketed paste |
| **futures-util** | Event stream handling in the REPL |
| **ring** | SHA-256 for the runtime bundle hash and upload hashing |
| **serde / serde_json** | Bridge wire types, panel data, log records |
| **tokio** | Async runtime; **fs** feature for bridge stdout |
| **tracing** | Diagnostics events |
| **unicode-segmentation / unicode-width** | Line editing and cell widths |
| **vt100** | Terminal state for cast keyframes |
| **libc** (Unix only) | PTYs, signals, permission checks |
| **tempfile**, **tracing-subscriber** (dev only) | Tests |

Boundary shape:

~~~text
client (REPL / one-shot / Neovim bridge)
  |-- harness-core / harness-agent: sessions, tools, fleet, TLS, cast format
  |-- repl-core: per-tab state machine (bridge)
  |-- harness-diag: capture, store, panic hook, fd guard
  |-- child process: nvim (UI only)
  |-- child process: nvim-bridge (spawned by the Lua UI)
  |-- child processes: PTY shells, git diff
  |-- remote network: ACP bridge server, fleet ctl server (TCP/TLS)
  '-- hidden mcp-proxy command -> client::mcp::run_mcp_proxy_stdio
~~~

Key boundary facts:

- **src/lib.rs** is a facade: fourteen public modules plus re-exports of
  **harness_agent** and **harness_core** modules.
- The crate has no dependency on **server** or **worker**.
- All 35 Lua files are compiled into the binary with **include_str!**; there is
  no build script and no runtime package installation.

## 3. Module Map

### Rust modules

| Path | Responsibility |
|---|---|
| **src/lib.rs** | Declares the public modules; re-exports. |
| **src/main.rs** | clap CLI; **ui**, **nvim-bridge**, hidden **mcp-proxy**; diagnostics init; REPL vs one-shot. |
| **src/nvim_launcher.rs** | Embeds and extracts the Lua runtime; builds the clean **nvim** command; **--debug-cinema** PTY recorder. |
| **src/nvim_bridge.rs** | NDJSON JSON-RPC bridge module root: protocol constants, error codes, and **UiActor** wiring; declares the submodules in **nvim_bridge/** (see below). |
| **src/repl.rs** | Terminal REPL module root (see 4.6); submodules in **repl/**. |
| **src/session.rs** | **SessionSwitcher**, backend/model resolution, compaction, **run_oneshot**, **file_transfer** submodule. |
| **src/diag.rs** | Process-wide **Diag** handle; **bridge-diag.jsonl** sink. |
| **src/debug_cmd.rs** | **/debug** parsing and execution; console filtering. |
| **src/log_forwarder.rs** | Rate-limited, batched forwarding of log records to Neovim. |
| **src/ansi_filter.rs** | Stateful allowlist sanitizer for terminal byte streams. |
| **src/cast_player.rs** | asciicast v2 playback with vt100 keyframe seeking. |
| **src/pty_relay.rs** | Unix PTY shell relay with optional recording (stub elsewhere). |
| **src/admin_http.rs** | Typed HTTP/1.1 client for the Admin API; bearer tokens are redacted and zeroed on drop. |
| **src/design.rs** | Path 2 executor of **workflow_core::DesignLoop**: panelists via **harness_agent::oneshot**; artifacts under **.mini_harness/designs/<id>/**. |
| **src/escalation.rs** | Root decider for local sessions: subagent **ask** prompts and **scope_request**s shown as approvals. |
| **src/main_client.rs** | Path 1 client: a view onto the server-hosted Main Agent over the fleet ctl channel (**main/** methods). |
| **src/skills_cmd.rs** | Shared `/skills` listing, repo-skill trust status, and safe reading helpers for the REPL and Neovim bridge. |

### nvim_bridge/ and repl/ submodules

| Path | Responsibility |
|---|---|
| **nvim_bridge/actor.rs** | **UiActor** construction and actor loop. |
| **nvim_bridge/state.rs** | **AppState** and **TabState** (core, lock, session, status, revision). |
| **nvim_bridge/tab_session.rs** | Per-tab session connection and lifecycle. |
| **nvim_bridge/tab_view.rs** | UI notifications, transcript ops, and **view/patch** emission. |
| **nvim_bridge/tab_methods.rs** | Handlers for tab, REPL, approval, and picker methods. |
| **nvim_bridge/slash.rs** | Slash commands carried out in the UI (see 4.3). |
| **nvim_bridge/media.rs** | Cast playback and PTY shell methods. |
| **nvim_bridge/admin.rs** | Admin HTTP RPCs, run off the actor. |
| **nvim_bridge/accounts.rs** | Account data for the model picker and per-tab account selection (names, flags, priorities, tag badges, quota snapshots). |
| **nvim_bridge/settings.rs** | Schema-driven `settings/get` and `settings/update` for the Neovim settings editor. |
| **nvim_bridge/orchestrator.rs** | Bridge side of the Path 1 **main** tab, the local design loop, and provisioning commands. |
| **nvim_bridge/runtime.rs** | Stdin reader, writer task, **BridgeArgs**, **BridgeHandle**, and **start**. |
| **nvim_bridge/helpers.rs** | Multi-tab protocol helpers, log waiting, and **build_diff**. |
| **nvim_bridge/tests.rs** | Bridge unit tests (test-only module). |
| **repl/args.rs** | Permission-choice and subagent argument parsing; admin client from env. |
| **repl/line_editor.rs** | **LineEditor** and display-width helpers. |
| **repl/suggestions.rs** | Completion suggestions for commands and submenus. |
| **repl/commands.rs**, **local_cmds.rs**, **model_cmd.rs** | Slash-command handling, local **/ls**, **/read**, **/shell**, and model/backend switching. |
| **repl/input.rs**, **display.rs**, **turn.rs** | Key input, rendering, and turn streaming. |
| **repl/tests.rs** | REPL unit tests (test-only module). |

### Embedded Lua modules

| Path under **nvim/** | Responsibility |
|---|---|
| **init.lua** | Entry point (**-u**): isolated options, highlights, per-tab layout, notification handlers, keymaps, commands, bridge start/stop. |
| **store.lua** | Mini-Elm store for chrome state; 16 ms redraw coalescer. |
| **rpc.lua** | NDJSON JSON-RPC client and tab-tagged helpers. |
| **logger.lua** | JSONL UI log and error-catching callback wrapper. |
| **chat.lua** | Read-only per-tab chat buffer, streaming, highlighting, folding. |
| **prompt.lua** | Multi-line prompt, history, completion. |
| **picker.lua** | Two-pane picker with grouped models and reasoning selector. |
| **palette.lua** | Two-stage fuzzy command palette. |
| **float_term.lua** | Keep-alive floating terminal. |
| **volt_dashboard.lua** | Three-tab dashboard built on Volt. |
| **lua/volt/** | Vendored nvzone/volt runtime (17 files; GPL-3.0 text in **lua/volt/LICENSE**). |
| **diff.lua** | Hash-bound approval diff tab. |
| **sidebar.lua** | Responsive six-panel sidebar. |
| **debug.lua** | Live log buffer (20,000 lines). |
| **cast.lua** | Recording player window and HUD. |
| **shell.lua** | Bridge-backed terminal split. |
| **health.lua**, **lua/mini_harness/health.lua** | **:MhHealth** / **:checkhealth** provider and shim. |
| **panels.lua** | Legacy buffer-patch panels and terminal opener; extracted but not loaded by **init.lua**. |
| **tabs.lua**, **statusline.lua**, **help.lua** | No such files: tabline, winbar, statusline, and help live in **init.lua**. |
| **tests/run.lua** | Headless test runner (not embedded). |
| **approval.lua**, **cast_view.lua**, **shell_view.lua**, **log_view.lua** | No such files: these roles are **diff.lua**, **cast.lua**, **shell.lua**, **debug.lua**. |

## 4. Architecture

### 4.1 Launcher

**run_ui** restores a leading **--**, splits bridge and nvim arguments, extracts
**--debug-cinema[=path]** before the split point, validates **BridgeArgs** with
**into_config()** (so bad options fail in the terminal), and rejects **--shell**.

- **extract_runtime** writes to
  **mini-harness/nvim-rt/<crate-version>-<bundle-hash>** under the cache base,
  including the nested **lua/** directories. The hash is 16 hex characters of
  SHA-256 over length-prefixed names and contents.
- **nvim_command** runs **nvim --clean -u <runtime>/init.lua -i NONE --cmd "set
  noexrc nomodeline" --cmd "set rtp^=<runtime>"** with **NVIM_APPNAME**,
  **MINI_HARNESS_BIN**, and **MINI_HARNESS_BRIDGE_ARGS** (JSON array).

**--debug-cinema** (Unix only) runs **nvim** inside a fresh PTY, relays terminal
I/O and **SIGWINCH**, and records an asciicast v2 file with output, **input**,
and resize events, mode **0600**. The default path is
**$XDG_STATE_HOME/mini_harness/debug-cinema-<secs>.cast**, else
**~/.mini_harness/logs/**. This raw recording includes keystrokes and is not
redacted; treat it as sensitive.

### 4.2 Neovim runtime

**Startup and layout.** **init.lua** first stops Neovim's RPC server, then builds
one chat plus prompt layout per tabpage. On **VimEnter** it starts the bridge
unless **MINI_HARNESS_NO_BRIDGE** is set.

**store.lua** holds per-tab status, log statistics, and worker count.
**dispatch(msg)** runs a reducer that sets dirty bits; a 16 ms one-shot timer
coalesces them into one **nvim__redraw** (fallback **redrawstatus! |
redrawtabline**) plus activity-line updates. A 120 ms spinner runs only while a
tab is busy or connecting. Background streaming tabs get an unread marker.

**rpc.lua** sends **ui/init {protocol: 1, nvim_version, width, height, panels,
tab}**, enforces a 30 s timeout and 1 MiB line cap, fails pending requests on
bridge exit, and stops by closing stdin. Handler errors are caught and logged.

**chat.lua**

- Blocks are tracked by extmarks, so a delta is one text edit. Header marks use
  **right_gravity = false** to stay on a block's first row; the end mark has
  right gravity only while the block is streaming.
- Fenced code is highlighted with Vim's regex **markdown** syntax
  (**g:markdown_fenced_languages**), because **--clean** lacks most parsers.
- Closed **<details>** regions and code fences fold; prose never does. Code and
  **<details open>** start open; **<CR>** / **za** toggle.
- Windows pinned to the bottom follow the stream. **i/a/o** jump to the prompt.

**picker.lua** groups models under headers that navigation skips, offers
reasoning levels (**Left/Right**, **h/l**, or click), switches backend with
**Ctrl-b**, handles single and double clicks, and links its highlights to Volt
groups with plain Neovim fallbacks.

**palette.lua** filters catalog commands (stage 1), then argument candidates
(stage 2); a line can be executed or moved to the prompt for editing.

**float_term.lua** is a native Neovim terminal, separate from the Rust PTY relay.
Hiding it keeps the job and scrollback; quitting the UI kills it.

**volt_dashboard.lua** has overview, settings, and workers tabs with clickable
controls. Its actions are submitted as slash commands or **ui/action**.

**diff.lua** shows old/new with **diffthis** in a new tab: **a** once, **s**
session, **e** edited, **r** deny, **q** close (stays pending). It returns the
hash it displayed and restores the original window.

**Main keys** (leader is Space): **1-6** sidebar panels (workers, servers,
approvals, recordings, debug, settings), **b** sidebar, **d** dashboard, **m**
model, **M** mode, **B** backend, **n** new tab, **t** terminal, **c** palette,
**h** saved sessions (**<CR>** resume, **Ctrl-t** new tab), **x** cancel,
**r** resync, **?** help. **gt/gT** change tabs. Commands use the **:Mh** prefix.

### 4.3 Bridge actor

**UiActor** exclusively owns **AppState**. A stdin reader and background tasks
feed it through channels, only the writer task writes stdout, and the actor never
awaits network I/O.

**Two protocols share the actor.** **ui/init** with **nvim_version** or
**panels** selects the native multi-tab mode. The legacy **ui/action** single
session (alias **s1**) with revisioned panel patches remains.

**Tabs.** Each **TabState** has a **ReplCore**, optional **AcpSession** and
**SessionLock**, permission mode, approvals, input history, bridge-local blocks,
a generation counter (to drop stale background results), and an optional
recorder. **run_effects** executes core effects in order and batches transcript
ops into **view/patch {tab, rev, ops}**. A tab connects lazily; a prompt sent
before the session is ready is held. At most 16 tabs; fleet-worker
tabs are refused. The **main** tab (Path 1) is a view onto the server-hosted Main Agent through **main_client**; its bridge side is in **nvim_bridge/orchestrator.rs**.

**Requests** (in addition to **ui/init**):

| Group | Methods |
|---|---|
| Tabs | **tab/open**, **tab/close**, **tab/focus** |
| REPL | **repl/submit**, **repl/cancel**, **repl/complete** |
| Approvals and pickers | **approval/decide**, **ui/pick_result** |
| Views | **view/resync**, **panel/action** |
| Sessions | **sessions/list**, **sessions/preview**, **sessions/resume** |
| Logs | **log/subscribe**, **unsubscribe**, **resync**, **clear**, **export**, **get** |
| Casts | **cast/open**, **cast/ctl**, **cast/close** |
| Shells | **shell/open**, **shell/input**, **shell/resize**, **shell/close** |
| Legacy | **ui/action** |

**Notifications:** **view/patch**, **view/snapshot**, **status/update**,
**catalog/update**, **history/append**, **ui/intent**, **ui/dismiss**,
**ui/quit**, **approval/requested**, **approval/resolved**, **panel/update**,
**log/snapshot**, **log/append**, **log/dropped**, **log/stats**,
**cast/opened**, **cast/frame**, **cast/hud**, **shell/opened**,
**shell/output**, **shell/exit**, and legacy **view/toast**,
**view/open_diff**, **view/open_term**. **ui/quit** is a bridge-to-UI
notification.

A response precedes the notifications its request produced, except for
**tab/open**, **cast/open**, **shell/open**, and **sessions/resume**, where it
is placed first so the client learns the new id. Error codes are the JSON-RPC
standard ones plus **-32001** stale approval, **-32002** denied, and **-32003**
stale hash.

**Slash parity.** The shared registry parses every REPL command and the bridge
carries out each one in the UI:

| Commands | Bridge behavior |
|---|---|
| **/help /clear /debug /open /diff /replay /servers /recordings** | Core intent or transcript op; **/diff** runs **git diff** with fsmonitor, external diff, and textconv disabled |
| **/backend /model /mode** | Picker or direct switch; a backend change reconnects the tab |
| **/session /history** | List, new, resume, or session picker, under a session lock |
| **/compact /subagent /primer /role** | Same harness-agent facilities as the REPL |
| **/ls /read /shell !cmd** | Workspace tools; PTY shell |
| **/status /stats /thoughts /record /exit /quit** | Notices, toggle, recording, **ui/quit** |
| **/workers /fleet /settings** | Refresh and push the panel |

Known gap: **/settings** ignores its arguments in the bridge, so it only displays
settings. The dashboard's **rtk** and native-compact toggles therefore do not
persist. **/debug console** is refused because the UI has no console.

**/record** writes **chat-*.mhrec.jsonl** under **~/.mini_harness/recordings**
and renders a **.cast** beside it when finished.

Protocol limits: 1 MiB line, 64 KiB prompt or shell input, 1 KiB reject reason,
512 KiB per diff side, 64 approvals per tab, 600 s approval TTL, 2000 history
entries, 500 local blocks, 200 sessions per list, 8 casts, 8 shells, 256 channel
capacity, 32 queued patches, 64 queued toasts.

On shutdown the bridge rejects pending approvals, finishes recordings, and shuts
sessions down with a 3 s timeout.

### 4.4 Logs, casts, shells, and diagnostics

**LogForwarder** batches up to 256 records every 100 ms, limits sustained rate to
2000 records/s (burst 5000), merges repeats as **repeat_count**, reports
**log/dropped**, and sends **log/stats** while unsubscribed. **mh::bridge::io**
is excluded to prevent feedback loops.

**CastPlayer** loads at most the shared cast size limit, clamps size to 500x200,
sanitizes every output event, keyframes about every 5 s or 64 KiB, and supports
pause, seek, markers, and speed 0.25-16. The actor ticks playback every 30 ms.

**PtyRelay** spawns **$SHELL** or **/bin/sh -c** on a PTY in its own session,
removes **NVIM*** and **MINI_HARNESS_UI*** variables, filters output, and can
record. **AnsiFilter** passes text, safe C0 controls, and allowlisted CSI/DEC
sequences; OSC, DCS, APC, queries, and mouse/paste enables are dropped.

**Structured JSONL diagnostics:**

| File | Writer | Content |
|---|---|---|
| **nvim-ui.jsonl** | **logger.lua** | Session start, UI errors with traceback and context; override **MINI_HARNESS_NVIM_LOG** |
| **bridge-diag.jsonl** | **diag.rs** | Redacted **WARN**/**ERROR** records; disable with **MINI_HARNESS_NO_DIAG_FILE=1** |
| **bridge-stderr.log** | **stdio_guard** | Redacted bridge stderr |

Both JSONL files live in **$XDG_STATE_HOME/mini_harness/**, else
**~/.mini_harness/logs/**, are **0600**, rotate to **.1** at 2 MiB, and refuse
non-regular files. **bridge-stderr.log** falls back to
**~/.local/state/mini_harness/** instead. **:MhUiLog** shows a read-only copy of
the UI log. The Lua logger's callers must not pass prompts, RPC payloads, or
tokens. **MINI_HARNESS_LOG** sets the capture filter.

### 4.5 CLI, one-shot mode, and output filtering

**main.rs** defines the **client** CLI:

- positional **HOST[:PORT]** (environment **MINI_HARNESS_SERVER**, default port
  7878; IPv6 addresses are bracketed by **normalize_server_addr**);
- **--token**, **--tls**, **--tls-ca**, **--tls-server-name**, **--tls-insecure**;
- **--backend**, **--model**, **--reasoning**, **--cwd** (default **.**);
- **--prompt/-p**, **--output-filter**, **--final-only**, **--quiet-tools**;
- **--permission**, **--allow-agent-tools**, **--allow-outside-workspace**,
  **--show-thoughts**, **--repl**, **--no-history**, **--rtk**, **--no-rtk**;
- subcommands **ui**, **nvim-bridge**, and hidden **mcp-proxy**.

Startup path:

1. Install diagnostics (**diag::init_global**), then apply the RTK preference: **--rtk** forces on, **--no-rtk** forces off,
   otherwise the **rtk_condense** setting is consulted.
2. Resolve the output filter with precedence
   **--final-only** > **--quiet-tools** > **--output-filter**.
3. Dispatch UI, bridge, or MCP proxy subcommands immediately.
4. For the normal client, parse the permission mode and backend preset, build
   **TlsClientOptions** if enabled, construct a **WorkspaceGuard**, and build a
   **HarnessConfig** (default backend **Agy**, workspace root from the guard,
   permission, policy flags, history persistence).
5. Build **SessionSwitcher** with the remote address/token/TLS, backend
   override, an event channel, and the interactive flag.
6. Interactive when there is no prompt and either **--repl** is set or both
   stdin and stdout are terminals. Otherwise run one-shot.
7. One-shot takes **--prompt**, or reads all stdin; empty input is an error.
   It connects, drops the switcher, and runs **run_oneshot**.

**OutputFilter** behavior in **run_oneshot**:

| Filter | stdout | stderr | Notes |
|---|---|---|---|
| **Raw** (default) | agent chunks | status, tool calls/updates, thoughts when enabled, errors, blocked tools, harness-tool summaries | Legacy behavior; also prints a note when a permission prompt is auto-rejected. |
| **Clean** | agent chunks | errors only | Suppresses status/tool/preview noise. |
| **Final** | accumulated agent text, printed once after the turn | nothing from the filter | **--final-only** alias; status/errors are suppressed by the filter. |

One-shot is non-interactive: every **PermissionPrompt** is immediately rejected,
and Ctrl+C cancels the ACP turn. The event task drains the channel while the
prompt runs, so streaming output is not lost at shutdown.

### 4.6 Terminal REPL and /debug

**repl.rs** is the raw-mode terminal frontend: **LineEditor**, suggestions,
slash commands, local **/ls**, **/read**, **/shell**, worker table, turn
streaming, permission prompt, and session/model/backend switching and
compaction. It has its own command handling and does not use **repl-core**.

- **ConsoleLogPrinter** subscribes to the diagnostics store when stderr is a
  terminal, takes ownership of console output
  (**harness_core::console::set_owned**), and prints records above the prompt.
- The REPL installs the **harness-diag** panic hook, which first leaves raw mode
  and bracketed paste.
- **debug_cmd.rs** implements **/debug**: **level**, **console
  <warn|error|off>**, **tail**, **grep**, **clear**, and **export** (new
  owner-only file, never overwrites). **ConsoleLogFilter** collapses repeats and
  limits output to 10 lines per second.

### 4.7 Remote connect and file transfer

**SessionSwitcher** is the single connection factory used by both the CLI and the
Neovim bridge:

- **connect_initial** uses **AcpSession::connect_remote_with_tls** when
  **remote_addr** is set, otherwise **AcpSession::connect_local**.
- **connect_session** clones the base config and overrides backend, model,
  reasoning, permission, resume ID, history persistence, and MCP disabling.
- **connect_ephemeral_session** is for summarizers: auto-read permission, no
  resume, no history, MCP disabled.
- **connect_backend / connect_backend_with_reasoning** are convenience wrappers.

Remote details:

- The ACP remote path is implemented in **harness-agent**: the client passes
  server address, optional token, optional **TlsClientOptions**, backend
  override, config, workspace guard, event sender, and interactive flag.
- The remote handshake sends a **hello** containing token, backend, optional
  **role**, **model**, **reasoning**, **account**, and **parent_account**, and
  the client workspace path; remote TLS can use a CA file, server name override,
  or explicit insecure-skip-verify.
- `mini_harness connect` accepts **--role** and **--account** (select-only);
  when the server routes the session through an isolated account, it emits
  **harness/account** notifications, surfaced in one-shot runs via
  **emit_remote_oneshot_status**.
- In the Neovim bridge, **--server** enables remote ACP; without it the bridge
  connects locally. The bridge reads the remote token from
  **MINI_HARNESS_TOKEN** and TLS options from **MINI_HARNESS_TLS*** environment
  variables.
- **/workers** derives its fleet target from the same remote address, token, and
  TLS settings, falling back through **resolve_fleet_client_target**.

**File transfer (session::file_transfer)** is the client-side counterpart of the
server's **remote/file_transfer_*** RPCs. It is a library surface in this crate;
the REPL and Neovim UI in this snapshot do not call it directly.

- Wire chunk size is 128 KiB; maximum transfer is 32 MiB.
- **check_approval** is the documented pre-transfer gate; callers must run
  it before opening an upload/download stream (the chunk helpers do not call it
  themselves):

  | Mode | Download | Upload |
  |---|---|---|
  | Plan | denied | denied |
  | Auto-read | allowed | denied |
  | Ask | confirmation callback required | confirmation callback required |
  | Auto-all | allowed | allowed |

- **UploadSource** resolves the path through **WorkspaceGuard**, requires a
  regular file within the size limit, hashes the whole file up front, rewinds,
  and streams chunks.
- **receive_chunks** sanitizes the name, picks a non-overwriting destination
  (adding **" (1)"**, **" (2)"**, ...), writes a **.mh-recv-<pid>-<hash>.part**
  temp file inside the workspace, verifies total size and SHA-256, fsyncs, and
  only then renames.
- **sanitize_name** strips directories, rejects **.** and **..**, replaces
  control and shell-hostile characters, trims dots, and caps the result at 200
  bytes.

### 4.8 Fleet CLI and login profiles

Important boundary: this crate **re-exports** fleet but does not parse fleet
subcommands. **lib.rs** exposes **harness_agent::fleet** (which includes **ctl**
and **profiles**). The workspace root **mini_harness** binary, built with the
**client** feature, owns the **fleet** command group and calls those functions.
The client's own fleet usage is presentation and worker-shell access.

~~~text
mini_harness fleet ... (root binary, feature "client")
  |
  |-- login / profiles / logout
  |     '-- harness_agent::fleet::profiles
  |           '-- ~/.mini_harness/fleet_profiles.json   (0600; parent 0700)
  |
  '-- list / exec / tool / prompt / cancel / forward / ls / cp / pull / push
        '-- resolve_connection(profile)
              '-- FleetClientTarget
                    '-- harness_agent::fleet::ctl -> fleet server (TCP/TLS)

crates/client
  |-- repl /workers ............ fetch_fleet_list(target)
  '-- nvim-bridge
        |-- workers panel ....... fetch_fleet_list(target), refresh every 15 s
        '-- --shell <worker> .... run_fleet_exec (one command per line, no PTY)
~~~

Profile behavior from **harness-agent/src/fleet/profiles.rs**:

- **fleet login** stores a named profile with server, optional token, optional CA
  certificate, TLS flags, and creation time. **--set-default** makes it the
  default; the first profile also becomes the default.
- Profile names are 1–64 characters from **A-Za-z0-9._-**.
- **resolve_connection** takes server and token from explicit arguments first,
  then the selected or default profile, then **127.0.0.1:7878**. TLS is merged
  field by field: a profile can fill a missing CA file, and can enable TLS or
  insecure-skip-verify.
- **fleet logout** removes the selected/default profile and clears the default.
- The profile store is written atomically via a temporary file, fsynced, and
  chmodded **0600**; the parent directory is chmodded **0700**.

Client-side fleet presentation:

- **/workers** and **/fleet** accept an optional selector, fetch a snapshot, and
  print a table with id, status, OS/arch, tags, permission, RTT, task counts, and
  cwd, plus ACP slot usage.
- The Neovim workers panel refreshes on demand and every 15 s, but only after a
  successful earlier fetch.
- **open_shell** makes the bridge emit **view/open_term** with an argv list for
  **<harness_bin> nvim-bridge --shell <worker> --fleet-server <server>**.
  **panels.lua** can run it (only when argv[0] is the harness binary), but the
  current **init.lua** neither loads that module nor handles
  **view/open_term**, so the worker shell does not open from the native UI.
- **worker_control** (pause/resume/drain/restart) is currently denied in the
  bridge: the fleet ctl protocol has no worker-control method, so the UI directs
  the user to the admin web UI. The Lua keymaps still send the action; Rust
  responds with **ERR_DENIED**.
- The ctl channel performs authorization on the fleet server for every command;
  the client does not grant worker permissions locally.

## 5. Security & Isolation

### Clean Neovim launch

- **--clean**, explicit **-u**, **-i NONE**, and **set noexrc nomodeline** keep
  user config and plugins out.
- **init.lua** stops the Neovim RPC server and disables exrc, modeline, swap,
  undo files, and shada.
- **NVIM_APPNAME=mini-harness** separates state; the runtime path is escaped
  before **:set rtp^=**.

### Cache and runtime permissions

- Cache base is **XDG_CACHE_HOME** only when absolute, otherwise
  **$HOME/.cache**.
- Runtime directories are **0700**; symlinks and foreign owners are refused.
- Files are written through an exclusive **0600** temporary file and renamed;
  tampered files are rewritten and directories fsynced.

### Approvals

- Diffs are built in **spawn_blocking** from the ACP diff block or the current
  file plus edit arguments, falling back to raw request JSON.
- In tabs, each approval carries SHA-256 over path, old, and new text. A
  mismatching decision returns **ERR_STALE_HASH** and stays pending. Wire ids
  are **ap_<tab>_<n>**.
- Legacy approvals use random one-shot **ap_** ids.
- **AllowEdited** is accepted only if the content is unchanged, because edited
  content cannot be delivered to the agent.
- A full queue, expiry, cancel, tab close, and shutdown reject requests.
- Approve-once never widens: it needs the backend's **allow_once** option.
  Approve-session prefers **allow_always**.
- **--deny-auto-all** blocks switching to auto-all.
- **escalation.rs** decides subagent **ask** prompts and **scope_request**s for local sessions. Each becomes a **PendingPermission** with only allow-once and deny, and its text carries the canonical path and a binding hash.

### Protocol and process isolation

- Newline-delimited JSON-RPC 2.0 only, bounded lines, validated ids,
  initialization required; legacy actions deny unknown fields.
- On Unix the bridge takes the real stdout and redirects fd 1/2 into the logger,
  so stray prints cannot corrupt the protocol.
- Records are redacted by **harness-diag** before storage or forwarding.
- Tokens are read from environment variables, not placed on argv.

### Workspace, shells, and file access

- **WorkspaceGuard** confines **/ls**, **/read**, **/diff**, diff reads, tab and
  shell **cwd**, and transfers; **--allow-outside-workspace** opts out of it.
- **cast/open** accepts only files inside the workspace, or under
  **~/.mini_harness/recordings** or **cache/casts**.
- **log/export** needs an absolute, new path.
- Shells are user-initiated local processes: they are **not** sandboxed or gated
  by the agent permission mode. **shell/open** is refused for remote-server
  tabs. The floating terminal is likewise an unrestricted local shell. A shell's
  starting directory does not confine what it can access.
- Session locks stop two frontends that use **repl-core** locking from writing
  one session; they are advisory.
- One-shot mode rejects every permission prompt. The REPL prompt always sends a
  reject on cancellation or EOF.
- Transfers are size-limited, name-sanitized, SHA-256 verified, fsynced, and
  renamed without overwriting.
- These are application-level controls, not an OS sandbox.

## 6. Testing

Counts are from the source.

| Rust module | Tests | Coverage |
|---|---|---|
| **nvim_bridge/tests.rs** | 33 | protocol and legacy actions; tabs, core effects, pickers, approvals, slash commands, sessions, locks |
| **ansi_filter.rs** | 15 | allowlist and chunk-split sequences |
| **cast_player.rs** | 15 | loading, playback, seeking, sanitization |
| **session.rs** | 16 | compaction, transfers, output filters |
| **repl/tests.rs** | 11 | parsing, line editor, suggestions |
| **nvim_launcher.rs** | 11 | extraction, permissions, arguments, debug cinema, optional headless load |
| **debug_cmd.rs** | 6 | **/debug** and console filtering |
| **log_forwarder.rs** | 6 | batching, limits, snapshots, export |
| **pty_relay.rs** | 6 | PTY behavior |
| **diag.rs** | 4 | log path, rotation, symlink refusal, sink |
| **admin_http.rs** | 3 | typed Admin API client |
| **design.rs** | 4 | design loop executor |
| **escalation.rs** | 2 | root decisions for local sessions |
| **main_client.rs** | 2 | Path 1 client |

**nvim/tests/run.lua** is a zero-plugin headless suite (62 test cases) covering
chat, prompt, logger, pickers, debug, shell, cast, sidebar, diff, rpc, store, and
the integrated **init.lua** (dashboard, terminal, palette, sessions). **cargo
test** does not run it:

- **nvim --headless -u NONE -l crates/client/nvim/tests/run.lua**
- **cargo test -p client**
- Workspace end-to-end tests also exercise this crate when their features are
  enabled: **e2e_acp_and_remote**, **e2e_fleet**, **e2e_tls_and_fleet_tool**,
  and **e2e_tunnels**.
