<!-- synced_at: 28fec41 -->
# harness-agent — Architecture

**Crate:** `crates/harness-agent` (`harness-agent` 0.1.0, edition 2024, `publish = false`). Library only, no binary. Public API: [`API.md`](API.md).

## 1. Purpose

The agent-facing runtime of mini_harness. It owns ACP integration and the harness tool surface: backend presets; ACP session lifecycle and routing; the MCP tool plane; subagents, roles, advisors, pools and the nested-task broker; escalations; skills; one-shot fallback; fleet controller; settings, history, primer and usage; accounts, routing and isolation.

Consumed by the root CLI, `client`, `server` and `worker`, which re-export its modules; `worker` calls `shutdown_session_pool`.

## 2. Boundaries

Does **not** implement filesystem tools, shell sandboxing, RPC framing or TLS; those are in `harness-core` (`pub use harness_core::{permission, rpc, tls}`, `pub use harness_core::tools::*`).

- **Core tools/bwrap:** tools, `WorkspaceGuard` and bwrap policy are core; only `allow_outside_workspace` is carried through config, guards and grants.
- **rtk:** `rtk_condense` is persisted here but invoked by client/core.
- **RPC/TLS:** `RpcClient`, `IncomingNotification`, `TlsClientOptions` come from core.
- **Fleet:** `fleet/mod.rs` re-exports `harness_core::fleet::*`; `ctl.rs` is the controller client.
- **Workflow:** `tools/design.rs` uses `workflow_core::design_loop`.

## 3. Module map

| Layer | Modules |
|---|---|
| Config/registries | `config`, `backends`, `settings` (+ `account_isolation`, `role_candidates`), `capabilities` |
| ACP/MCP | `acp::{mod, process, callbacks, types}`, `mcp` (+ per-session bridge) |
| Tool plane | `tools::{mod, roles, role_catalog, subagent, subagent_pool, subagent_broker, inbox, scope, design, fleet, browser, container, knowledge, tg_reply, web}` |
| Accounts/agents | `accounts::{mod, router, weight, usage, launch, isolation}`, `agy_store`, `skills`, `oneshot`, `primer` |
| Fleet/telemetry | `fleet::{ctl, profiles}`, `usage`, `history` |

## 4. Core flows

### 4.1 ACP client & process
`AcpSession` owns an `RpcClient`, session identity, shared permission/model state, event sender, turn buffer, optional history recorder, a private `AcpProcess` / pooled `Lease` / `Parked` claim, plus primer/plan/replay/advisor/usage and an account lease. `connect_local*` spawns privately; `connect_pooled` takes a warm slot; `connect_remote*` runs over TLS/plain TCP. `AcpProcess` owns child/RPC/init result/`SessionRouter`; `open_lock` serializes `session/new|load|fork`. `prompt` assembles the strict-tools directive, primer, remote notice, plan directives, JSONL replay and user text. Native `session/load` is preferred, else a new session + bounded replay.

### 4.2 Pooling & cache
`PoolKey` = backend, model, reasoning, canonical cwd, permission, account, `cfg_hash` (program/args/sorted env/allow flags). Acquire picks the fullest live process with a free slot under a per-key lock; caps 5 (claude/opencode/agy) or 1 custom, max 8 warm, recycle after 32 sessions, idle TTL 300 s. Lease/park/unpark/discard manage slots; a stale process is retried once. The session pool keeps 4 idle sessions (300 s).

Cache work: deterministic primer (8 KiB/file, 32 KiB total, regenerated on source-hash change); primer-forked base session when `session/fork` exists (failure falls back to static prefix); `StaggerGate` makes same-key subagents wait for the leader's first chunk (20 s); usage tracks cache hit %, forks/fallbacks.

### 4.3 MCP & tools
Three pieces: a stdio `mcp` server over NDJSON with an optional allowlist; a stdio proxy forwarding `tools/call` as `harness/tool_call`; a per-session loopback bridge launching `mcp-proxy --connect`. `CallbackHandler::handle_harness_tool_call` validates `HARNESS_TOOL_NAMES`, applies plan/permission checks, calls `execute_tool_full`, records history and emits `HarnessToolExecuted`. Opt-in `EXTRA_TOOL_NAMES` are served on request; ACP `fs/*`/`terminal/*` are blocked in strict mode. Opt-in `inbox` (`peek|read`, via `tools::inbox::with_inbox`) joins extra tools; `Steer` messages append as `<queued_messages>` to non-`inbox` tool results; `prompt_with_blocks` auto-drains unread messages into up to 8 turns; interrupt cancels and follows up in the same session.

### 4.4 Subagent broker
One tree shares one pool and budget (`max_depth` 2, `max_tasks`/`max_tokens` 0=unlimited, `max_concurrent` 8). `admit` checks budgets, creates a node and waits for a permit; a parent waiting on a child releases its permit and re-acquires after the last child ends. `Ticket::finish` rolls usage up; dropping without finishing cancels the subtree. Root exposes a Unix socket (or per-UID temp) with 0700 dir, 0600 socket and a 128-bit constant-time token; forwarded roots must be canonical and covered, outside only if allowed. `BrokerClient` forwards `broker/run`; `Unreachable` falls back locally, `Failed` is not retried. `broker/message` delivers `queue|steer|interrupt` to a running task's inbox (ancestor callers only).

### 4.5 Fleet controller
`fleet::ctl` resolves server/token/TLS from flags/env/profiles, runs `RpcClient` list/exec/tool/prompt/cancel/ls/cp/pull/push/forward. RPC errors map to exit codes; output is block/prefix/JSON. `tools::fleet` exposes the subset as the `fleet` MCP tool; profiles persist atomically with 0600.

### 4.6 Accounts & routing
`AccountStore` keeps `registry.json`, `state.json` (cooldowns, affinities, bindings), `usage.json` and `quota.json` under `<data>/accounts`. **Mutations are human-only.** Strategies: `failover`, `least_loaded`, `round_robin`, `highest_quota`, `cache_robin` (default, sticky per `"{family}:{model_class}:{fnv1a64(cwd)}"`). Weighted uses rendezvous hashing (`w = priority_factor × quota_factor × urgency_boost`); reserves (`priority ≥ reserve_priority`) run only if nothing else is healthy. Role candidates resolve `main_agent/role_candidates.json` → `settings.role_candidates` → defaults, ranked by `CandidateTier` and weight. In-band agy quota warnings return `InBandQuotaError`, set a cooldown and make `-p` exit 75.

**Isolation:** `settings/account_isolation.rs` builds a bwrap prefix from `AccountIsolationMode` (`dotfiles` default / `strict`) and `ConfigTarget`; wrapped rows fail closed without bwrap/paths. `dotfiles` has no root `--tmpfs`, so same-user native tools can read other profiles; `strict` masks the account root and host `~/.claude`/`~/.codex`. Codex local launches are also wrapped by `backends::codex::confine_codex` (details: `src/accounts/ARCH.md`).

## 5. Invariants

- **Secrets:** tokens/credentials/OAuth keys/`serve.toml` never reach stdout/logs/audit/history/Telegram/SSE; output passes `redact_secrets`.
- **Human-only account mutations:** agent code never mutates accounts; `WorkspaceGuard` hard-denies `<data>/accounts`.
- **Prompt injection:** repo/media/skill content is untrusted data (`</data` escaped); checkpoint reset needs `role == "system"`; skill trust derives from location only.
- **Broker/remote:** 0700 dir, 0600 socket, constant-time token; covered roots; budgets bound depth/tasks/tokens/concurrency; dropping a ticket cancels subtree.
- **Pools never mix policies:** `PoolKey.cfg_hash` includes tool policy and outside-workspace flag.
- **Persistence:** JSON + atomic writes; config path order env → XDG → `~/.config/mini_harness` → `./.mini_harness`; primer refuses symlinks.

## 6. Decisions & gotchas

Decisions: reuse the core tool plane (one sandbox policy; `worker-lite` never links this crate); two-level pools by launch identity; broker parent-permit release; weighted rendezvous over round-robin; strict-tools default; fallback over failure.

Gotchas: `MainAgentHub::turn` (server) is non-reentrant; `mod` in `worker`'s `fleet/worker.rs` must follow `macro_rules! wlog`; tokio `fs` is disabled; keep `subagent_broker::token_matches` XOR fold and `is_loopback` cfg branches; host-reading helpers early-return under `cfg!(test)`.

## 7. Testing

`cargo test -p harness-agent`. Pool/broker suites cover reuse, caps, park/unpark, forks, budgets, socket security, cancellation; `subagent`, `callbacks`, `mcp`, skills, settings and history have tests.