<!-- synced_at: b0013d7 -->
# mini_harness Workspace Architecture

> Scope: root `Cargo.toml`, `src/lib.rs`, `src/main.rs`, and the per-crate documents under
> `crates/*/ARCHITECTURE.md` (overview), `crates/*/API.md` (contract), and `crates/**/src/**/ARCH.md`
> (large-module internals). This describes the workspace as implemented.
>
> Related: [docs/architecture_design.md](docs/architecture_design.md) (design summary and
> rationale), [docs/archive/nvim_repl_ui_plan.md](docs/archive/nvim_repl_ui_plan.md) (Neovim UI / `repl-core`
> design and status), [TODO.md](TODO.md) (open work).

## Documentation Map

Architecture docs live next to the code they describe (not under `docs/`). Each crate has:

- `crates/<crate>/ARCHITECTURE.md` — overview: purpose, boundaries, layering, invariants, decisions
  and rationale, gotchas.
- `crates/<crate>/API.md` — external contract: public items with signatures, parameter/return
  types, traits, error types, and preconditions.
- `crates/<crate>/src/<module>/ARCH.md` — only for large, branching modules: internal flow, lock
  ordering, and traps.

Ownership is derived from location: a document covers its own folder and subfolders, except any
subfolder that has its own `ARCH.md`; there is no separate path list. Every document starts with
`<!-- synced_at: <git sha> -->`. If files under its scope changed between that SHA and `HEAD`, the
document is stale and must be refreshed. The map below is derived from the tree, not maintained by
hand.

| Crate | Document | One-line scope |
|---|---|---|
| `harness-core` | [ARCHITECTURE.md](crates/harness-core/ARCHITECTURE.md) | Shared foundation: fleet wire types, NDJSON JSON-RPC, TLS, identity, policy, tools, `WorkspaceGuard`. |
| `harness-core` | [API.md](crates/harness-core/API.md) | Public Rust surface for proto, RPC, tools, scope and leases. |
| `harness-core` | [src/fleet/ARCH.md](crates/harness-core/src/fleet/ARCH.md) | Fleet wire internals: versioned types, capability flags, limits. |
| `harness-core` | [src/tools/ARCH.md](crates/harness-core/src/tools/ARCH.md) | Workspace tool internals: registry, dispatch, output limits, grants. |
| `harness-core` | [src/tools/web/ARCH.md](crates/harness-core/src/tools/web/ARCH.md) | Web tool internals: read-only fetch/search and the egress proxy. |
| `harness-diag` | [ARCHITECTURE.md](crates/harness-diag/ARCHITECTURE.md) | Diagnostics: `tracing-subscriber` stack, redacting log layer, `LogStore`, panic hook, stdio guard. |
| `harness-diag` | [API.md](crates/harness-diag/API.md) | Diagnostics capture/query API contract. |
| `harness-wire` | [ARCHITECTURE.md](crates/harness-wire/ARCHITECTURE.md) | Shared public wire DTOs (server ↔ Rust client); `serde` only, never in worker/worker-lite. |
| `harness-wire` | [API.md](crates/harness-wire/API.md) | Token view DTOs (`TokenView`, `Role`, `TokenStatus`, `TokenSource`, `TokenScope`, `AdminLevel`). |
| `repl-core` | [ARCHITECTURE.md](crates/repl-core/ARCHITECTURE.md) | Sans-IO REPL core: reducer, slash registry, hash-bound approval queue. |
| `repl-core` | [API.md](crates/repl-core/API.md) | `ReplCore`, effects, slash specs and approval queue contract. |
| `workflow-core` | [ARCHITECTURE.md](crates/workflow-core/ARCHITECTURE.md) | Sans-IO workflow state machines (`direct`, `design_loop`). |
| `workflow-core` | [API.md](crates/workflow-core/API.md) | `Workflow` trait, machines and registry contract. |
| `workflow-core` | [src/design_loop/ARCH.md](crates/workflow-core/src/design_loop/ARCH.md) | Design-loop internal flow and state machine. |
| `harness-agent` | [ARCHITECTURE.md](crates/harness-agent/ARCHITECTURE.md) | ACP client, backends, MCP, subagents/roles, settings, history. |
| `harness-agent` | [API.md](crates/harness-agent/API.md) | Public agent-runtime surface contract. |
| `harness-agent` | [src/accounts/ARCH.md](crates/harness-agent/src/accounts/ARCH.md) | Account registry, routing, quota, isolation and launch planning. |
| `harness-agent` | [src/tools/subagent/ARCH.md](crates/harness-agent/src/tools/subagent/ARCH.md) | Subagent pools, background jobs, advisor and the tree-wide broker. |
| `worker` | [ARCHITECTURE.md](crates/worker/ARCHITECTURE.md) | Full fleet daemon with optional ACP and PTY. |
| `worker` | [API.md](crates/worker/API.md) | Worker library and CLI contract. |
| `worker` | [src/fleet/worker/ARCH.md](crates/worker/src/fleet/worker/ARCH.md) | Worker daemon internals: request dispatch and per-concern modules. |
| `worker-lite` | [ARCHITECTURE.md](crates/worker-lite/ARCHITECTURE.md) | Minimal daemon reusing `worker` with ACP/PTY compiled out. |
| `worker-lite` | [API.md](crates/worker-lite/API.md) | CLI and served fleet-protocol contract. |
| `server` | [ARCHITECTURE.md](crates/server/ARCHITECTURE.md) | Fleet hub and admin server overview. |
| `server` | [API.md](crates/server/API.md) | Fleet/server/admin API contract (links per-module `src/*/API.md` references). |
| `server` | [src/admin/ARCH.md](crates/server/src/admin/ARCH.md) | Admin listener, bearer auth, RBAC, AdminAgent MCP bridge and SSE streams. |
| `server` | [src/fleet/server/ARCH.md](crates/server/src/fleet/server/ARCH.md) | Fleet hub internals: worker/ctl RPC, approvals, leases and origin relay. |
| `server` | [src/main_agent/ARCH.md](crates/server/src/main_agent/ARCH.md) | Main Agent hub, mode/provision gating, handoffs, projects and workflows. |
| `server` | [src/telegram/ARCH.md](crates/server/src/telegram/ARCH.md) | Telegram Bot API dispatch, ACL, step-up approvals, queues and media. |
| `client` | [ARCHITECTURE.md](crates/client/ARCHITECTURE.md) | Operator frontends: terminal REPL, one-shot and the Neovim UI. |
| `client` | [API.md](crates/client/API.md) | Client library and frontend contract. |
| `client` | [src/nvim_bridge/ARCH.md](crates/client/src/nvim_bridge/ARCH.md) | Neovim bridge and runtime: tabs, actor, orchestrator. |
| `client` | [src/repl/ARCH.md](crates/client/src/repl/ARCH.md) | Terminal REPL internals. |

## 1. Workspace Overview & Dependency Graph

`mini_harness` is a Cargo workspace (resolver 2) with eleven packages: the root facade/binary
plus ten crates. Dependency edges are acyclic and point toward the leaf crates `harness-core`,
`workflow-core`, and `harness-wire`, which have no workspace-crate dependencies.

```mermaid
flowchart TD
    root["mini_harness (root facade: lib + bin)"]
    server["server"]
    client["client"]
    worker["worker"]
    agent["harness-agent"]
    core["harness-core<br/>tracing facade only"]
    wf["workflow-core<br/>sans-IO state machines"]

    subgraph wireiso["worker-lite / core exclusion"]
        wire["harness-wire<br/>serde-only wire DTOs"]
    end
    subgraph lite["worker-lite isolation: no harness-agent, harness-diag, repl-core, tracing-subscriber"]
        wl["worker-lite (bin)"]
    end
    subgraph sansio["Sans-IO boundary: ReplCore; no crossterm, tokio, harness-agent"]
        repl["repl-core"]
    end
    subgraph diagiso["tracing-subscriber isolation"]
        diag["harness-diag"]
    end

    root --> core
    root --> agent
    root -. "feature server" .-> server
    root -. "feature client" .-> client
    root -. "feature worker" .-> worker

    server --> core
    server --> agent
    server --> wf
    server --> wire
    client --> wf
    client --> wire
    agent --> wf
    client --> core
    client --> agent
    client --> diag
    client --> repl
    worker --> core
    worker -. "feature acp" .-> agent
    wl -- "default-features = false" --> worker
    wl --> core
    agent --> core
    repl --> core
    diag --> core
```

| Consumer | Workspace dependencies | Notes |
|---|---|---|
| root `mini_harness` | `harness-core`, `harness-agent` | Required. `worker`, `server`, `client` are optional per feature. |
| `harness-core` | none | Uses the `tracing` facade only; installs no subscriber. |
| `harness-diag` | `harness-core` | The only crate with a normal `tracing-subscriber` dependency (`client` uses it as a dev-dependency). |
| `harness-wire` | none | Public wire DTOs (`TokenView`, `MainEventFrame`/`MainEventBody`, `FleetAlert`); `serde` + `serde_json` only, never in `harness-core`, `worker`, or `worker-lite`. |
| `repl-core` | `harness-core` | `ReplCore` is Sans-IO; the crate has no `crossterm`, `tokio`, or `harness-agent`. |
| `workflow-core` | none | Sans-IO `direct` / `design_loop` workflow state machines; external deps only (`ring`, `serde`, `serde_json`). |
| `harness-agent` | `harness-core`, `workflow-core` | ACP runtime built on core RPC/TLS/tools. |
| `server` | `harness-core`, `harness-agent`, `workflow-core`, `harness-wire` | Never depends on `worker`, `worker-lite`, or `client`; they connect over the wire. |
| `client` | `harness-core`, `harness-agent`, `harness-diag`, `repl-core`, `workflow-core`, `harness-wire` | No dependency on `server` or `worker`. |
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
| `accounts, acp, backends, config, history, mcp, primer, settings, tools, usage` | always | `harness-agent` |
| `permission, proxy_proto, rpc` | always | `harness-core` |
| `update`, `tls` modules | always | `harness-core` (plus `server::tls::generate_self_signed_cert` under `server`) |
| `admin, main_agent, profile, projects, provision, remote, serve_cli, serve_config, server_settings, telegram` | `server` | `server` |
| `admin_http, design, diag, escalation, main_client, nvim_bridge, nvim_launcher, repl, session` | `client` | `client` |
| `worker_cli, worker_install, worker_policy_cli` | `worker` | `worker` |
| `fleet` | mixed | `harness-agent::fleet`; adds `server::fleet` under `server`, `worker::fleet` under `worker`, `pty` under `shell-pty` |

### Binary and CLI

`src/main.rs` starts with `compile_error!` unless at least one of `worker`, `client`, or
`server` is enabled. With no subcommand it runs the local interactive client (REPL when
interactive, otherwise one-shot); a slim build without `client` fails with a feature hint.
It shuts down the subagent session pool before exiting. With
`client` enabled it installs the diagnostics pipeline (`diag::init_global`) at startup.
`harness-diag` and `repl-core` are not re-exported as crates; they are reached through `client`.

| Subcommand | Feature | Purpose |
|---|---|---|
| `ui [bridge options] [-- nvim args]` | `client` | Isolated Neovim UI; `--debug-cinema[=<path>]` records the session (Unix). |
| `nvim-bridge` | `client` | JSON-RPC stdio bridge spawned by the Lua UI. |
| `connect HOST[:PORT]` | `client` | Remote ACP client (`--role`, `--account` for server-side account routing); default port 7878. |
| `main HOST[:PORT]` | `client` | Attach to the server-hosted Main Agent. |
| `design [BRIEF \| -p PROMPT]` | `client` | Run a `DesignLoop` design panel (`--panel`, `--panelist`, `--chair`, `--out`). |
| `advise` | `client` | One-shot advisor query (`--role`, `--backend`, `--model`, `--reasoning`, `--fallback`, `--read-only`). |
| `update` | `server` | Self-update (`status`, `source`, `binary`, `rollback`; human-only, refused inside subagents). |
| `version [--json]` | `server` | Print the build version. |
| `history` | `client` | List saved conversation sessions. |
| `fleet` | `client` | `login`, `profiles`, `logout`, `list`, `exec`, `tool`, `prompt`, `cancel`, `forward`, `ls`, `cp`, `pull`, `push`. |
| `serve` | `server` | Start the fleet/ACP bridge and optional admin listener, or manage server skills (`serve skills`). |
| `tls-keygen` | `server` | Generate a self-signed certificate and key. |
| `worker` | `worker` | Run the daemon, or `policy-keygen`, `policy-sign`, `access-log`, `install`, `uninstall`. |
| `admin-mcp` | `server` (hidden) | Internal MCP bridge for the Admin agent. |
| `mcp-serve` | always | Local stdio MCP server rooted at `--root`. |
| `mcp-proxy` | always | Proxy stdio MCP to a remote TCP MCP bridge. |
| `settings` | always | `show`, `compact-model`, `compact-reasoning`, `advisor-model`, `reset`. |
| `role` | always | Inspect or edit Main Agent `role_candidates.json` (`<role> list\|add\|remove\|move\|clear`, `migrate`). |
| `account` | `client` or `server` | Manage isolated provider accounts (`add`, `list`, `check`, `usage`, `enable`, `disable`, `tag`, `priority`, `remove`, `cli` — driven by `accounts::family`; `cli` scrubs `all_named_env_remove()` across all families; human-only, refused inside subagents). |
| `sessions` | always | Manage tracked `agy` sessions (`list`, `show`, `export`, `pin`, `prune`). |
| `docs` | always | Validate documentation freshness and links (`docs check [--root PATH] [--strict]`). |
| `tool` | always | Direct local `ls`, `read`, `edit`, `shell`, `subagent`, `search`. |

Global client flags cover role/backend selection (`--role`, `--backend` via catalog IDs `agy|gemini|claude|claude-adapter|opencode|codex|custom`,
`--account`, `--cmd`, `--model`, `--reasoning`), workspace and policy (`--cwd`, `--permission`, `--toolset`, `--tools`,
`--allow-agent-tools`, `--allow-outside-workspace`, `--net`, `--dangerously-skip-permissions`, `--no-mcp`), sessions (`--prompt/-p`,
`--repl`, `--resume/-r`, `--continue/-c`, `--no-history`), and output (`--output-filter`,
`--final-only`, `--quiet-tools`, `--show-thoughts`, `--rtk`, `--no-rtk`). `connect`,
`worker`, and `fleet` also accept `--tls`, `--tls-ca`, `--tls-server-name`, and
`--tls-insecure`. (`-h agent` prints the agent CLI guide from `src/agent_help.rs`.)

### Features

| Feature | Definition | Effect |
|---|---|---|
| `default` | `full` | Full build. |
| `full` | `server`, `worker`, `client`, `shell-pty` | Everything below. |
| `worker` | `dep:worker`, `worker/acp` | Embeds the full worker daemon with ACP. |
| `shell-pty` | `worker`, `worker/shell-pty` | Adds Unix interactive PTY shells. |
| `client` | `dep:client` | REPL, one-shot, Neovim UI/bridge, fleet CLI. |
| `server` | `dep:server` | Fleet/ACP bridge server. |
| `admin-web` | `server` | Temporary compatibility alias. `server` provides the bearer-only Admin API and `admin-mcp`. |

## 3. Crate Index

| Crate / type | Architecture doc | Role | Key responsibility |
|---|---|---|---|
| `harness-core` — lib | [crates/harness-core/ARCHITECTURE.md](crates/harness-core/ARCHITECTURE.md) | Shared foundation | Fleet wire types, NDJSON JSON-RPC (`rpc_result`, `rpc_error`, `BridgeToolCall`), rustls TLS (`TlsAcceptor`/`TlsConnector`), `httpc`, `ScopeSet` scope grants, `AgentInbox` bounded queued/steer message queues, `ToolGroup` toolsets (opt-in `Telegram`), Ed25519 identity, policy/leases/audit, KVKK, signed updates, PROXY protocol, `paths::resolve_app_dir`, `private_file` atomic storage, workspace tools and `WorkspaceGuard`, asciicast v2 (`.cast`) format; `tracing` facade only. |
| `harness-diag` — lib | [crates/harness-diag/ARCHITECTURE.md](crates/harness-diag/ARCHITECTURE.md) | Diagnostics | `tracing-subscriber` stack, redacting `LogLayer`, bounded `LogStore` (ring + broadcast), capture filter, panic hook, Unix `stdio_guard`. |
| `harness-wire` — lib | [crates/harness-wire/ARCHITECTURE.md](crates/harness-wire/ARCHITECTURE.md) | Public wire DTOs | `TokenView`/`Role`/`AdminLevel`/`TokenScope`/`TokenSource` (with `TokenSource::Unknown`), typed `MainEventFrame`/`MainEventBody` (28 kinds + `Unknown`), and `FleetAlert`; `serde` + `serde_json` only. |
| `repl-core` — lib | [crates/repl-core/ARCHITECTURE.md](crates/repl-core/ARCHITECTURE.md) | Frontend-independent REPL logic | Sans-IO `ReplCore`, `TranscriptReducer`, `SlashSpec` registry/completion, hash-bound `ApprovalQueue`; separate I/O helpers `SessionLock`, `PathConfiner`, `EventRecorder`. |
| `workflow-core` — lib | [crates/workflow-core/ARCHITECTURE.md](crates/workflow-core/ARCHITECTURE.md) | Workflow state machines | Sans-IO `Workflow` trait, `direct` and `design_loop` machines, registry; executors live in `server`, `client` and `harness-agent`. |
| `harness-agent` — lib | [crates/harness-agent/ARCHITECTURE.md](crates/harness-agent/ARCHITECTURE.md) | Agent runtime | ACP v1 client, shared backend catalog (`backends::{catalog, selection, preferences}` covering `agy`/`gemini`, `claude`, `opencode`, `codex`, and custom), `AcpSession` and process/session pools, MCP server/proxy/bridge, session inbox/steer injection, subagent pool, broker (`ChannelEscalator::with_receiver()`) and roles, `accounts/` registry, routing & isolation (`accounts::family` contract + `families/{claude,agy,chatgpt}`, `ConfigMountKind`, `quota_capacity_factor`, `all_named_env_remove()`, `in_band_quota_warnings` with `mark_session_quota_group_exhausted` + `with_excluded_accounts` failover), opt-in `bug_report` tool and `BugSink` (inherited by subagents), settings/history (`settings::schema::SETTINGS_DESCRIPTORS` is the single `settings.json` key table shared by CLI, Neovim, Telegram and Admin; `private_file` + `resolve_app_dir`), project primer, usage, `skills/`, escalation and scope requests, fleet controller client and profiles. |
| `worker` — lib + bin `worker` (bin requires `acp`) | [crates/worker/ARCHITECTURE.md](crates/worker/ARCHITECTURE.md) | Full fleet daemon | Outbound connect/authenticate, exec/files/health/inventory/introspection, optional ACP prompt tasks and PTY shells, local policy/lease/audit/KVKK, desktop consent, tunnels, signed self-update. `fleet/worker/` is split into submodules (connection, control, escalation, exec, files, fleet_task, managed, policy_gate, pty_shell, scope, scoped_tool, sessions, state, tunnel, the `tg_relay`/`knowledge_relay`/`bug_relay` relays, user_memory, tests); `subdir` confinement, `confined` tasks with per-project memory (`user_memory`), `ScopeSet`/`TaskLease` v2, pushed skills, auto-compact on resume. |
| `worker-lite` — bin only | [crates/worker-lite/ARCHITECTURE.md](crates/worker-lite/ARCHITECTURE.md) | Minimal fleet daemon | Reuses `worker` with ACP and PTY compiled out: exec, files, health, inventory, introspection, policy and updates for restricted machines; advertises `skills = false`, `scope = false`. |
| `server` — lib + bin `server` | [crates/server/ARCHITECTURE.md](crates/server/ARCHITECTURE.md) | Fleet hub and admin server | One listener multiplexing worker/controller/legacy-ACP handshakes; `FleetState`; tokens, registry, audit, inventory, tasks, tunnels, scheduler, webhooks, and a bearer-only Admin HTTP/SSE API (`project_fleet_alert` → `FleetAlert`) with RBAC and group scope. `ops/` (`catalog`, `registry`, `policy`) owns static server MCP operations, surface admission, and `AutoModePolicy`. `fleet/server/` (admin, admin_remote, approvals, connection, ctl, ctl_ops, exec, origin, shell, tasks, tg_relay, transport, worker_target) and `admin/api/` (audit, handlers, helpers, `routes_*`, sse) are split into submodules; also `main_agent/` (workflow, schedule, tools, workspace, skills; `MainApprovalMode`; `MainEventFrame`/`MainEventBody`), `projects.rs`, `provision.rs`, `bugs/` (agent reports are stored at once, then classified or deduplicated by a tool-less `judge`), `db/` (`accounts_mirror` via `AccountBackend::{as_db_str, from_db_str}`), `knowledge/`, `update/` (`private_file`), `remote.rs` (in-band quota warnings via family spec), and `telegram/` (`/mode`, `/role`, `/accounts` via `backends::selection` + per-family `remote_login_hosts`, `/settings` from the schema, `media_reader`, commands, `poller::next_delay`, `user_workspace` confined personal projects, `/user_token` + `/activate`, album batching); Admin `PATCH /api/main/config` also validates through the schema. |
| `client` — lib + bin `client` | [crates/client/ARCHITECTURE.md](crates/client/ARCHITECTURE.md) | Operator frontend | Standalone terminal REPL and one-shot prompt, Neovim Native Buffer UI v2 with multi-tab `nvim-bridge`, `main_client` typed `MainEventBody` decoding (frame `kind` first, including `provision_card`), `escalation` via `ChannelEscalator::with_receiver()`, session switching/compaction, approvals, client-side file transfer, fleet presentation. |

The root package itself is a facade and unified CLI; its modules are described in section 2.

### Client frontends

- **Terminal REPL** (`crates/client/src/repl.rs` plus `repl/{args,commands,display,input,line_editor,local_cmds,model_cmd,suggestions,turn,tests}.rs`) remains standalone, with its own command
  handling. It does **not** use `repl-core` yet; `suggestions` and `model_cmd` populate pickers from `backends::picker_backends()`.
- **`nvim-bridge`** (`crates/client/src/nvim_bridge.rs` plus `nvim_bridge/{actor,admin,helpers,media,orchestrator,runtime,settings,slash,state,tab_methods,tab_session,tab_view,tests}.rs`) drives `repl-core`, one `ReplCore` per
  tab (at most 16). `settings.rs` serves `settings/get`/`settings/update` from the shared `harness_agent::settings` schema (`SETTINGS_DESCRIPTORS`, `neovim_ui_schema`; enum options from `backends::selection::{settings_ids, settings_levels}`), and `state.rs`/`tab_view.rs` emit live `catalog/update` notifications from `backends::primary_backends()`. A legacy single-session `ui/action` protocol also remains in the bridge.
- **Neovim UI** embeds 50 Lua files with `include_str!`, including the vendored `nvzone/volt`
  runtime. It has a Mini-Elm chrome store (`store.lua`), a grouped model/reasoning picker, a
  Rofi-style command palette, a keep-alive floating terminal, a Volt dashboard and a saved-session
  picker.
- **Diagnostics:** `ui --debug-cinema` records the UI as a `.cast` (it includes keystrokes and is
  not redacted). Structured JSONL logs are `nvim-ui.jsonl` (Lua) and `bridge-diag.jsonl`
  (redacted `WARN`/`ERROR`).

The client also contains `admin_http.rs`, `main_client.rs`, `design.rs` and `escalation.rs`.

Known gaps are listed in [crates/client/ARCHITECTURE.md](crates/client/ARCHITECTURE.md) and
[TODO.md](TODO.md).

## 4. End-to-End System Topology

### A. Local: Neovim, REPL, one-shot

```text
mini_harness [ui | REPL | -p ...]
   |-- ui: nvim --clean (embedded Lua) <--NDJSON--> nvim-bridge -----+
   |                                              (uses repl-core)   |
   '-- REPL / one-shot ----------------------------------------------+
                                                                     v
                                                               AcpSession
                                                                    | JSON-RPC
                                                                    v
                                                          ACP backend process
                                           (agy/gemini, claude, opencode, codex, custom)
                                                                    |
                                        loopback MCP bridge <-------'
                                        mini_harness mcp-proxy
                                                |
                                                v
                                  harness tools: ls/read/edit/shell/
                                  search/subagent/fleet + inbox (policy-gated)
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

### C. Fleet: hub, workers, admin API

```text
       fleet controllers                              operators / Neovim / scripts
  mini_harness fleet ... (ctl_hello)             Admin API :7879 (bearer, HTTP/S + SSE)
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
serves bearer-authenticated REST endpoints with RBAC and group scope. Its clients include Neovim
and operator scripts. The four SSE routes are `GET /api/events`, `GET /api/agent/stream`,
`GET /api/workers/:id/stream`, and `GET /api/exec/:id/stream`. `GET /` returns JSON 404.
Native `fleet forward` opens raw TCP tunnels to worker loopback ports under the worker’s allowlist
and consent policy. Admin HTTP can list and close those tunnels. The [Admin API reference](crates/server/src/admin/API.md)
documents the retained routes, including archive reads and provisioning claims.
The Vue Web UI was retired on 2026-12-14 and its source is on branch `web`. The retirement removed cookie sessions and CSRF, OIDC, HTTP TOTP and reauthentication, browser shell and desktop WebSockets, server-side browser recording writers, the Main Agent SSE route, and browser batch claims. Main Agent live events use controller RPC.

## 5. Cross-Cutting Security & Isolation Boundaries

| Boundary | Mechanism |
|---|---|
| **Worker-lite isolation** | `worker` is built with `default-features = false`: no `harness-agent`, `harness-diag`, `repl-core` or `tracing-subscriber` (only the `tracing` facade via `harness-core`), no ACP prompt/session surface, no PTY code. Capabilities advertise `prompt = false`, `sessions = false`, `shell_pty = false`; `fleet/run_task`, `sessions/list`, and `sessions/history` return "not supported by worker-lite". It advertises only core tools (`ls`, `read`, `edit`, `shell`, `search`). The restricted install profile pins `auto-read`. Verify with a package-scoped build: a workspace-wide build can unify features and enable `worker/acp` through the root `full` feature. |
| **TLS transport** | rustls + ring, TLS 1.2/1.3, 10-second handshake timeout. Optional plain TCP; custom CA, SNI override, and an explicit `--tls-insecure` skip-verify mode (dangerous, opt-in). PROXY v1/v2 is parsed only for trusted CIDRs and fails closed on malformed or spoofed headers. |
| **Worker identity** | Ed25519 challenge-response over a domain-separated transcript binding worker ID, challenge, nonce, and (for rotation) the new key. Credentials are versioned, 0600, atomically saved; server modes are `activate`, `ed25519`, `rotate`, and `legacy`. Worker IDs are validated. Server tokens have disjoint `worker`/`client`/`ctl`/`admin` roles and constant-time checks. |
| **Workspace & shell** | `WorkspaceGuard` canonicalizes the root and rejects traversal and symlink escapes. `edit` protects `.git/config` and `.git/hooks`. The sandboxed shell uses `bwrap` with read-only system/CA/resolver mounts (the systemd-resolved stub is replaced by the upstream `resolv.conf`), a read-write workspace, protected Git files (symlinked protected paths are not mounted; a linked worktree's Git directories are bound only if the main repository registered it), a tmpfs `/tmp`, `--unshare-pid`, `--die-with-parent`, and `--unshare-net` when supported. Without `bwrap`, shell falls back to env-only mode; confined interactive shells fail closed. |
| **Confined tasks** | A project marked `confined` (one-way; every personal Telegram workspace is one) runs only on workers advertising `WorkerCaps.confined` and `bwrap`: no scope grants, outside access, host git, Podman, knowledge base or subagents; only the core workspace tools (plus attached opt-ins such as `bug_report`) and no host terminals. Its sandbox binds no source below the root other than the root and starts from a cleared environment. |
| **Policy & leases** | Worker policy parsing is fail-closed; `deny` wins over read/write/free-file rules; named actions execute without a shell, validate every argv element, and clear the environment. Signed `PolicyEnvelope` updates verify key, signature, worker binding, strictly increasing serial, skew, and expiry. Leases are in-memory, Ed25519-signed, deadline-bound to monotonic time, use-capped, and audited in a hash-chained JSONL log. Server-side leases use `lease-key.pk8`. |
| **Privacy & desktop consent** | KVKK policy and an employee-viewable, hash-chained access log live on the worker. Desktop ports 5900/3389 require local consent via unattended opt-in, a hook command, or an interactive prompt; consent is never decided by the server. |
| **Server/admin** | Token roles, RBAC levels (`viewer < operator < admin`), group-scope tags, Host/Origin checks on bearer requests, bearer failure budgets and authenticated request budgets, and `dev`/`lan`/`internet` profiles. Telegram users below Admin not named in `serve.toml` reach only their own confined project, never the Main Agent. Agent bug reports never reach GitHub or auto-fix on their own. Telegram retains private Admin DM step-up for sensitive bot actions (including `/accounts`, `/role`, `/update`, `/yolo`, `/mode main full-auto`). An Admin bearer (`PUT /api/main/mode` with `"confirm": "full-auto"`) or Telegram Admin step-up enables Main Agent `full-auto`, which also auto-approves newly created `provision(action="request")` requests under the enabling Admin principal (leaving prior `PendingHuman` requests pending), `update_request`, and Main-origin worker/scope approvals; human-prompted Admin turns cap approvals at `prompting_level()`, and `full-auto` resets to `ask` on restart (a chosen `auto-all` persists). Device ownership persists in `device_owners.json` and is managed by `admin/device_owners.rs`. Webhooks enforce HTTPS and public-IP checks (SSRF guard); audit records are redacted and rotated. Main Agent queues are bounded/persisted (`inbox.json`), previews are secret-redacted, and Notify chats cannot enqueue. |
| **Client/UI & subagents** | Neovim runs `--clean` with `noexrc nomodeline`; the extracted runtime is 0700/0600 and refuses symlinks. The bridge accepts only bounded NDJSON JSON-RPC (1 MiB lines), approvals are one-shot, and file transfers are 32 MiB / 128 KiB chunks with SHA-256 and atomic rename. Tabs merge a bounded (32-item) prompt queue with the session inbox; `<CR>` queues and `<C-CR>`/`:MhSteer` steer. The subagent broker uses a 0700 directory, 0600 socket, and 128-bit token, with depth/task/token/concurrency budgets; message delivery is ancestor-only and subagent/worker data stays in `<data>`. |
| **REPL core & diagnostics** | `ReplCore::handle` performs no I/O and returns effects. In bridge tabs an approval must match the SHA-256 of what was shown; `SessionLock` is an advisory `flock`; `PathConfiner` classifies paths and leaves the deny decision to its caller. `harness-diag` redacts records before they enter the ring or broadcast; redaction is pattern-based, not a guarantee. |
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
cargo test -p harness-diag
cargo test -p repl-core
cargo test -p harness-agent
cargo test -p workflow-core
cargo test -p worker
cargo test -p server
cargo test -p client

# Headless Neovim Lua suite (not run by cargo test).
nvim --headless -u NONE -l crates/client/nvim/tests/run.lua

# Documentation freshness, size limits, and relative link/anchor checks.
mini_harness docs check --strict
```

`worker-lite` isolation checks (from `crates/worker-lite/ARCHITECTURE.md`):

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
| `tests/e2e_tunnels.rs` | `server`, `worker`, `client` |
| `tests/e2e_orchestrator.rs` | `server`, `worker`, `client` |
| `tests/e2e_provision.rs` | `server` |
| `tests/token_auth_e2e.rs` | `server` |
| `tests/admin_agent.rs`, `tests/admin_http_e2e.rs` | `server` |

Additional integration tests include `tests/e2e_fleet_files.rs`, `tests/rmm_http_e2e.rs`, and `tests/s5_workspace_proxy.rs`.
With the default `full` feature set, `cargo test --workspace` enables all of them.

TLS / remote smoke test:

```bash
cargo run -- tls-keygen --out-dir ./certs --san 127.0.0.1
cargo run -- serve --listen 127.0.0.1:7878 --tls-cert ./certs/server.crt --tls-key ./certs/server.key
cargo run -- connect 127.0.0.1:7878 --tls-ca ./certs/server.crt
```

