# worker-lite Architecture

`crates/worker-lite` is a thin binary crate: its entire implementation is `src/main.rs` (67 lines). It reuses the `worker` crate's daemon, CLI, configuration, and `harness-core` protocol instead of duplicating the roughly 7,600-line shared worker runtime.

## 1. Purpose & Role in Workspace

| Item | Value |
|---|---|
| Package / binary | `worker-lite` |
| Version / edition | `0.1.0` / Rust 2024 |
| Publish | `false` |
| Declared purpose | "Minimal fleet worker daemon (exec, files, health, inventory; no ACP/PTY)" |
| Workspace member | `crates/worker-lite` (root `Cargo.toml`) |

Role: provide the low-resource fleet agent used on restricted machines. It connects to the fleet server and serves the core worker surface (exec, file transfer, health, inventory, introspection) without the ACP agent runtime or interactive PTY shells that the full `worker` binary adds.

The crate is not a library and has no modules besides `main.rs`. All daemon behavior lives in `worker`, so bug fixes and protocol changes apply to both binaries automatically.

## 2. Minimal Dependency Profile & Isolation Guarantees

`crates/worker-lite/Cargo.toml` declares six direct dependencies:

| Dependency | Declaration | Purpose |
|---|---|---|
| `harness-core` | workspace | Core protocol, TLS, permissions, fleet types, core tools |
| `worker` | `{ path = "../worker", default-features = false }` | Shared fleet daemon, CLI, config, install/update/policy |
| `anyhow` | workspace | Error propagation |
| `clap` | workspace | Argument/subcommand parsing |
| `tokio` | workspace | Async runtime |
| `serde_json` | workspace | JSON-RPC payloads |

### What is switched off

`crates/worker/Cargo.toml` defines:

```toml
default = ["acp", "shell-pty"]
acp = ["dep:harness-agent"]
shell-pty = []
```

Because `worker-lite` sets `default-features = false` and enables neither feature:

- **No ACP runtime.** The optional `harness-agent` dependency is absent, so ACP sessions, backends, history store, MCP plumbing, and agent tools are not compiled into the lite build.
- **No PTY implementation.** `crates/worker/src/fleet/mod.rs` gates `pub mod pty` behind `#[cfg(all(unix, feature = "shell-pty"))]`; the PTY process type and all PTY code paths are compiled out. The `shell/*` RPC handlers still exist, but their non-`shell-pty` branches deny the request.
- **No prompt-task/session surface.** `fleet/run_task`, `sessions/list`, and `sessions/history` are compiled only under `acp`; in the lite build they return `ERR_INVALID_PARAMS: "not supported by worker-lite"`.
- **No scope or skills capabilities.** `connection.rs` sets `scope` and `skills` to `cfg!(feature = "acp")`, so the lite worker advertises both as `false`. `subdir` is advertised unconditionally, but subdir tasks run through `fleet/run_task`, which is unsupported here.
- **No agent tool exports.** `crates/worker/src/lib.rs` re-exports `harness_agent::{acp, config, history, tools}` only with `acp`; otherwise it re-exports `harness_core::tools`, which contains only core tools.

### What remains

The lite binary still contains the shared worker runtime: `fleet/worker.rs` and its `fleet/worker/` submodules, TLS and Ed25519 authentication, workspace guard, policy/audit, managed configuration, inventory, desktop consent, port tunnels, self-update, OS-update handling, `install`, `update`, `policy_cli`, and `platform`. It also links `harness-core`'s core tools and fleet protocol.

`harness-core` also brings in the `tracing` facade (with `tracing-core`) transitively. No `tracing-subscriber`, `harness-diag` or `repl-core` is in the graph.

`libc` is declared as a normal Unix target dependency in both `harness-core` and `worker`, so the `libc` crate remains in the graph even without `shell-pty`; what is excluded is the PTY code, not the `libc` dependency. Similarly, `worker-lite`'s direct manifest contains no TUI, HTTP-server, or WebSocket crate; those dependencies belong to the `server` and `client` crates.

### Isolation caveat

The `default-features = false` edge guarantees a minimal build when `worker-lite` is resolved alone (for example `cargo build -p worker-lite` or `cargo tree -p worker-lite`). Cargo unifies features for a shared package within one build invocation: a `--workspace` build also builds the root `mini_harness` package, whose default `full` feature enables `worker/acp` and `worker/shell-pty`. In that combined build the shared `worker` crate can be compiled with ACP/PTY enabled. Verify the minimal profile with the package-scoped commands in section 5.

## 3. Entry Point & Feature Wiring

`src/main.rs` is a small wrapper around `worker`:

1. Defines `Cli`, flattening `worker::cli::WorkerArgs` and adding an optional `worker::cli::WorkerSubcommand`.
2. If a subcommand is present, `run_action` dispatches directly into the shared `worker` implementation:
   - `PolicyKeygen` → `worker::policy_cli::keygen`
   - `PolicySign` → `worker::policy_cli::sign`
   - `AccessLog` → `worker::cli::print_access_log`
   - `Install` → `worker::install::install`, printing the report and post-install steps
   - `Uninstall` → `worker::install::uninstall`, printing removed/missing paths
3. Otherwise calls `cli.args.into_config()` to produce `worker::fleet::worker::WorkerConfig`, then awaits `run_worker(cfg)`.
4. Exits with the daemon's nonzero status code when `run_worker` returns one.

The full `worker` entry point is nearly identical, but after `run_worker` it calls `harness_agent::tools::subagent_pool::shutdown_session_pool().await`. `worker-lite` omits that call because it has no ACP subagent pool. Its comment still notes that "warm and parked ACP processes must not outlive the worker", inherited from the shared template.

Feature-sensitive wiring inside `worker`:

- `handle_tool_call`: with `acp`, requests are forwarded to `CallbackHandler`; without `acp`, `execute_core_tool_call` runs `harness_core::tools::execute_core_tool` directly and applies `PermissionMode`.
- `advertised_tools`: starts from `HARNESS_TOOL_NAMES` and, when `acp` is off, filters out `subagent` and `fleet`. The lite worker therefore advertises `ls`, `read`, `edit`, `shell`, and `search`.
- Capability advertisement in `run_worker_connection` computes:
  - `prompt = cfg!(feature = "acp") && allow_prompt` → false for lite
  - `sessions = cfg!(feature = "acp") && persist_history` → false for lite
  - `shell_pty` / `shell_reattach = allow_remote_shell && cfg!(all(unix, feature = "shell-pty"))` → false for lite
  - `exec_stream = true`, `introspect = true`, `files = true`, `ed25519_auth = true`
  - `remote_approval = (permission == Ask)`, `upload = allow_remote_upload`, `configure = managed`
- `crates/worker/src/lib.rs` adds `#![cfg_attr(not(feature = "acp"), allow(dead_code))]` so shared plumbing that only ACP uses compiles cleanly in the lite configuration.

The shared `install` path also understands the two profiles: without `--full` it prefers a sibling `worker-lite` binary and writes a "restricted" unit with `--permission auto-read --max-permission auto-read`; the full profile writes `auto-all`, remote shell, upload, and control flags.

## 4. Capabilities vs Full Worker

| Capability | worker-lite | Full worker |
|---|---|---|
| Exec | Yes via core `shell` tool and `fleet/exec_stream`; permission-gated | Yes, plus ACP prompt execution |
| Interactive PTY shells | No (feature off; caps false) | Yes on Unix with `shell-pty` and `--allow-remote-shell` |
| Files | `files/list`, `files/stat`, `files/read`; `files/write` only with `--allow-remote-upload` | Same |
| Health / heartbeat | Yes (`ping`, shared connection loop) | Yes |
| Inventory | Yes (`worker/inventory_collect`) | Yes |
| Logs / processes / kill | Yes (`introspect = true`) | Yes |
| Remote control | Opt-in via `--allow-remote-control` | Same |
| Port tunnels / desktop consent | Shared implementation; opt-in via `--allow-port-forward` and consent settings | Same |
| Self-update / OS updates | Shared implementation; signed updates unless `--no-self-update` | Same |
| Policy, audit, managed config, KVKK | Shared implementation | Same |
| Prompt tasks (`fleet/run_task`) | No; returns "not supported by worker-lite" | Yes with ACP |
| Session list/history | No; returns "not supported by worker-lite" | Yes with ACP |
| Project scope (`scope` cap) and pushed skills (`skills` cap) | No; capabilities advertised as `false` | Yes with ACP |
| Agent tools (`subagent`, `fleet`) | Not advertised or exported | Yes with ACP |
| Interactive permission approvals | No general approval UI; Ask mode only forwards exec approvals to the fleet server | Full ACP permission flow |
| Tool permission behavior | `ls`/`read`/`search` allowed; `edit`/`shell` only in `auto-all`, or `shell` in `ask` after remote approval. `plan` and `auto-read` deny mutation/exec. In `ask`, non-shell tool calls are denied outright. | Agent runtime applies its own permission flow |

Because the restricted install profile pins `auto-read` (and its ceiling), an installed `worker-lite` is read-oriented by default: file reads and inventory work, while exec/edit require a different permission configuration. The daemon code supports exec, but the default profile does not enable it.

## 5. Build & Verification

From the workspace root:

```bash
# Compile the minimal binary
cargo build -p worker-lite

# Inspect the isolated dependency graph: must not contain harness-agent
cargo tree -p worker-lite -e normal | grep -E 'harness-agent'   # expect no output

# Inspect enabled features: worker should have neither acp nor shell-pty
cargo tree -p worker-lite -e features | grep -E 'worker feature "(acp|shell-pty)"'  # expect no output

# CLI smoke check
cargo run -p worker-lite -- --help
```

The package-scoped build is the meaningful isolation check. A `cargo build --workspace` can enable `worker/acp` and `worker/shell-pty` through the root package's default `full` feature, as described in section 2.

Runtime smoke tests should cover: connect/handshake, `worker/ping`, `files/list`/`files/read`, `worker/inventory_collect`, a permitted `shell` call under `--permission auto-all`, and rejection of `fleet/run_task`, `sessions/list`, and `sessions/history` with the lite "not supported" error.
