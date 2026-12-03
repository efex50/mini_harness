# crates/client — architecture

Code-grounded overview of the **client** package (the **client** binary and its
library). Scope: **crates/client/Cargo.toml**, **src/*.rs**, and **nvim/*.lua**.
Cross-crate behavior is identified as a boundary rather than claimed as code in
this crate.

## 1. Purpose & Role in Workspace

**client** is the operator-facing frontend for the ACP harness. It provides:

- an interactive terminal REPL and a non-interactive one-shot prompt mode;
- an isolated Neovim TUI, with an embedded Lua runtime and a Rust NDJSON bridge;
- small library surfaces for remote connection switching, one-shot filtering,
  native or summarizer-based compaction, and serve/connect file transfer;
- a re-export of the harness-agent fleet surface used by the workspace-level
  fleet CLI.

It does **not** implement agents, ACP protocol internals, backends, tool
execution, history storage, settings storage, the fleet server, or workers.
Those live in **harness-agent** and **harness-core**. This crate owns the user
experience, the Neovim RPC protocol, approval presentation, runtime extraction,
and the client side of file transfers.

The workspace root package **mini_harness** depends on this crate behind its
**client** feature and re-exports it as **mini_harness::{nvim_bridge,
nvim_launcher, repl, session}**. In other words, this crate is the implementation
of the root binary's interactive/UI side.

Connection posture:

- The REPL and one-shot CLI are **remote-first**: the normal CLI requires a
  server address and always populates **SessionSwitcher.remote_addr**.
- The Neovim UI can run **locally** when **--server** is omitted, or remotely
  when it is supplied.

## 2. Dependencies & Boundaries

Workspace dependencies from **crates/client/Cargo.toml**:

| Dependency | Use in this crate |
|---|---|
| **harness-core** | **permission** (PermissionMode), **rpc** types, **tls** (TlsClientOptions), fleet proto helpers |
| **harness-agent** | **acp** (AcpSession and callbacks), **backends**, **config**, **fleet**, **history**, **mcp**, **settings**, **tools** |
| **anyhow** | Error propagation at CLI and I/O boundaries |
| **clap** | CLI and bridge argument parsing; environment fallbacks |
| **crossterm** | Raw-mode keyboard input, key events, bracketed paste |
| **futures-util** | Event stream handling in the REPL |
| **ring** | SHA-256 for the runtime bundle hash and upload hashing |
| **serde / serde_json** | Bridge wire types, panel data, config serialization |
| **tokio** | Async runtime; **fs** feature for bridge stdout file handling |
| **unicode-segmentation / unicode-width** | Grapheme-aware line editing and terminal cell widths |
| **libc** (Unix only) | **geteuid**, **dup2**, and cache permission checks |
| **tempfile** (dev only) | Isolated runtime and file-transfer tests |

Boundary shape:

~~~text
client (REPL / one-shot / Neovim bridge)
  |-- harness-core: permission modes, RPC/TLS primitives, fleet protocol helpers
  |-- harness-agent: AcpSession, backends, config, fleet ctl/profiles,
  |                  history, mcp, settings, tools
  |-- child process: nvim (UI only)
  |-- child process: nvim-bridge (spawned by the Lua UI)
  |-- remote network: ACP bridge server (TCP/TLS), fleet ctl server (TCP/TLS)
  '-- hidden mcp-proxy command -> client::mcp::run_mcp_proxy_stdio
~~~

Key boundary facts:

- **src/lib.rs** is a facade. It declares the four public modules and re-exports
  **harness_agent::{acp, backends, config, fleet, history, mcp, settings, tools}**
  and **harness_core::{permission, rpc, tls}**.
- The crate has no dependency on **server** or **worker**; the root binary adds
  those. Fleet login profiles are therefore reached through the re-exported
  **fleet** module, not implemented here.
- The four Lua files are compiled into the Rust binary with **include_str!**;
  there is no build script and no runtime package installation.
- TLS types come through **harness-core**; this crate forwards options rather
  than implementing TLS.

## 3. Module Map

### Rust modules

| Path | Kind | Responsibility |
|---|---|---|
| **src/lib.rs** | library root | Declares **nvim_bridge**, **nvim_launcher**, **repl**, **session**; re-exports harness-agent and harness-core public modules. |
| **src/main.rs** | binary entry | clap CLI; **ui**, **nvim-bridge**, and hidden **mcp-proxy** subcommands; server-address normalization; TLS flags; permission/backend parsing; **WorkspaceGuard** and **HarnessConfig** construction; chooses REPL vs one-shot. |
| **src/nvim_launcher.rs** | launcher | Embeds the four Lua files; computes the runtime bundle hash; safely extracts them under the cache directory; builds the clean **nvim** command; implements the **ui** entry point and argument splitting. |
| **src/nvim_bridge.rs** | RPC bridge | NDJSON JSON-RPC 2.0 protocol; **AppState** and **UiActor**; panel rendering and line-diff patches; ACP event pump; approval queue and expiry; diff construction; fleet workers panel; worker shell; **BridgeArgs** and bridge entry point. |
| **src/repl.rs** | interactive UI | Terminal palette and stream state; raw-mode **LineEditor**; command/model/backend/session/settings suggestions; slash commands; local **/ls**, **/read**, **/shell**; worker table; ACP turn streaming; permission prompt; session/model/backend switching and compaction commands. |
| **src/session.rs** | session/CLI logic | **SessionSwitcher** (remote/local session construction); backend and model resolution; cache-change notices; replay context; native and summarizer compaction; **OutputFilter** and **run_oneshot**; **file_transfer** submodule. |
| **src/session.rs::file_transfer** | nested module | Client-side serve/connect transfer helpers: approval gate, name sanitization, streaming upload with SHA-256, download verification, workspace-confined temporary files. |

### Embedded Lua scripts

| Path | Responsibility |
|---|---|
| **nvim/init.lua** | Entry point loaded via **-u**. Sets isolated options (no exrc/modeline/swap/shada), defines highlight groups, loads modules, registers keymaps and panel hooks, starts the bridge on **VimEnter**, stops it on **VimLeavePre**. |
| **nvim/rpc.lua** | NDJSON JSON-RPC 2.0 client. Starts **nvim-bridge** with **jobstart**, buffers partial lines, dispatches notifications to handlers, correlates request IDs, enforces a 30 s timeout and 1 MiB line cap, and shuts down by closing stdin. |
| **nvim/panels.lua** | Hidden scratch buffers for chat, workers, approvals, settings, logs, and terminal. Applies revisioned **view/patch** messages and extmarks, follows chat/log tails, shows toasts, validates terminal argv, and opens the terminal split. |
| **nvim/diff.lua** | Approval diff tab using native **diffthis**. Maps **a** (approve once), **s** (approve session), **r** (reject), **q** (close but stay pending); Rust remains the authority on approval IDs. |

## 4. Architecture

### 4.1 Neovim TUI launcher and NDJSON RPC bridge

Launch sequence for **client ui [bridge options] [-- nvim args]**:

~~~text
client ui (Rust)                 nvim --clean                    nvim-bridge (Rust)
  parse/validate args
  extract runtime to cache
  spawn nvim  ─────────────────► init.lua
                                 rpc.start
                                   jobstart ──────────────────► nvim-bridge [args]
                                   ui/init ───────────────────► UiActor / AppState
                                   ◄── result: protocol, session_id=s1,
                                       token, harness_bin, panel revisions
                                   ◄── view/patch | view/toast |
                                       view/open_diff | view/open_term
                                   ui/action ─────────────────► parse UiAction
~~~

**Launcher (nvim_launcher.rs)**

- **run_ui** restores a leading **--**, splits bridge arguments from nvim
  arguments, parses **BridgeArgs**, rejects **--shell** for **ui**, and calls
  **into_config()** early so invalid options fail in the terminal rather than
  inside the editor.
- **extract_runtime** materializes the embedded Lua under
  **mini-harness/nvim-rt/<crate-version>-<bundle-hash>**. The bundle hash is the
  first 16 hex characters of SHA-256 over each embedded file name and content.
- **nvim_command** runs:
  **nvim --clean -u <runtime>/init.lua -i NONE --cmd "set noexrc nomodeline"
  --cmd "set rtp^=<runtime>"**.
- It passes **MINI_HARNESS_BIN** (current executable) and
  **MINI_HARNESS_BRIDGE_ARGS** (JSON array) and sets **NVIM_APPNAME=mini-harness**.

**Lua runtime**

- **init.lua** configures an isolated editor, defines **Mh*** highlight links,
  and creates the normal-mode leader maps for chat, workers, approvals,
  settings, logs, terminal, prompt, cancel, refresh, model, and permission mode.
- On **VimEnter** it shows the chat panel, unless **MINI_HARNESS_NO_BRIDGE** is
  set, then starts **rpc.start** with the decoded bridge args. Notification
  handlers wire **view/patch** to panels, **view/toast** to notifications,
  **view/open_diff** to the diff view, and **view/open_term** to the terminal.
- **rpc.lua** spawns the bridge, sends **ui/init {protocol: 1, nvim_version,
  width, height, panels}**, stores the returned **session_id**, and exposes
  **action(name, args, cb)** as **ui/action**. Requests over 1 MiB are refused;
  requests time out after 30 s; bridge exit fails all pending requests.
- **panels.lua** creates non-file scratch buffers named **mh://<panel>/<buf>**.
  A patch with **start = 0** is a full rewrite; a partial patch is accepted only
  when its **rev** is exactly the previous revision plus one, otherwise the Lua
  side asks Rust to refresh that panel. Closing a panel window keeps its buffer,
  so scrollback survives.
- **diff.lua** opens a two-buffer tab and marks both sides with **diffthis**.
  If the editor is not in normal mode when a diff arrives, it defers the view
  and notifies the user instead of interrupting typing.

**Bridge (nvim_bridge.rs)**

The module deliberately has **one owner** for all UI state:

- **AppState** holds initialization, the optional **Arc<AcpSession>**,
  connecting/busy flags, a queued prompt, backend/model/reasoning/permission,
  available models, usage lines, chat entries, fleet snapshot, approvals,
  settings lines, a bounded log deque, and per-panel revision/sent/dirty/full
  state.
- **UiActor** owns **AppState** exclusively. A stdin reader task feeds
  **mpsc<Inbound>**; background ACP, fleet, and settings tasks feed events into
  the same channel; a writer task alone writes JSON lines to stdout.
- **run** selects over outbox capacity, inbound messages, a 30 ms flush tick,
  and a 15 s fleet refresh tick. It applies the UI permission mode before the
  next message, starts a queued prompt after connection, and re-syncs session
  info after connect/prompt/model events.
- **handle_line** accepts only JSON-RPC 2.0, validates request IDs, requires
  **ui/init** before **ui/action**, and dispatches only **ui/init** and
  **ui/action**. Unknown methods return **-32601**; malformed parameters return
  **-32602**.
- **UiAction** is deserialized with **deny_unknown_fields** and covers:
  send prompt, cancel, approve, reject, switch model, switch mode,
  worker control, open shell, toggle panel, and refresh.
- **patch** renders a panel to lines, finds the common prefix with the last
  sent lines, increments the revision, emits **view/patch** with
  **start/end/lines/extmarks**, and records the sent snapshot. A full rewrite is
  forced after **ui/init**, explicit refresh, or revision zero.
- **Event** covers session ready/failed, harness events, permission prompts with
  diffs, prompt completion, model switching, workers, and settings.
- **shutdown** rejects pending approvals, cancels a busy session, aborts
  background tasks, and shuts down the ACP session with a 3 s timeout.
- **exclusive_stdout** (Unix) duplicates stderr onto fd 1 and keeps the original
  stdout for the writer, so stray prints from dependencies cannot corrupt the
  NDJSON stream.

Protocol limits are explicit: 1 MiB line, 64 KiB prompt, 1 KiB reject reason,
512 KiB per diff side, 64 approvals, 500 log lines, 1000 chat entries, 256 channel
capacity, 32 queued patches, 64 queued toasts, and a 600 s approval TTL.

### 4.2 CLI, one-shot mode, and output filtering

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

1. Apply the RTK preference: **--rtk** forces on, **--no-rtk** forces off,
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

### 4.3 Remote connect and file transfer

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
- The remote handshake sends a **hello** containing token, backend, and the
  client workspace path; remote TLS can use a CA file, server name override, or
  explicit insecure-skip-verify.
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

### 4.4 Fleet CLI and login profiles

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
- **open_shell** emits an argv list for **<harness_bin> nvim-bridge --shell
  <worker> --fleet-server <server>**; Lua accepts it only when argv[0] is the
  bridge's own harness binary.
- **worker_control** (pause/resume/drain/restart) is currently denied in the
  bridge: the fleet ctl protocol has no worker-control method, so the UI directs
  the user to the admin web UI. The Lua keymaps still send the action; Rust
  responds with **ERR_DENIED**.
- The ctl channel performs authorization on the fleet server for every command;
  the client does not grant worker permissions locally.

## 5. Security & Isolation

### Clean Neovim launch

- The launcher uses **--clean**, an explicit **-u**, **-i NONE**, and
  **set noexrc nomodeline**, so user vimrc files, plugins, modelines, and exrc
  files are not loaded.
- **init.lua** also disables exrc, modeline, swap files, and shada, and the
  panel/diff buffers use **buftype=nofile**, **swapfile=false**,
  **undolevels=-1**, and **modeline=false**.
- **NVIM_APPNAME=mini-harness** keeps Neovim state under the harness app name.
- The runtime path is escaped before being placed in **:set rtp^=**.

### Cache and runtime permissions

- Cache base is **XDG_CACHE_HOME** only when absolute, otherwise
  **$HOME/.cache**.
- The **mini-harness**, **nvim-rt**, and version-hash directories are created
  **0700**; symlinks and directories owned by another user are refused, and
  loose permissions are corrected to **0700**.
- Runtime files are written via an exclusively created temporary file with mode
  **0600** and then renamed. A planted destination symlink is replaced, not
  followed, so its target is untouched.
- Existing files are compared byte for byte; differing files are rewritten.
  This repairs tampering and ensures a version/hash change gets a fresh runtime.
- Directories are fsynced after materialization.

### Approval flows

- Permission prompts are intercepted by the bridge event pump. Diff construction
  runs in **spawn_blocking**, because it reads files and applies edit arguments.
- **build_diff** uses an ACP diff content block when present; otherwise it reads
  the current workspace file through **WorkspaceGuard**, applies single or
  multi-edit arguments for the proposed side, and falls back to pretty-printed
  raw request JSON so the user never approves something unseen. Each diff side
  is truncated at 512 KiB.
- Approval IDs are random 16-byte hex values prefixed **ap_**. They are
  one-shot: taking an approval removes it. Duplicate or expired IDs return
  **ERR_STALE_APPROVAL**.
- The queue is capped at 64. Expired approvals, cancel, EOF, and shutdown all
  reject pending requests. A reply that can no longer be delivered produces a
  warning toast.
- Approve-once maps to the backend's **allow_once** option and rejects if that
  option is absent; it never widens a one-time approval. Approve-session
  prefers **allow_always** and falls back to **allow_once**.
- **--deny-auto-all** prevents the UI from switching to auto-all, and
  **--no-connect** runs the UI without an agent session.

### Protocol and command isolation

- The bridge accepts only newline-delimited JSON-RPC 2.0, enforces a 1 MiB line
  cap, validates IDs, requires initialization, and deserializes actions with
  unknown fields denied.
- Prompt and reject-reason sizes, approval count, chat/log growth, outbox
  growth, and channel capacity are all bounded.
- On Unix, fd 1 is redirected to stderr after the real stdout is captured, so
  accidental prints cannot inject bytes into the UI protocol.
- The terminal command is an argv list; Lua checks that argv[0] is exactly the
  harness binary returned by **ui/init** and that every element is a string.
  Shell execution is never requested through a shell string.
- Remote and fleet tokens are read from environment variables by the bridge;
  the worker shell deliberately inherits the token rather than placing it on
  argv.
- The REPL permission prompt handles Ctrl+C, Esc, Ctrl+D, numeric choices, and
  y/a/n shortcuts, and always sends a reject decision on cancellation or EOF.
- One-shot mode rejects every permission prompt because there is no interactive
  approver.

### Workspace and file-transfer confinement

- **WorkspaceGuard** is constructed from **--cwd**; **--allow-outside-workspace**
  is an explicit opt-out.
- Local **/ls**, **/read**, **/shell**, diff reads, and file transfers resolve
  paths through the guard.
- Transfers are size-limited, chunk-limited, name-sanitized, written to a
  workspace temp file, SHA-256 verified, fsynced, and renamed without
  overwriting an existing file.
- WorkspaceGuard and transfer checks are application-level controls; they are
  not themselves an OS sandbox. Local shell execution can additionally use
  harness-core's sandbox, but this crate does not isolate the agent process
  itself; agent command execution remains governed by the harness-agent
  permission mode and the backend.

## 6. Testing

The crate contains **39** unit tests: 8 in **nvim_bridge.rs**, 5 in
**nvim_launcher.rs**, 15 in **session.rs**, and 11 in **repl.rs**. There is no
**tests/** directory in **crates/client**; the only test dependency is
**tempfile**.

| Area | Tests and coverage |
|---|---|
| **nvim_launcher.rs** (5) | Leading **--** restoration; deterministic 16-hex bundle hash; extraction writes all files and repairs tampering; private directories, mode 0700/0600, symlink refusal; optional headless Neovim load of the extracted runtime (skipped if **nvim** is not installed). |
| **nvim_bridge.rs** (8) | Duplex-stream UI harness: **ui/init** and action round trip; protocol error codes; oversized-line rejection and stream recovery; monotonic patch revisions and change-only patches; one-shot approvals and stale IDs; approval expiry and EOF rejection; worker inventory, terminal argv, and denied worker control; diff construction from edit arguments. |
| **session.rs** (15) | Cache-change notices; backend-switch replay setting and token budget; native compact with a Python mock ACP server; file-transfer approval gate; upload chunking and hashing; download verification and no-overwrite; name sanitization; Raw/Clean/Final output filters. |
| **repl.rs** (11) | Permission choice parsing; subagent argument parsing (including role syntax); line editor UTF-8/Turkish editing and shortcuts; paste sanitization; history draft preservation and duplicate skipping; command/model/session/settings suggestions; display width and wrapped cursor position; grapheme movement and deletion. |

Useful commands:

- **cargo test -p client** runs the crate's unit tests.
- The workspace root also has end-to-end tests that exercise this crate when
  their features are enabled: **e2e_acp_and_remote** (server + client),
  **e2e_fleet**, **e2e_tls_and_fleet_tool**, and **e2e_tunnels** (server +
  worker + client, with admin-web for tunnels).
