<!-- synced_at: HEAD_AFTER_COMMIT -->
# worker-lite — Architecture

`crates/worker-lite` is a thin binary crate: its entire implementation is `src/main.rs` (71 lines).
It reuses the `worker` crate's daemon, CLI, configuration and `harness-core` protocol instead of
duplicating the ~7,600-line shared worker runtime. CLI contract is in `API.md`.

## 1. Purpose & Role

Package/binary `worker-lite` (`0.1.0`, Rust 2024, `publish = false`, workspace member
`crates/worker-lite`); declared purpose: `"Minimal fleet worker daemon (exec, files, health,
inventory; no ACP/PTY)"` (CLI `about` in `API.md`).

Role: the low-resource fleet agent used on restricted machines. It connects to the fleet server
and serves the core worker surface (exec, file transfer, health, inventory, introspection) without
the ACP agent runtime or interactive PTY shells that the full `worker` binary adds.

The crate is not a library and has no modules besides `main.rs`. All daemon behavior lives in
`worker`, so bug fixes and protocol changes apply to both binaries automatically.

## 2. Minimal Dependency Profile & Isolation

`Cargo.toml` declares six direct dependencies:

| Dependency | Declaration | Purpose |
|---|---|---|
| `harness-core` | workspace | Core protocol, TLS, permissions, fleet types, core tools |
| `worker` | `{ path = "../worker", default-features = false }` | Shared fleet daemon, CLI, config, install/update/policy |
| `anyhow` | workspace | Error propagation |
| `clap` | workspace | Argument/subcommand parsing |
| `tokio` | workspace | Async runtime |
| `serde_json` | workspace | JSON-RPC payloads |

`worker` defines `default = ["acp", "shell-pty"]`, `acp = ["dep:harness-agent"]`, `shell-pty = []`.
Because `worker-lite` sets `default-features = false` and enables neither:

- **No ACP runtime.** The optional `harness-agent` dependency is absent: no ACP sessions, backends,
  history store, MCP plumbing or agent tools.
- **No PTY implementation.** `worker/src/fleet/mod.rs` gates `pub mod pty` behind
  `#[cfg(all(unix, feature = "shell-pty"))]`; `shell/*` handlers still exist, with non-`shell-pty`
  branches denying requests (`API.md`).
- **No prompt-task/session surface.** `fleet/run_task`, `sessions/list`, `sessions/history` are
  `acp`-only and return `ERR_INVALID_PARAMS` (`API.md`).
- **No scope or skills capabilities.** `connection.rs` sets `scope`/`skills` to `cfg!(feature = "acp")`
  (`false`). `subdir` is advertised unconditionally, though subdir tasks run via unsupported
  `fleet/run_task`.
- **No agent tool exports.** `worker/src/lib.rs` re-exports `harness_agent::{acp, config, history,
  tools}` only with `acp`; otherwise it re-exports `harness_core::tools`.

What remains: the shared worker runtime (`fleet/worker.rs` and `fleet/worker/` submodules), TLS and
Ed25519 auth, workspace guard, policy/audit, managed config, inventory, desktop consent, port
tunnels, self-update, OS-update handling, `install`, `update`, `policy_cli`, `platform`, plus
`harness-core`'s core tools and fleet protocol. `harness-core` brings the `tracing` facade
transitively; no `tracing-subscriber`, `harness-diag` or `repl-core` is in the graph. `libc`
remains (from `harness-core`/`worker`) even without `shell-pty`.

**Isolation caveat.** `default-features = false` guarantees a minimal build only when worker-lite is
resolved alone (`cargo build -p worker-lite`, `cargo tree -p worker-lite`). Cargo unifies features
per package within one build invocation: a `--workspace` build also builds the root `mini_harness`
package, whose default `full` feature enables `worker/acp` and `worker/shell-pty`. Verify the
minimal profile with the package-scoped build.

## 3. Entry Point & Feature Wiring

`src/main.rs` wraps `worker`: `Cli` (`WorkerArgs` + optional `WorkerSubcommand`) either dispatches
`run_action` or builds `WorkerConfig` via `into_config()` and awaits `run_worker(cfg)`, propagating
nonzero exit codes (full entry-point flow and subcommands in `API.md`). Unlike full `worker`, it
omits the post-`run_worker` `harness_agent::tools::subagent_pool::shutdown_session_pool().await`
call because no ACP subagent pool exists.

Feature-sensitive wiring inside `worker`:
- `handle_tool_call`: with `acp`, forwards to `CallbackHandler`; without, `execute_core_tool_call`
  runs `harness_core::tools::execute_workspace_tool(WorkspaceSurface::FleetWorker, ...)` directly
  and applies `PermissionMode` (deriving read/shell classification from workspace descriptors).
- `advertised_tools`: without `acp`, intersects `workspace_tool_names(WorkspaceSurface::FleetWorker)`
  (see `API.md` for `CORE_WORKSPACE_TOOLS` subset) with `allow_tools` or `Toolset::Worker`.
- Capabilities: wired by feature flags and config (`connection.rs`); see the full advertised
  capability table in `API.md`.
- `worker/src/lib.rs` adds `#![cfg_attr(not(feature = "acp"), allow(dead_code))]` so ACP-only
  shared plumbing compiles cleanly in the lite configuration.

The shared `install` path understands both profiles: without `--full` it prefers a sibling
`worker-lite` binary and writes a "restricted" unit with `--permission auto-read
--max-permission auto-read`; the full profile writes `auto-all`, remote shell, upload and control
flags.

## 4. Capabilities vs Full Worker

| Capability | worker-lite | Full worker |
|---|---|---|
| Exec | Core `shell` tool and `fleet/exec_stream`; permission-gated | Yes + ACP prompt execution |
| Interactive PTY shells | No (feature off; caps `false`) | Yes on Unix with `shell-pty` |
| Files | `files/list`, `files/stat`, `files/read`; `files/write` only with `--allow-remote-upload` | Same |
| Health / heartbeat | Yes (`ping`, shared connection loop) | Yes |
| Inventory | Yes (`worker/inventory_collect`) | Yes |
| Logs / processes / kill | Yes (`introspect = true`) | Yes |
| Remote control | Opt-in (`--allow-remote-control`) | Same |
| Port tunnels / desktop consent | Shared; opt-in (`--allow-port-forward`, consent settings) | Same |
| Self-update / OS updates | Shared; signed unless `--no-self-update` | Same |
| Policy, audit, managed config | Shared | Same |
| Prompt tasks (`fleet/run_task`) | No ("not supported by worker-lite") | Yes with ACP |
| Session list/history | No ("not supported by worker-lite") | Yes with ACP |
| Project scope / pushed skills | No (caps advertised `false`) | Yes with ACP |
| Agent tools (`subagent`, `fleet`) | Not advertised/exported | Yes with ACP |
| Interactive approvals | No general UI; `Ask` forwards only exec approvals to fleet server | Full ACP permission flow |
| Tool permission behavior | `ls`/`read`/`search` allowed; `edit`/`shell` only in `auto-all`, or `shell` in `ask` after remote approval. `plan`/`auto-read` deny mutation/exec; `ask` denies non-shell calls. | Agent runtime applies its own flow |

Because the restricted install profile pins `auto-read` (and its ceiling), an installed worker-lite
is read-oriented by default: reads and inventory work, while exec/edit require a different
permission configuration.

## 5. Build & Verification

```bash
cargo build -p worker-lite
cargo tree -p worker-lite -e normal | grep -E 'harness-agent'                 # expect no output
cargo tree -p worker-lite -e features | grep -E 'worker feature "(acp|shell-pty)"'  # expect no output
cargo run -p worker-lite -- --help
```

Use this package-scoped build for isolation checks (see §2 isolation caveat). Runtime smoke tests
should cover connect/handshake, `worker/ping`, `files/list`/`files/read`,
`worker/inventory_collect`, a permitted `shell` call under `--permission auto-all`, and rejection of
`fleet/run_task`, `sessions/list`, `sessions/history` with the lite "not supported" error.
