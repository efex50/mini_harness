<!-- synced_at: 9f6d83a -->
# Client architecture

The `client` library and binary are the operator-facing frontends for the ACP harness. They provide a terminal REPL, one-shot prompting, and an isolated multi-tab Neovim UI. The crate also provides connection switching, compaction, file-transfer helpers, cast playback, diagnostics, an Admin HTTP client, and clients for the server-hosted Main Agent and the local design loop. The workspace binary exposes these frontends through its `client` feature.

## Boundaries

| Layer | Owner and responsibility |
|---|---|
| CLI and terminal | `src/main.rs` parses and dispatches the standalone client. [Terminal REPL](src/repl/ARCH.md) handles raw-mode input and streamed turns. |
| Neovim | `nvim_launcher.rs` extracts the embedded Lua runtime and launches Neovim. The [stdio bridge](src/nvim_bridge/ARCH.md) owns tabs, applies effects, and publishes JSON-RPC notifications. |
| Sessions and workflows | `session.rs` builds ACP connections, handles one-shot turns and compaction, and provides file-transfer helpers. `design.rs` drives the sans-I/O `workflow-core::DesignLoop` via `harness-agent::oneshot` (passing `DesignPromptConfig` from `DesignTool::name()`), with artifacts under `.mini_harness/designs/<id>/`. |
| Remote management | `main_client.rs` attaches to the server-owned Main Agent over fleet ctl and decodes `harness_wire::main_events::MainEventBody` (frame `kind` first, including `provision_card`). `admin_http.rs` calls Admin HTTP (`AdminToken = harness_wire::tokens::TokenView`). Fleet commands and profiles belong to the root CLI and `harness-agent`. |
| Shared infrastructure | `harness-agent` owns ACP, the backend catalog (`backends::{catalog, selection, preferences}`), history, settings, MCP and fleet ctl. `harness-core` provides permission, workspace, TLS, cast and console primitives. `repl-core` provides the bridge's sans-I/O tab state, approvals, advisory session locks and recording. `harness-diag` provides capture, storage, panic hooks and stdio guarding. |

The crate has no dependency on `server` or `worker`. [API.md](API.md) records the public Rust surface, bridge methods, HTTP endpoints and CLI options.

## Connection and execution

The standalone REPL and one-shot CLI require a server address. Neovim uses a local ACP backend by default and can opt into a remote ACP server or attach a Main Agent tab. `SessionSwitcher` creates either local or remote sessions from the same base configuration. A regular switch overlays backend, model, reasoning, permission and history settings; REPL and Neovim pickers (`catalog/update`) derive from `harness-agent`'s backend catalog. The Neovim settings editor is schema-driven: `settings/get`/`settings/update` use `settings::{neovim_ui_schema, effective_json_value, validate_ui_field_value}` over `SETTINGS_DESCRIPTORS` (`dashboard/settings_model.lua` keeps only a pre-response fallback; enum options still come from the catalog), while the terminal REPL's `/settings` subcommands remain hand-parsed in `local_cmds.rs`. Compaction first tries the configured native route, then can use an ephemeral summarizer with auto-read, history off and MCP disabled before seeding a replacement session. Local subagent/scope escalations use `ChannelEscalator::with_receiver()` (`EscalationReceiver` / `EscalationReply`) to emit allow-once/deny approvals with a canonical scope path and binding hash. Neovim tabs keep queued prompts in a bounded per-tab queue/session inbox (32 items): `<CR>`/`<M-CR>`/`<C-s>` queue, `<C-CR>` and `:MhSteer` steer, `<M-S-CR>` sends now, `:MhQueue` and `:MhQueueClear` manage entries, statusline shows `Q:n`, and turn end auto-drains/merges.

One-shot runs drain the event channel while the turn is running, reject permission prompts, and cancel on Ctrl+C. Output filtering affects presentation. The quota-aware entry point bounds retries and checks for in-band quota errors. File-transfer helpers require a caller-controlled approval gate before I/O. Uploads are confined, size-limited and hashed. Downloads use a temporary file in the workspace, verify size and SHA-256, fsync and publish to a destination selected to avoid overwriting existing files.

Fleet worker lists use the resolved ctl target. The REPL reuses its remote connection options for worker queries. The Neovim worker panel refreshes on demand and polls following a successful fetch. Fleet ctl authorizes each operation at the server. The root fleet CLI resolves explicit connection options before profile values and the default address, with TLS merged field by field. Profiles are stored in `~/.mini_harness/fleet_profiles.json`, with a mode-`0600` file and a mode-`0700` parent on Unix. Writes use a synced temporary file and atomic replacement. The first login sets the default unless another default is already set, and `--set-default` changes it. The bridge's `--shell` mode sends one command per line to a worker over ctl. It uses no local PTY for that mode.

## Neovim launch and isolation

The Lua bundle is embedded with `include_str!` and extracted without runtime package installation under `mini-harness/nvim-rt/<crate-version>-<bundle-hash>`. The hash covers length-prefixed names and contents. The cache uses absolute `XDG_CACHE_HOME` or falls back to `$HOME/.cache`. Managed directories reject symlinks and foreign owners. On Unix directories use mode `0700`; files are written through exclusive `0600` temporary files, renamed, and the directories synced. Extraction repairs modified bundle files.

The launcher validates bridge arguments before starting `nvim --clean` with explicit init, escaped runtime path, `-i NONE`, `noexrc` and `nomodeline`. `NVIM_APPNAME=mini-harness` isolates state. The Lua entry point stops the Neovim RPC listener and disables swap, undo files and shada. Remote ACP credentials come from the environment. Main and Admin auth can use one-shot files. Credentials stay out of Lua RPC payloads for connection setup and out of bridge argv.

On Unix `--debug-cinema` starts Neovim inside a PTY and relays I/O and `SIGWINCH`. Its mode-`0600` asciicast v2 contains raw output, input and resize events. The recording can contain sensitive keystrokes. The default destination is `$XDG_STATE_HOME/mini_harness/debug-cinema-<secs>.cast`, with a home-log fallback.

## Media and diagnostics

`CastPlayer` sanitizes each output event and builds vt100 keyframes to seek without replaying the whole file. `PtyRelay` spawns a user-initiated Unix shell in its own session, scrubs Neovim/UI environment variables, filters output and can record. Both use the stateful `AnsiFilter` allowlist for safe terminal controls. Bridge PTY shells and Neovim's floating terminal run locally with the user's privileges. The starting directory and agent permission mode do not sandbox those processes. The bridge refuses its local shells for remote-server tabs.

| File | Source and controls |
|---|---|
| `nvim-ui.jsonl` | Lua logger writes lifecycle and caught errors. Override via `MINI_HARNESS_NVIM_LOG`. Callers keep prompts, RPC payloads and credentials out of log context. View with `:MhUiLog`. |
| `bridge-diag.jsonl` | `diag.rs` writes redacted warnings and errors. Disable with `MINI_HARNESS_NO_DIAG_FILE=1`. |
| `bridge-stderr.log` | The Unix stdio guard redirects bridge fd 1/2 into diagnostics after taking protocol stdout. |

The JSONL defaults use `$XDG_STATE_HOME/mini_harness/` with a `~/.mini_harness/logs/` fallback, mode `0600`, and rotation to `.1` at 2 MiB. Sinks refuse non-regular files. The stderr capture uses the `~/.local/state/mini_harness/` fallback. `MINI_HARNESS_LOG` controls the capture filter.

## Verification entry points

Rust tests live alongside the modules and under `src/{nvim_bridge,repl}/tests.rs`. The zero-plugin Lua suite at `nvim/tests/run.lua` covers the UI components and integrated init. Run it separately with `nvim --headless -u NONE -l crates/client/nvim/tests/run.lua`. Workspace suites include `e2e_acp_and_remote`, `e2e_fleet`, `e2e_tls_and_fleet_tool` and `e2e_tunnels` with their required features.
