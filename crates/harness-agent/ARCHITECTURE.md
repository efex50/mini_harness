<!-- synced_at: 9b87114 -->
# harness-agent — Architecture

**Crate:** `crates/harness-agent` (`0.1.0`, edition 2024, library). Public API: [`API.md`](API.md).

## 1. Purpose

The agent runtime: ACP integration, backend catalog (`backends::{catalog, selection, preferences}`), MCP tool plane, subagents/roles/advisors/pools/broker, escalations, skills, oneshot, fleet ctl, settings, history, primer, usage, accounts and isolation. Consumed by root CLI, `client`, `server` and `worker`.

## 2. Boundaries

Does **not** implement filesystem tools, shell sandboxing, RPC framing or TLS; they live in `harness-core` (`pub use harness_core::{permission, rpc, tls}`, `pub use harness_core::tools::*`).

- **Core tools/bwrap:** tools, `WorkspaceGuard` and bwrap policy are core; only `allow_outside_workspace` is carried through config, guards and grants.
- **rtk:** `rtk_condense` is persisted here; client/core invoke it.
- **RPC/TLS/files:** `RpcClient`, `IncomingNotification`, `rpc_result`/`rpc_error`, `BridgeToolCall` (`harness/tool_call`), `TlsClientOptions`/`TlsAcceptor`/`TlsConnector`, `paths::resolve_app_dir`, and `private_file` (`create_private_dir_all`, `write_private_atomic`) come from core.
- **Fleet:** `fleet/mod.rs` re-exports `harness_core::fleet::*`; `ctl.rs` is the controller client.
- **Workflow:** `tools/design.rs` uses `workflow_core::design_loop`.

## 3. Module map

| Layer | Modules |
|---|---|
| Config/registries | `config`, `backends::{catalog, selection, preferences, claude, codex, gemini, opencode}`, `settings` (+ `account_isolation`, `role_candidates`, `schema`), `capabilities` |
| ACP/MCP | `acp::{mod, process, callbacks, types}`, `mcp` (+ per-session bridge) |
| Tool plane | `tools::{mod, descriptor, roles, role_catalog, schemas, subagent, subagent_pool, subagent_broker, inbox, scope, design, fleet, browser, container, knowledge, bug_report, tg_reply, web}` |
| Accounts/agents | `accounts::{mod, family, families, router, weight, usage, launch, isolation, chatgpt}`, `agy_store`, `skills`, `oneshot`, `primer` |
| Fleet/telemetry | `fleet::{ctl, profiles}`, `usage`, `history` |

## 4. Core flows

### 4.1 ACP client & process
`AcpSession` owns an `RpcClient`, session id, permission/model state, event sender, turn buffer, history recorder, `AcpProcess`/`Lease`/`Parked`, primer/plan/replay/advisor/usage and account lease. `connect_local*`/`connect_pooled`/`connect_remote*` spawn, reuse warm slots, or dial TLS/TCP (confined: no `scope_request`). `AcpProcess` owns child/RPC/init/`SessionRouter`; `open_lock` serializes `session/new|load|fork`. Strict mode denies `opencode`'s tools ([gotcha](../../docs/agents/backend-tuzaklari.md)). `prompt` prepends strict-tools, primer, remote notice, plan directives and replay; prefers `session/load`.

### 4.2 Pooling & cache
`PoolKey` = backend, model, reasoning, canonical cwd, permission, account, `cfg_hash`. Acquire picks the fullest live process with a free slot; caps 5 (`claude`/`opencode`/`agy`) or 1 (`custom`), max 8 warm, recycle after 32 sessions, idle TTL 300 s. Session pool keeps 4 idle (300 s). Cache: deterministic primer (8 KiB/file, 32 KiB total); primer-forked base with `session/fork`; `StaggerGate` waits 20 s for leader's first chunk; usage tracks cache hits.

### 4.3 MCP & tools
Stdio `mcp` server (NDJSON), stdio proxy (`tools/call` → `harness/tool_call`) and loopback bridge (`mcp-proxy --connect`). `tools::descriptor` (`agent_tools!`) defines defaults (`subagent`, `fleet`) and opt-in `EXTRA_TOOL_NAMES`; `strict_tools_directive_with_extras` renders active tools (`+ EXTERNAL_CLI_AGENT_POLICY` with `shell`). `CallbackHandler::handle_harness_tool_call` validates `HARNESS_TOOL_NAMES`/extras, checks plan/permission, runs `execute_tool_full`, records history and emits `HarnessToolExecuted`; strict mode blocks ACP `fs/*`/`terminal/*`. `telegram_reply`/`knowledge`/`bug_report` need an attached sink; only `bug_report`'s reaches subagents (not advisor, fork-base, oneshot). Opt-in `inbox` (`peek|read`) joins extras; `Steer` appends `<queued_messages>`; `prompt_with_blocks` drains up to 8 turns; interrupt cancels, then continues. `fleet/steer` needs `enable_inbox_interrupt`.

### 4.4 Subagent broker
Tree-wide pool/budget (`max_depth` 2, `max_tasks`/`max_tokens` 0=unlimited, `max_concurrent` 8). `admit` acquires permits; parents release theirs while waiting on children. `Ticket::finish` rolls usage up; drop cancels subtree. Root serves a Unix socket (`0700` dir, `0600` socket, 128-bit constant-time token) with covered canonical roots. `BrokerClient` forwards `broker/run` (`Unreachable` falls back locally) and `broker/message` (`queue|steer|interrupt`, ancestors only). `ChannelEscalator::with_receiver()` yields `(EscalationRequest, EscalationReply)`.

### 4.5 Fleet controller
`fleet::ctl` resolves target/TLS from flags/env/profiles and runs `RpcClient` commands (`list/exec/tool/prompt/cancel/ls/cp/pull/push/forward`); RPC errors map to exit codes. `tools::fleet` exposes the `fleet` MCP tool; profiles save atomically (`0600`).

### 4.6 Accounts & routing
`AccountStore` stores `registry.json`, `state.json`, `usage.json` and `quota.json` under `<data>/accounts` (**human-only mutations**). `accounts::family` (`register_account_families!`, `AccountFamily`/`AccountFamilySpec`, `families/{claude,agy,chatgpt}`) owns specs, status/quota dispatch, `quota_capacity_factor` (`agy/claude/gpt` `0.25` vs `1.0`), `all_named_env_remove()`, and `in_band_quota_warnings` (`InBandQuotaError`, `mark_session_quota_group_exhausted` + `with_excluded_accounts` failover, exit 75 in `-p`). Under `cfg!(test)`, `AgyFamily::fetch_quota` (`Skipped(Test)`) and `refresh_idle_accounts` (`0`) avoid host spawns (`ClaudeFamily` checks `NoCredentials` first); AGY fetch errors redact `AccountUsage.native`. Strategies: `failover`, `least_loaded`, `round_robin`, `highest_quota`, `cache_robin` (default, sticky per `"{family}:{model_class}:{fnv1a64(cwd)}"`, weighted rendezvous `priority × quota × urgency`, reserves last). Role candidates: `role_candidates.json` → `settings` → defaults.

**Isolation:** `settings/account_isolation.rs` builds a bwrap prefix from `AccountIsolationMode` (`dotfiles` default / `strict`) and `Option<ConfigMountKind>` (from `accounts::family`; fail-closed without bwrap/paths; `strict` masks account root and `~/.claude`/`~/.codex`). `backends::codex::confine_codex` also wraps local Codex (`src/accounts/ARCH.md`).

### 4.7 Settings schema
`settings::schema::SETTINGS_DESCRIPTORS` drives `settings.json` keys, validation and redacted display for Neovim, Telegram, Admin `PATCH /api/main/config` and CLI; `patch_json_setting_in_file` writes atomically via `private_file` (`RenameMode::KeepOpen`, unknown keys kept). Options come from `backends::selection`.

## 5. Invariants

- **Secrets:** tokens/credentials/OAuth keys/`serve.toml` never reach stdout/logs/audit/history/Telegram/SSE; output passes `redact_secrets`.
- **Human-only account mutations:** agent code never mutates accounts; `WorkspaceGuard` hard-denies `<data>/accounts`.
- **Prompt injection:** repo/media/skill content is untrusted data (`</data` escaped); checkpoint reset needs `role == "system"`; skill trust derives from location only.
- **Broker/remote:** 0700 dir, 0600 socket, constant-time token; covered roots; budgets bound depth/tasks/tokens/concurrency; dropping a ticket cancels subtree.
- **Pools never mix policies:** `PoolKey.cfg_hash` includes tool policy and outside-workspace flag.
- **Persistence:** JSON + atomic writes (`settings/schema` via `private_file`, `settings.rs` direct-write fallback); settings/REPL history paths resolve via `harness_core::paths::resolve_app_dir`; primer refuses symlinks.

## 6. Decisions & gotchas

Decisions: reuse core tools (`worker-lite` omits this crate); two-level pools; broker permit release; weighted rendezvous routing; strict tools.

Gotchas: `MainAgentHub::turn` is non-reentrant; `worker` `fleet/worker.rs` `mod`s follow `wlog!`; tokio `fs` is off; keep `subagent_broker::token_matches` XOR fold and `is_loopback` branches; host readers early-return under `cfg!(test)`.

## 7. Testing

`cargo test -p harness-agent`.