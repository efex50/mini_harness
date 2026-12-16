<!-- synced_at: 3b853f5 -->
# harness-agent — Architecture

**Crate:** `crates/harness-agent` (`0.1.0`, edition 2024, library only). Public API: [`API.md`](API.md).

## 1. Purpose

The agent-facing runtime: ACP integration, backend catalog (`backends::{catalog, selection, preferences}`), MCP tool plane, subagents/roles/advisors/pools/broker, escalations, skills, oneshot, fleet ctl, settings, history, primer, usage, accounts and isolation.

Consumed by the root CLI, `client`, `server` and `worker`, which re-export its modules; `worker` calls `shutdown_session_pool`.

## 2. Boundaries

Does **not** implement filesystem tools, shell sandboxing, RPC framing or TLS; they live in `harness-core` (`pub use harness_core::{permission, rpc, tls}`, `pub use harness_core::tools::*`).

- **Core tools/bwrap:** tools, `WorkspaceGuard` and bwrap policy are core; only `allow_outside_workspace` is carried through config, guards and grants.
- **rtk:** `rtk_condense` is persisted here; client/core invoke it.
- **RPC/TLS:** `RpcClient`, `IncomingNotification`, `TlsClientOptions` come from core.
- **Fleet:** `fleet/mod.rs` re-exports `harness_core::fleet::*`; `ctl.rs` is the controller client.
- **Workflow:** `tools/design.rs` uses `workflow_core::design_loop`.

## 3. Module map

| Layer | Modules |
|---|---|
| Config/registries | `config`, `backends::{catalog, selection, preferences, claude, codex, gemini, opencode}`, `settings` (+ `account_isolation`, `role_candidates`, `schema`), `capabilities` |
| ACP/MCP | `acp::{mod, process, callbacks, types}`, `mcp` (+ per-session bridge) |
| Tool plane | `tools::{mod, descriptor, roles, role_catalog, schemas, subagent, subagent_pool, subagent_broker, inbox, scope, design, fleet, browser, container, knowledge, tg_reply, web}` |
| Accounts/agents | `accounts::{mod, router, weight, usage, launch, isolation}`, `agy_store`, `skills`, `oneshot`, `primer` |
| Fleet/telemetry | `fleet::{ctl, profiles}`, `usage`, `history` |

## 4. Core flows

### 4.1 ACP client & process
`AcpSession` owns an `RpcClient`, session id, permission/model state, event sender, turn buffer, history recorder, `AcpProcess`/pooled `Lease`/`Parked` claim, primer/plan/replay/advisor/usage and account lease. `connect_local*`/`connect_pooled`/`connect_remote*` spawn privately, reuse warm slots, or connect over TLS/TCP. `AcpProcess` owns child/RPC/init/`SessionRouter`; `open_lock` serializes `session/new|load|fork`. `prompt` prepends strict-tools, primer, remote notice, plan directives and replay; prefers native `session/load`.

### 4.2 Pooling & cache
`PoolKey` = backend, model, reasoning, canonical cwd, permission, account, `cfg_hash` (program/args/sorted env/allow flags). Acquire picks the fullest live process with a free slot under a per-key lock; caps 5 (claude/opencode/agy) or 1 custom, max 8 warm, recycle after 32 sessions, idle TTL 300 s. A stale process is retried once. The session pool keeps 4 idle sessions (300 s).

Cache work: deterministic primer (8 KiB/file, 32 KiB total, regenerated on source change); primer-forked base session when `session/fork` exists (else static prefix); `StaggerGate` makes same-key subagents wait for the leader's first chunk (20 s); usage tracks cache hit %.

### 4.3 MCP & tools
Stdio `mcp` server (NDJSON), stdio proxy (`tools/call` → `harness/tool_call`), and per-session loopback bridge (`mcp-proxy --connect`). `tools::descriptor` (`agent_tools!`) defines `AgentToolDescriptor` for defaults (`subagent`, `fleet`) and opt-in `EXTRA_TOOL_NAMES`, alongside core's `WorkspaceToolDescriptor`; `strict_tools_directive_with_extras` renders active MCP tools (plus `EXTERNAL_CLI_AGENT_POLICY` with `shell`). `CallbackHandler::handle_harness_tool_call` validates `HARNESS_TOOL_NAMES`/extras, checks plan/permission, runs `execute_tool_full`, records history and emits `HarnessToolExecuted`; ACP `fs/*`/`terminal/*` are blocked in strict mode. Opt-in `inbox` (`peek|read`) joins extras; `Steer` appends `<queued_messages>` to tool results; `prompt_with_blocks` drains up to 8 turns; interrupt cancels and continues.

### 4.4 Subagent broker
One tree shares one pool and budget (`max_depth` 2, `max_tasks`/`max_tokens` 0=unlimited, `max_concurrent` 8). `admit` checks budgets, creates a node and waits for a permit; a parent waiting on a child releases its permit and re-acquires after the last child ends. `Ticket::finish` rolls usage up; dropping without finishing cancels the subtree. Root exposes a Unix socket (0700 dir, 0600 socket, 128-bit constant-time token); forwarded roots must be canonical and covered. `BrokerClient` forwards `broker/run`; `Unreachable` falls back locally, `Failed` is not retried. `broker/message` delivers `queue|steer|interrupt` to a running task's inbox (ancestor callers only).

### 4.5 Fleet controller
`fleet::ctl` resolves server/token/TLS from flags/env/profiles, runs `RpcClient` list/exec/tool/prompt/cancel/ls/cp/pull/push/forward. RPC errors map to exit codes. `tools::fleet` exposes the subset as the `fleet` MCP tool; profiles persist atomically with 0600.

### 4.6 Accounts & routing
`AccountStore` keeps `registry.json`, `state.json` (cooldowns, affinities, bindings), `usage.json` and `quota.json` under `<data>/accounts`. **Mutations are human-only.** Strategies: `failover`, `least_loaded`, `round_robin`, `highest_quota`, `cache_robin` (default, sticky per `"{family}:{model_class}:{fnv1a64(cwd)}"`). Weighted uses rendezvous hashing (`w = priority_factor × quota_factor × urgency_boost`); reserves (`priority ≥ reserve_priority`) run only if nothing else is healthy. Role candidates resolve `main_agent/role_candidates.json` → `settings.role_candidates` → defaults, ranked by `CandidateTier` and weight. In-band agy quota warnings return `InBandQuotaError`, set a cooldown and make `-p` exit 75.

**Isolation:** `settings/account_isolation.rs` builds a bwrap prefix from `AccountIsolationMode` (`dotfiles` default / `strict`) and `ConfigTarget`; wrapped rows fail closed without bwrap/paths. `dotfiles` has no root `--tmpfs`, so same-user native tools can read other profiles; `strict` masks the account root and host `~/.claude`/`~/.codex`. Codex local launches are also wrapped by `backends::codex::confine_codex` (details: `src/accounts/ARCH.md`).

### 4.7 Settings schema
`settings::schema::SETTINGS_DESCRIPTORS` is the single table of `settings.json` keys (kind, default, `SettingSurface` allowlist, `human_only`, `applies`). Neovim `settings/get`, Telegram `/settings`, Admin `PATCH /api/main/config` and CLI derive fields, validation and redacted display from it; edits use `patch_json_setting_in_file` (atomic, unknown keys kept). Enum options come from `backends::selection`.

## 5. Invariants

- **Secrets:** tokens/credentials/OAuth keys/`serve.toml` never reach stdout/logs/audit/history/Telegram/SSE; output passes `redact_secrets`.
- **Human-only account mutations:** agent code never mutates accounts; `WorkspaceGuard` hard-denies `<data>/accounts`.
- **Prompt injection:** repo/media/skill content is untrusted data (`</data` escaped); checkpoint reset needs `role == "system"`; skill trust derives from location only.
- **Broker/remote:** 0700 dir, 0600 socket, constant-time token; covered roots; budgets bound depth/tasks/tokens/concurrency; dropping a ticket cancels subtree.
- **Pools never mix policies:** `PoolKey.cfg_hash` includes tool policy and outside-workspace flag.
- **Persistence:** JSON + atomic writes; config path order env → XDG → `~/.config/mini_harness` → `./.mini_harness`; primer refuses symlinks.

## 6. Decisions & gotchas

Decisions: reuse core's tool plane (`worker-lite` never links this crate); two-level pools; broker parent-permit release; weighted rendezvous routing; strict-tools default.

Gotchas: `MainAgentHub::turn` (server) is non-reentrant; `worker` `fleet/worker.rs` `mod`s follow `macro_rules! wlog`; tokio `fs` is disabled; keep `subagent_broker::token_matches` XOR fold and `is_loopback` cfg branches; host-reading helpers early-return under `cfg!(test)`.

## 7. Testing

`cargo test -p harness-agent` (pool/broker, `subagent`, `callbacks`, `mcp`, skills, settings schema, history suites).