# mini_harness Workspace Architecture

> Scope: root `Cargo.toml`, `src/lib.rs`, `src/main.rs`, and the six crate documents under
> `crates/*/architecture.md`. This describes the workspace as implemented; it does not modify code.

## 1. Workspace Overview & Dependency Graph

`mini_harness` is a Cargo workspace (resolver 2) with seven packages: the root facade/binary
plus six crates. Dependency edges are acyclic and point toward `harness-core`, which has no
workspace-crate dependencies.

```text
                          +--------------------------------------+
                          | mini_harness (root ".", lib + bin)   |
                          | thin facade + unified CLI            |
                          +------------------+-------------------+
         always      always        [server]     [client]      [worker]
            |           |              |             |             |
            v           v              v             v             v
      harness-core  harness-agent    server        client       worker
            ^           ^              |             |             |
            |           |              v             v             v
            |           +--------> harness-agent ---+-------> harness-core
            +------------------------------------------------------+

      separate workspace member (not a root feature):
      worker-lite (bin) --> worker (default-features = false) --> harness-core
```

| Consumer | Depends on | Notes |
|---|---|---|
| root `mini_harness` | `harness-core`, `harness-agent` | Required. `worker`, `server`, `client` are optional per feature. |
| `harness-agent` | `harness-core` | ACP runtime built on core RPC/TLS/tools. |
| `server` | `harness-core`, `harness-agent` | Never depends on `worker`, `worker-lite`, or `client`; they connect over the wire. |
| `client` | `harness-core`, `harness-agent` | No dependency on `server` or `worker`. |
| `worker` | `harness-core`; optional `harness-agent` | `acp` feature enables `harness-agent`; defaults are `["acp", "shell-pty"]`. |
| `worker-lite` | `worker` with `default-features = false`, `harness-core` | Reuses the worker daemon; excludes ACP and PTY. |

Root package dependency declarations: `harness-core` and `harness-agent` are mandatory;
`worker`, `server`, and `client` are optional workspace dependencies. `worker-lite` is built
directly with `cargo build -p worker-lite`; it is not exposed as a root feature.

## 2. Root Facade Crate (`src/lib.rs`, `src/main.rs`)

### Facade re-exports

`src/lib.rs` is deliberately thin: it re-exports workspace crates under the historical
`mini_harness::*` paths.

| Re-export | Gate | Source |
|---|---|---|
| `acp, backends, config, history, mcp, primer, settings, tools, usage` | always | `harness-agent` |
| `permission, proxy_proto, rpc` | always | `harness-core` |
| `update`, `tls` modules | always | `harness-core` (plus `server::tls::generate_self_signed_cert` under `server`) |
| `admin, profile, remote, serve_cli, serve_config, server_settings` | `server` | `server` |
| `nvim_bridge, nvim_launcher, repl, session` | `client` | `client` |
| `worker_cli, worker_install, worker_policy_cli` | `worker` | `worker` |
| `fleet` | mixed | `harness-agent::fleet`; adds `server::fleet` under `server`, `worker::fleet` under `worker`, `pty` under `shell-pty` |

### Binary and CLI

`src/main.rs` starts with `compile_error!` unless at least one of `worker`, `client`, or
`server` is enabled. With no subcommand it runs the local interactive client (REPL when
interactive, otherwise one-shot); a slim build without `client` fails with a feature hint.
On every exit path it shuts down the subagent session pool.

| Subcommand | Feature | Purpose |
|---|---|---|
| `ui [-- nvim args]` | `client` | Isolated Neovim UI. |
| `nvim-bridge` | `client` | JSON-RPC stdio bridge spawned by the Lua UI. |
| `connect HOST[:PORT]` | `client` | Remote ACP client; default port 7878. |
| `history` | `client` | List saved conversation sessions. |
| `fleet` | `client` | `login`, `profiles`, `logout`, `list`, `exec`, `tool`, `prompt`, `cancel`, `forward`, `ls`, `cp`, `pull`, `push`. |
| `serve` | `server` | Start the fleet/ACP bridge and optional admin listener. |
| `tls-keygen` | `server` | Generate a self-signed certificate and key. |
| `worker` | `worker` | Run the daemon, or `policy-keygen`, `policy-sign`, `access-log`, `install`, `uninstall`. |
| `admin-mcp` | `admin-web` (hidden) | Internal MCP bridge for the web admin agent. |
| `mcp-serve` | always | Local stdio MCP server rooted at `--root`. |
| `mcp-proxy` | always | Proxy stdio MCP to a remote TCP MCP bridge. |
| `settings` | always | `show`, `compact-model`, `compact-reasoning`, `advisor-model`, `reset`. |
| `tool` | always | Direct local `ls`, `read`, `edit`, `shell`, `subagent`, `search`. |

Global client flags cover backend selection (`--backend agy|gemini|claude|claude-adapter|opencode|custom`,
`--cmd`, `--model`, `--reasoning`), workspace and policy (`--cwd`, `--permission`,
`--allow-agent-tools`, `--allow-outside-workspace`, `--no-mcp`), sessions (`--prompt/-p`,
`--repl`, `--resume/-r`, `--continue/-c`, `--no-history`), and output (`--output-filter`,
`--final-only`, `--quiet-tools`, `--show-thoughts`, `--rtk`, `--no-rtk`). `connect`,
`worker`, and `fleet` also accept `--tls`, `--tls-ca`, `--tls-server-name`, and
`--tls-insecure`.

### Features

| Feature | Definition | Effect |
|---|---|---|
| `default` | `full` | Full build. |
| `full` | `server`, `admin-web`, `worker`, `client`, `shell-pty` | Everything below. |
| `worker` | `dep:worker`, `worker/acp` | Embeds the full worker daemon with ACP. |
| `shell-pty` | `worker`, `worker/shell-pty` | Adds Unix interactive PTY shells. |
| `client` | `dep:client` | REPL, one-shot, Neovim UI/bridge, fleet CLI. |
| `server` | `dep:server` | Fleet/ACP bridge server. |
| `admin-web` | `server` | Embedded admin HTTP/SSE/WS UI. |

## 3. Crate Index

| Crate / type | Architecture doc | Role | Key responsibility |
|---|---|---|---|
| `harness-core` — lib | [crates/harness-core/architecture.md](crates/harness-core/architecture.md) | Shared foundation | Fleet wire types, NDJSON JSON-RPC, rustls TLS, Ed25519 identity, policy/leases/audit, KVKK, signed updates, PROXY protocol, workspace tools and `WorkspaceGuard`. |
| `harness-agent` — lib | [crates/harness-agent/architecture.md](crates/harness-agent/architecture.md) | Agent runtime | Backend presets/catalogs, `AcpSession` and process/session pools, MCP server/proxy/bridge, subagent broker and roles, settings/history/primer/usage, fleet controller client and profiles. |
| `worker` — lib + bin `worker` (bin requires `acp`) | [crates/worker/architecture.md](crates/worker/architecture.md) | Full fleet daemon | Outbound connect/authenticate, exec/files/health/inventory/introspection, optional ACP prompt tasks and PTY shells, local policy/lease/audit/KVKK, desktop consent, tunnels, signed self-update. |
| `worker-lite` — bin only | [crates/worker-lite/architecture.md](crates/worker-lite/architecture.md) | Minimal fleet daemon | Reuses `worker` with ACP and PTY compiled out: exec, files, health, inventory, introspection, policy and updates for restricted machines. |
| `server` — lib + bin `server` | [crates/server/architecture.md](crates/server/architecture.md) | Fleet hub and admin server | One listener multiplexing worker/controller/legacy-ACP handshakes; `FleetState`; tokens, registry, audit, inventory, tasks, tunnels, scheduler, webhooks, OIDC/RBAC; admin HTTP/SSE/WebSocket and embedded web UI. |
| `client` — lib + bin `client` | [crates/client/architecture.md](crates/client/architecture.md) | Operator frontend | REPL and one-shot prompt, isolated Neovim launcher and NDJSON bridge, session switching/compaction, approvals, client-side file transfer, fleet presentation. |

The root package itself is a facade and unified CLI; its modules are described in section 2.

## 4. End-to-End System Topology

### A. Local: Neovim, REPL, one-shot

```text
mini_harness [ui | REPL | -p ...]
   |-- ui: nvim --clean (embedded Lua) <--NDJSON--> nvim-bridge ----+
   '-- REPL / one-shot ----------------------------------------------+
                                                                     v
                                                               AcpSession
                                                                    | JSON-RPC
                                                                    v
                                                          ACP backend process
                                                 (agy/gemini, claude, opencode, custom)
                                                                    |
                                        loopback MCP bridge <-------'
                                        mini_harness mcp-proxy
                                                |
                                                v
                                  harness tools: ls/read/edit/shell/
                                  search/subagent/fleet (policy-gated)
```

The client spawns the backend locally. `AcpSession` routes per-session traffic through a
`CallbackHandler`; tools execute in-process or via the per-session loopback MCP bridge, under
`WorkspaceGuard` and the active permission mode.

### B. Remote `connect`

```text
mini_harness connect HOST[:PORT] --token ... [TLS flags]
        |
        '-- TCP, optionally TLS --> server fleet listener :7878
                                     first line type="hello" (legacy ACP bridge)
                                     |
                                     '-- server spawns a local ACP backend
                                         lazy ACP slot (default idle release 300 s)
                                         MCP tool proxy + chunked file transfer
```

The same server listener also accepts `worker_hello` and `ctl_hello`; the first NDJSON line's
`type` selects worker, controller, or legacy-ACP handling.

### C. Fleet: hub, workers, admin web UI

```text
       fleet controllers                                  browsers / operators
  mini_harness fleet ... (ctl_hello)              admin UI :7879 (HTTP/S + SSE/WS)
             |                                                  |
             '----------------------+---------------------------'
                                    v
                          +---------------------+
                          |   server :7878      |
                          |   FleetState hub    |
                          | tokens / registry   |
                          | audit / inventory   |
                          | tasks / tunnels     |
                          | scheduler / hooks   |
                          +----------+----------+
                                     ^  worker_hello (outbound TCP/TLS, heartbeat)
                    +----------------+----------------+
                    |                                 |
              worker (full)                      worker-lite
       ACP prompts + PTY shells            exec/files/health/inventory
       exec/files/health/...               no ACP, no PTY
```

Workers always dial out to the hub; the server does not dial workers. Controllers issue
list/exec/tool/prompt/cancel/file/tunnel operations through the ctl channel. The admin listener
serves the embedded UI, REST endpoints, SSE event streams, and shell/VNC/RDP WebSockets.
Tunnels relay TCP/desktop traffic to a worker's loopback port, where the worker enforces its own
allowlist and consent policy.

## 5. Cross-Cutting Security & Isolation Boundaries

| Boundary | Mechanism |
|---|---|
| **Worker-lite isolation** | `worker` is built with `default-features = false`: no `harness-agent`, no ACP prompt/session surface, no PTY code. Capabilities advertise `prompt = false`, `sessions = false`, `shell_pty = false`; `fleet/run_task`, `sessions/list`, and `sessions/history` return "not supported by worker-lite". It advertises only core tools (`ls`, `read`, `edit`, `shell`, `search`). The restricted install profile pins `auto-read`. Verify with a package-scoped build: a workspace-wide build can unify features and enable `worker/acp` through the root `full` feature. |
| **TLS transport** | rustls + ring, TLS 1.2/1.3, 10-second handshake timeout. Optional plain TCP; custom CA, SNI override, and an explicit `--tls-insecure` skip-verify mode (dangerous, opt-in). PROXY v1/v2 is parsed only for trusted CIDRs and fails closed on malformed or spoofed headers. |
| **Worker identity** | Ed25519 challenge-response over a domain-separated transcript binding worker ID, challenge, nonce, and (for rotation) the new key. Credentials are versioned, 0600, atomically saved; server modes are `activate`, `ed25519`, `rotate`, and `legacy`. Worker IDs are validated. Server tokens have disjoint `worker`/`client`/`ctl`/`admin` roles and constant-time checks. |
| **Workspace & shell** | `WorkspaceGuard` canonicalizes the root and rejects traversal and symlink escapes. `edit` protects `.git/config` and `.git/hooks`. Confined shell uses `bwrap` with read-only system/CA/resolver mounts, a read-write workspace, protected Git files, a tmpfs `/tmp`, `--unshare-pid`, `--die-with-parent`, and `--unshare-net` when supported. Without `bwrap`, shell falls back to env-only mode; confined interactive shells fail closed. |
| **Policy & leases** | Worker policy parsing is fail-closed; `deny` wins over read/write/free-file rules; named actions execute without a shell, validate every argv element, and clear the environment. Signed `PolicyEnvelope` updates verify key, signature, worker binding, strictly increasing serial, skew, and expiry. Leases are in-memory, Ed25519-signed, deadline-bound to monotonic time, use-capped, and audited in a hash-chained JSONL log. Server-side leases use `lease-key.pk8`. |
| **Privacy & desktop consent** | KVKK policy and an employee-viewable, hash-chained access log live on the worker. Desktop ports 5900/3389 require local consent via unattended opt-in, a hook command, or an interactive prompt; consent is never decided by the server. |
| **Server/admin** | Token roles, RBAC levels (`viewer < operator < admin`), group-scope tags, Host/Origin/CSRF checks, login rate limits, step-up re-auth, and `dev`/`lan`/`internet` profiles. Webhooks enforce HTTPS and public-IP checks (SSRF guard); OIDC uses authorization code + PKCE with claim validation; audit records are redacted and rotated. |
| **Client/UI & subagents** | Neovim runs `--clean` with `noexrc nomodeline`; the extracted runtime is 0700/0600 and refuses symlinks. The bridge accepts only bounded NDJSON JSON-RPC (1 MiB lines), approvals are one-shot, and file transfers are 32 MiB / 128 KiB chunks with SHA-256 and atomic rename. The subagent broker uses a 0700 directory, 0600 socket, and 128-bit token, with depth/task/token/concurrency budgets. |
| **Updates** | Self-update manifests are Ed25519-signed over exact bytes and verified against compiled-in keys, with version, target, expiry, size, and SHA-256 checks; installation stages `.new`/`.old` and rolls back on an unhealthy start. With the default compiled-in key set (currently placeholders) no update key is configured, so updates are rejected unless real release keys are embedded or `--update-pubkey` supplies one. |

## 6. Testing & Verification

```bash
# Compile the whole workspace and all targets.
cargo check --workspace --all-targets
cargo build --workspace

# Workspace tests (root [[test]] required-features are in Cargo.toml).
cargo test --workspace

# Per-crate unit tests.
cargo test -p harness-core
cargo test -p harness-agent
cargo test -p worker
cargo test -p server
cargo test -p client
```

`worker-lite` isolation checks (from `crates/worker-lite/architecture.md`):

```bash
cargo build -p worker-lite
cargo tree -p worker-lite -e normal | grep harness-agent          # expect no output
cargo tree -p worker-lite -e features | grep -E 'worker feature "(acp|shell-pty)"'  # expect no output
cargo run -p worker-lite -- --help
```

Workspace end-to-end tests:

| Test | Required root features |
|---|---|
| `tests/e2e_acp_and_remote.rs` | `server`, `client` |
| `tests/e2e_fleet.rs` | `server`, `worker`, `client` |
| `tests/e2e_tls_and_fleet_tool.rs` | `server`, `worker`, `client` |
| `tests/e2e_tunnels.rs` | `server`, `admin-web`, `worker`, `client` |
| `tests/token_auth_e2e.rs` | `server` |
| `tests/admin_agent.rs`, `tests/admin_http_e2e.rs` | `admin-web` |

Additional integration tests include `tests/e2e_fleet_files.rs` and `tests/rmm_http_e2e.rs`.
With the default `full` feature set, `cargo test --workspace` enables all of them.

Build the embedded web UI (the server compiles `web/dist/index.html` with `include_str!`):

```bash
cd web && bun install && bun run build
```

TLS / remote smoke test:

```bash
cargo run -- tls-keygen --out-dir ./certs --san 127.0.0.1
cargo run -- serve --listen 127.0.0.1:7878 --tls-cert ./certs/server.crt --tls-key ./certs/server.key
cargo run -- connect 127.0.0.1:7878 --tls-ca ./certs/server.crt
```

