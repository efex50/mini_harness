# harness-agent Architecture

**Crate:** crates/harness-agent (package harness-agent 0.1.0, edition 2024, publish = false)
**Size:** 34 Rust files, about 26.4k lines including tests.
**Kind:** library crate, no binary target.

## 1. Purpose & Role in Workspace

harness-agent is the agent-facing runtime of mini_harness. It owns the pieces that talk to ACP agents and expose the harness tool surface:

- backend presets and launch-command resolution (agy/gemini, claude, claude-adapter, opencode, codex, custom);
- ACP session lifecycle, JSON-RPC dispatch, process reuse and multi-session routing;
- the MCP tool plane (local stdio server, stdio proxy, loopback bridge, tool schemas and dispatch);
- subagent delegation, background jobs, roles, advisor support, session/process pools and the nested-task broker;
- escalations (`scope_request` and broker-routed escalations) and their time-boxed scope grants;
- role-isolated skills (the `[Skills]` index and lazy `skill_read`);
- one-shot fresh-session runs with an ordered fallback chain, shared by `advise` and the design loop;
- the fleet controller client and saved fleet profiles;
- persistent settings, session history, project primer and process-wide usage telemetry.

It is consumed by the root mini_harness crate, the client, the server and the worker:

- root mini_harness re-exports its acp, backends, config, history, mcp, primer, settings, tools and usage modules;
- client re-exports the same modules and uses AcpSession, settings, history, primer and usage in the REPL;
- server uses usage and subagent_pool occupancy for admin stats, and its remote/fleet layers reuse acp, mcp and fleet;
- worker uses acp, config, history and tools, and calls shutdown_session_pool on exit.

The crate deliberately does not implement filesystem tools, shell sandboxing, RPC framing or TLS itself. Those live in harness-core and are re-exported or called through it.

## 2. Dependencies & Boundaries

### Workspace and external dependencies

| Dependency | Role |
|---|---|
| harness-core | Supplies permission, rpc, tls, fleet proto/types and all core tools (ls, read, edit, search, shell, ignore, WorkspaceGuard, ToolResult). |
| workflow-core | Sans-IO `DesignLoop` state machine and its payload types, used by `tools/design.rs`. |
| anyhow | Error propagation throughout. |
| clap | ValueEnum derive for BackendPreset. |
| ring | SHA-256 for primer hashing and fleet file digests; secure random for broker tokens. |
| serde, serde_json | Settings, history, ACP wire payloads, MCP JSON-RPC, fleet protocol. |
| tokio | Async process, I/O, channels, synchronization, timeouts, Unix sockets. |
| tracing | Logging facade only (no subscriber); the primer fork fallback warns under target mh::acp. |
| rustls, rustls-pemfile, tokio-rustls, webpki-roots | Declared TLS stack; TLS connection setup is reached through harness-core tls. |
| libc (unix) | UID ownership checks for broker runtime directory. |
| tempfile (dev) | Hermetic test directories. |

### Boundary: what this crate does and does not own

- **Core tools and sandbox:** harness-agent re-exports harness-core tools with pub use harness_core::tools::* and dispatches unknown tool names to execute_core_tool. The actual ls/read/edit/search/shell implementations, WorkspaceGuard and bwrap policy are harness-core code.
- **bwrap:** there is no bwrap invocation in harness-agent. When a command is confined, harness-core's shell tool builds a bwrap command (read-only system binds, read-write workspace, protected .git/hooks and .git/config, optional --unshare-net). harness-agent only carries allow_outside_workspace through HarnessConfig, WorkspaceGuard and the subagent/broker grant path.
- **rtk:** harness-agent defines the persisted setting rtk_condense in HarnessSettings, but does not invoke rtk. The client reads that setting and calls harness-core's shell set_rtk_enabled; harness-core wraps eligible simple shell commands with rtk.
- **RPC/TLS:** RpcClient, RpcServer helpers and TlsClientOptions come from harness-core. harness-agent builds the ACP and fleet handshakes on top of them.
- **Fleet protocol:** fleet/mod.rs re-exports harness_core::fleet::* (proto, health, hints, ticket types); ctl.rs is the controller-side client.

## 3. Module Map

| File | Responsibility |
|---|---|
| src/lib.rs | Public module list (accounts, acp, agy_store, backends, capabilities, config, fleet, history, mcp, oneshot, primer, settings, skills, tools, usage); re-exports permission, rpc and tls from harness-core. |
| src/oneshot.rs | One prompt, one fresh private ACP session, with an ordered fallback chain and no history or interactive approvals; used by `advise` and the design loop. |
| src/skills/ | Role-isolated skills: `discover.rs` (user, repo `.mini_harness/skills` gated by `skills_repo`, and hash-checked pushed skills), `parse.rs` (SKILL.md), `render.rs` (`[Skills]` index), `tool.rs` (`skill_read` with a per-session budget of 64 KiB). Skill text is reference only and never grants tools. |
| src/config.rs | BackendPreset, HarnessConfig, parse_backend_name, resolve_backend_command, shell-like split_command_line. |
| src/settings.rs | HarnessSettings persistence; role table and subagent settings commands; pool/ttl/timeout/cap getters; replay budgets; compact prompt helpers; repo skill trust (`skills_repo`: ask/on/off); settings and REPL-history path resolution and atomic writes. |
| src/usage.rs | Process-wide UsageTracker split into top-level sessions and subagents; cache read/write and cache-hit stats; task-tree rollups; fork/fallback counters; JSON and /stats report output. |
| src/primer.rs | Deterministic project primer: layout walk, selected source files, SHA-256 source hash, stable rendering, caching, symlink refusal, /primer command. |
| src/history.rs | JSONL session history (Meta/Turn/Tool/Subagent), subagent turn records, session summaries, prefix resolution, cwd matching, replay-context formatting. |
| src/mcp.rs | MCP 2024-11-05 stdio server and stdio proxy; initialize/ping/tools/list/tools/call; tool allowlist restriction; bridge forwarding via harness/tool_call. |
| src/acp/mod.rs | AcpSession: local/remote creation, pooled creation, session/new/load/fork, prompt assembly, model/reasoning/mode switching, resume replay, history and usage accounting, park/unpark/shutdown. |
| src/acp/process.rs | AcpProcess and SessionRouter: child process spawn, initialize, per-session routing, opening-route handling, stderr tail, fork capability, process lifetime. |
| src/acp/callbacks.rs | CallbackHandler: permission decisions, fs and terminal client methods, harness/tool_call execution, opt-in extra tools (scope_request, design_review, design_edit, skill_read), escalation binding, strict-mode blocking, event stream, history recording, local MCP loopback bridge. |
| src/acp/types.rs | ACP wire types and builders: models, modes, session updates, usage parsing/normalization, initialize/session params, strict session meta sanitization, fork/load capability detection. |
| src/acp/pool_tests.rs | Test-only scripted-Python ACP integration tests for process reuse, session caps, parking, primer forks and subagent pooling. |
| src/backends/mod.rs | BackendProvider trait, registry, backend lookup, live/catalog model merge, reasoning-level helpers. |
| src/backends/claude.rs | Claude and Claude Adapter providers, model catalog, reasoning levels, command resolution (CLAUDE_ACP_CMD, installed adapter, npx fallback). |
| src/backends/gemini.rs | Agy and Gemini providers, model catalog, reasoning levels, command resolution (agy acp --stdio, GEMINI_ACP_CMD). |
| src/backends/opencode.rs | OpenCode provider, model catalog, reasoning levels, command resolution (opencode acp, PATH or ~/.opencode/bin, OPENCODE_ACP_CMD). |
| src/backends/codex.rs | Codex provider (aliases codex/codex-acp), CODEX_MODELS (default gpt-6.3-astra), reasoning levels, command resolution (CODEX_ACP_CMD, PATH or ~/.local/bin/codex-acp). |
| src/tools/mod.rs | Tool schema registry (core + subagent + fleet, plus opt-in EXTRA_TOOL_NAMES) and execute_tool_full dispatch to subagent, fleet, extra tools or core. |
| src/tools/subagent.rs | subagent tool: run/advise/list/list_backends/status/wait/cancel/primer; role and advisor resolution; remote/fleet prompt path; background jobs; session cache; output formatting; recursive-depth guard. |
| src/tools/subagent_pool.rs | Generic idle session Pool, warm AcpProcess ProcPool (Lease/Parked), pool keys and limits, occupancy JSON, StaggerGate/registry for cache warming. |
| src/tools/subagent_broker.rs | Tree-wide Broker budget/admission/task tree, Unix-socket BrokerServer, BrokerClient forwarding, child environment and root-broker lifecycle, and the escalation types (EscalationKind, ScopeLevel, EscalationDecision, Escalator, EscalationContext, EscalationBinding). |
| src/tools/roles.rs | Role resolution: coder/designer/fast/custom, role/backend short form, installed-backend fallback, role labels and manager directive. |
| src/tools/fleet.rs | fleet MCP tool: list/exec/tool/prompt; target resolution, worker table rendering, argument validation. |
| src/tools/scope.rs | `scope_request` tool: validates the requested path, classifies its level (L0-L3), routes it to the escalation decider and turns a grant into a `ScopeGrantSpec`. |
| src/tools/design.rs | `design_review` / `design_edit` schemas and capture for design-loop sessions; uses the `workflow-core` design-loop payload types. |
| src/fleet/mod.rs | Re-exports harness-core fleet modules and exposes ctl and profiles. |
| src/fleet/ctl.rs | Fleet controller client: CtlHello/Welcome handshake, TLS, list/exec/tool/prompt/cancel, ls/cp/pull/push, tunnels/forwarding, exit-code mapping and output formatting. |
| src/fleet/profiles.rs | Named fleet profiles in ~/.mini_harness/fleet_profiles.json; validation, atomic 0600 save, default selection, connection fallback. |

## 4. Core Architecture

### 4.1 ACP client and process layer

AcpSession is the public session handle. It owns:

- an RpcClient from harness-core;
- the ACP session id, backend and agent name;
- shared permission-mode and model/reasoning state;
- an event sender, a turn assistant buffer and optional history recorder;
- either a private AcpProcess, a pooled Lease, or a Parked claim;
- primer, plan-mode state, replay context, advisor runtime and usage stats.

Creation paths:

- connect_local / connect_local_with_env spawn a private AcpProcess and open one session. startup stderr is forwarded as status until the first session opens; the last 32 stderr lines are retained for startup errors.
- connect_pooled, used by subagents, acquires a slot on a warm process or spawns one through ProcPool.
- connect_remote_target opens a TLS/plain TCP connection, sends a hello with token, backend, cwd and optional fleet ticket, validates a welcome, then runs the same ACP initialize/session flow over RpcClient.

AcpProcess owns the child, JSON-RPC client, initialize result and SessionRouter. The router maps sessionId to a per-session CallbackHandler. session/new, session/load and session/fork are serialized by open_lock; OpeningRoute routes messages for an id that is not known yet and unregisters provisional routes on failure. Retired session ids are remembered so late messages cannot leak into another session.

AcpSession::prompt assembles the first-turn prefix (strict-tools directive when allow_agent_tools is false, primer, remote-workspace notice), adds plan-mode directives, pending JSONL replay and finally the user text, then sends session/prompt. Notifications arrive through CallbackHandler as agent chunks, thought chunks, tool calls/updates, plans, config updates and usage updates. Response usage is normalized across Claude, DeepSeek/OpenAI and OpenCode shapes.

Resume behavior: if the agent advertises session/load, AcpSession uses it; otherwise it creates a new session and prepends a bounded JSONL replay. A resumed session suppresses replay chunks so they do not appear as new output while preserving context.

### 4.2 Multi-session, pooling and cache/primer optimizations

The process pool shares one ACP process between several sessions:

- PoolKey contains backend, model, reasoning, canonical cwd, permission and a cfg_hash over program, args, sorted extra env, allow_agent_tools, allow_outside_workspace and disable_mcp.
- Acquire chooses the fullest live process with a free slot; a per-key async lock prevents parallel launches from spawning duplicates.
- Per-process session caps default to 5 for claude, opencode and agy, 1 for custom, and are configurable through subagent_session_caps.
- Defaults: max 8 warm processes, recycle after 32 served sessions, idle TTL 300 s.
- Lease release frees a slot and keeps the process warm; park converts a slot into a parked claim; unpark re-takes a slot only if the process is alive and below cap; discard marks the process draining; a stale warm process gets one retry on a fresh process.
- The subagent session pool keeps finished PooledSession values for up to 4 idle sessions and 300 s, keyed with session_id, so resume_session can continue without replay when the process is still alive.
- A failed or aborted session cancels an in-flight turn and unregisters its route, but a pooled process remains warm.

Cache/primer optimizations:

- Primer: deterministic text built from a depth-3 layout (max 400 entries) and a fixed source list (AGENTS.md, CLAUDE.md, CONTRIBUTING.md, Cargo.toml, GEMINI.md, README.md, go.mod, graphify-out/GRAPH_REPORT.md, package.json, pyproject.toml), with 8 KiB per file and 32 KiB total limits. It is cached under .mini_harness/primer.md and regenerated only when the source hash changes.
- Forked primer base: when the agent advertises session/fork and there is no resume request, the process keeps a primer-only base session. New sessions fork it, inheriting the directive/primer conversation. Any base or fork failure disables forking for that process and falls back to prepending the static primer text. A base-session failure is logged through tracing, and also to stderr unless harness_core::console::owned() is set.
- Prefix stability: the strict-tools directive, role directive and advisor prefix are constant text; dynamic details are placed at the end. Plan-mode text is constant across planning turns.
- StaggerGate: background subagents with the same backend/model/reasoning/cwd wait for the leader's first output chunk (20 s timeout, gate fresh for 300 s) so they hit a warm provider prompt cache instead of writing it concurrently.
- Usage telemetry records cache_read, cache_write, input/output/thought totals, computes cache-hit percentage, and tracks fork successes and fallbacks.

### 4.3 MCP server, proxy and tools

There are three MCP-related pieces:

1. **MCP stdio server** (mcp.rs): handles initialize, ping, tools/list and tools/call over NDJSON. It can restrict both listing and calling to an allowlist via select_tool_schemas. Diagnostics never go to stdout.
2. **MCP stdio proxy** (mcp.rs): connects to a loopback bridge, optionally writes an initial authentication line, exposes a supplied schema list, and forwards tools/call as harness/tool_call. Non-tool methods are local; unsupported bridge methods return -32601.
3. **Per-session loopback bridge** (acp/callbacks.rs): each local ACP session starts a bridge on 127.0.0.1:0 and tells the agent to launch the current executable as mcp-proxy --connect <addr>. The bridge accepts only harness/tool_call and routes each call through CallbackHandler.

CallbackHandler.handle_harness_tool_call validates the name against HARNESS_TOOL_NAMES (ls, read, edit, shell, search, subagent, fleet), applies plan-mode and permission checks, executes execute_tool_full, records tool history and emits HarnessToolExecuted. Tool schemas are built in tools/mod.rs from harness-core core_tool_schemas plus the subagent and fleet schemas; execute_tool_full parses subagent/fleet arguments and falls back to execute_core_tool for everything else. Opt-in tools in EXTRA_TOOL_NAMES (scope_request, design_review, design_edit, skill_read) are served only to sessions that were offered them.

CallbackHandler also handles ACP client requests directly: fs/read_text_file, fs/write_text_file and terminal/create/output/wait_for_exit/kill/release, subject to the same permission policy. In strict mode these methods are blocked.

### 4.4 Nested subagent broker

The subagent tool can run locally, remotely, or through a fleet worker. Locally, every run is prepared with:

- role resolution and backend/model/reasoning selection;
- permission mode, timeout and recursion depth;
- a sub-workspace guard and optional root-cwd optimization;
- primer selection, advisor policy and the parent broker task id.

The broker exists so a whole subagent tree shares one concurrency pool and one budget:

- Budget: max_depth (default 2), max_tasks (0 = unlimited), max_tokens (0 = unlimited), max_concurrent (default 8).
- Tree nodes track parent, depth, own usage, subtree usage, children, permit, waiting_children and a cancellation watch channel.
- admit checks depth/task/token budgets, creates a node and waits for a semaphore permit. A parent waiting on a child releases its permit and re-acquires it when the last child finishes, avoiding the classic nested-permit deadlock.
- Ticket.finish records usage upward and resumes the parent; dropping a Ticket without finishing cancels that subtree.
- The root process exposes the broker on a Unix socket under XDG_RUNTIME_DIR/mini_harness or a per-UID temp directory. The directory is 0700; the socket is 0600; a random 128-bit token is compared in constant time; forwarded runs must name a canonical workspace root covered by the root harness, and outside-workspace access is granted only if that root was started with it.
- Nested harnesses read the socket/token/root-task/depth from env. BrokerClient forwards broker/run; Unreachable falls back to a local run, while Failed is not retried. CURRENT_TASK is a task-local used to attribute tool calls made by a session to its broker node.

execute_admitted connects either to a remote target, to a pooled local process with child broker env, or to a fresh session. It collects events into a snapshot, records subagent turns, formats a header with backend/role/model/session/stop/elapsed plus tools, blocked builtins and errors, and returns worker_turns and usage. Background jobs add status/wait/cancel with a live output/tool snapshot. Advisor runs are lazy, shared for one subagent run, and capped by policy.

### 4.5 Fleet and remote control

fleet/ctl.rs is the controller-side fleet client:

- resolves server/token/TLS from flags, MINI_HARNESS_SERVER, MINI_HARNESS_CTL_TOKEN, MINI_HARNESS_TOKEN, MINI_HARNESS_TLS* and optional saved profiles;
- performs CtlHello/Welcome over TLS or plain TCP and then uses RpcClient;
- implements list, exec, tool, prompt, cancel, ls, cp (worker-to-worker relay), pull (chunked, SHA-256 and size verified), push (chunked with digest) and forward (loopback listener to worker port);
- maps RPC error codes to stable exit codes and renders block/prefix/JSON output.

tools/fleet.rs exposes the list/exec/tool/prompt subset as the fleet MCP tool. subagent worker=... resolves the role locally and calls call_fleet_prompt on the selected worker. fleet/profiles.rs persists named server/token/CA/TLS settings atomically with 0600 permissions.

### 4.6 Sandbox, workspace and rtk integration

- WorkspaceGuard (harness-core) canonicalizes the workspace root and rejects paths that escape it unless allow_outside is set. It resolves symlinks, rejects dangling-symlink writes, and re-checks the nearest existing ancestor for new files.
- harness-agent passes the guard through AcpSession, CallbackHandler, core tools, subagent sub-guards and the broker workspace-root check. allow_outside_workspace is also part of the process pool key, so a confined and an unconfined process are never shared.
- The shell tool's bwrap behavior is entirely in harness-core. Confined commands use bwrap when available with read-only system paths, a read-write workspace bind, protected .git/hooks and .git/config, and --unshare-net when supported. harness-agent only exposes the shell schema and routes calls to it.
- rtk is likewise outside this crate's runtime. rtk_condense is a settings field; the client applies it to harness-core's shell rtk flag, and harness-core resolves MINI_HARNESS_RTK_BIN or rtk on PATH and wraps eligible simple commands.

### 4.7 Escalation and scope grants

- `scope_request` (tools/scope.rs) asks to reach a path outside the workspace. The path is canonicalized and classified by `classify_scope_level`: L0 inside the requester's root, L1 inside its parent's root, L2 elsewhere in the worker root, L3 anything else. The broker recomputes the level; a requester-supplied value is ignored.
- The request becomes an `EscalationRequest` (kind `tool` or `scope`). An L1 request is offered to the parent agent through `ParentDecider`; the parent has `L1_DECISION_TIMEOUT` (120 s) to answer before it is forwarded to the root `EscalationContext`, whose `Escalator` (for example `ChannelEscalator`) decides. Decisions are `Grant` (optionally with a `ScopeGrantSpec`), `Deny { reason }` or `ForwardUp`.
- Limits per task: `MAX_PENDING_ESCALATIONS` (2) awaiting a decision at once and `MAX_TOTAL_ESCALATIONS` (10) over its lifetime.
- Granted paths become time-boxed `ScopeSet` entries in harness-core (see harness-core section 5, Scope grants). `ESCALATE_ENV` tells a child process that a decider exists behind `broker/escalate`.

### 4.8 Account routing and quota failover

- In-band agy quota: an `agy` turn can end "successfully" with only a warning such as `⚠ Individual quota reached. ... Resets in 2h9m7s.` `AcpSession::send_prompt` checks the assistant text with `accounts::in_band_quota_warning_text` (last `⚠` must start a line, short, quota-like), calls `accounts::note_failure` and returns an `accounts::InBandQuotaError`. The cooldown is persisted in `state.json`, so it survives processes, and its end is parsed from the warning (`parse_reset_time` understands compound durations such as `2h9m7s` after `try again in` / `resets in`). `oneshot::classify` maps the error to `FailureKind::Quota`, so the fallback loop rotates to the next account.
- Exhausted accounts: every strategy (failover, least_loaded, round_robin, highest_quota, cache_robin) skips accounts whose fresh (≤ 30 min) `quota.json` snapshot is below 1% while a healthy account of the family exists (`exhausted_accounts`; file read only, no store lock). With no model hint the lower of the default and Gemini groups counts. If all are exhausted the previous behaviour is kept.
- Resume rebinding: an unpinned `-r <session>` bound to a cooling or exhausted account moves to another healthy account of the same family; `session/load` fails on the other account's home, so the ACP layer falls back to `session/new` plus jsonl history replay, and a status event names both accounts. With no healthy alternative, or with a pinned account, the binding is kept.
- One-shot exit code: the CLI `-p` path exits with `accounts::QUOTA_EXIT_CODE` (75, `EX_TEMPFAIL`) when the run ended with an `InBandQuotaError`.
- Shared launch helper (`accounts/launch.rs`): `plan_account_launch` / `plan_account_launch_with_store` unify local and remote server account selection, quota-cache refresh, and command wrapping; `validate_pinned_account` validates a pinned account name/family/enabled state without acquiring a lease (for early remote handshake checks).
- Account families (`accounts/mod.rs`): `AccountBackend::{Claude, Agy, Chatgpt}`; `BackendPreset::Codex` maps to `Chatgpt`. Per-account isolation uses `CLAUDE_CONFIG_DIR`, a Gemini profile bind, or `CODEX_HOME=<account home>/codex`; ChatGPT quota is read from the `codex` app-server (`initialize` → `account/rateLimits/read`, 5h/7d, 120 s max age), and `codex login status` is parsed from combined output because its verdict goes to stderr.
- Zero-token health probe (`accounts/usage.rs`): `probe_account_health` runs `isolation::check` on each enabled account, classifies outcomes via `classify_check` (parsing Claude `loginExpiresAt` with `iso_at` while discarding raw CLI details/PII), returns `AccountHealth`, and updates `refresh_log()` so `refresh_idle_accounts` does not double-run; `cfg!(test)` never spawns host processes.

#### Weighted `cache_robin` (default strategy)

`cache_robin` keys work by `"{family}:{model_class}:{fnv1a64(cwd)}"`. A key stays bound to its account while it is used within `ttl_secs` (sliding) or has a live lease. Subagents inherit an eligible parent account. With `weighted = true` (the default), cold allocation, migration and spillover are weighted (`accounts/weight.rs`):

```
w               = priority_factor × quota_factor × urgency_boost      (always finite, > 0)
priority_factor = 100 / max(priority, 1)                 // 50 → 2.0, 100 → 1.0, 200 → 0.5
quota_factor    = max(min(q5h, q7d) / 100, 0.02)         // capacity of the scarcer window; unknown/stale → 1.0
urgency_boost   = 1 + α · clamp(ratio − 1, 0, 2)         // "use it or lose it" on the 7d window
  ratio         = (q7d / max(hours_until_7d_reset, 1)) / reference_burn
  reference_burn= 100 % / urgency_reference_hours        // even weekly pace (default 100/168 %/h)
  neutral 1.0 when q7d, the reset time or fresh data is missing, or the reset is already past
```

- Weighted rendezvous: `score = −w / ln(u)` with `u = hash(key, account) ∈ (0,1)` (the existing FNV + mix64 hash mapped to 53 bits). The highest score wins. An account wins `w / Σw` of the keys. The result is deterministic per key, and a weight change only moves a proportional fraction of keys. Ties break by priority, then by name. The `state.round_robin` counter is not used in weighted mode.
- The urgency term uses the excess over an even pace, not the raw ratio. An account on or behind pace stays neutral (1.0), so a low 7d remainder is not penalised twice: `quota_factor` already covers capacity. The maximum boost is `1 + 2α`.
- Health gate (unchanged): an account is *healthy* when its fresh combined score (`quota_score`, i.e. min of 5h/7d buckets for the model) is ≥ `low_quota_pct` (10), or when it is unknown. Exhausted (< 1 %) and cooling accounts are filtered earlier.
- Reserve accounts: `priority ≥ reserve_priority` (default 9999). Pool order: healthy non-reserve, then healthy (including reserves), then all candidates. A key bound to a reserve migrates back once a healthy non-reserve account exists. Spillover never enters reserves while a healthy non-reserve account exists. Parent inheritance may still reuse a reserve parent, because cache reuse wins.
- Permanent migration (rebinds the affinity): the bound account is gone, cooling or excluded; or it is low-quota while a healthy account exists; or it is a reserve that can be released. The replacement is the weighted-rendezvous winner of the active pool.
- Overload spillover (temporary, the affinity is kept): `cap_i = max(min_cap, ceil(overload_factor · (L+1) · w_i/Σw), 1)`, where `L` is the total in-flight count over the candidates. With equal weights this is exactly the old `(L+1)/n` cap. An overloaded primary spills to the weighted winner among active-pool accounts below their own cap, then among the remaining candidates (still excluding reserves while a healthy non-reserve account exists); otherwise it stays on the primary.
- `weighted = false` runs the legacy algorithm unchanged: round-robin cold allocation, unweighted rendezvous, the old cap and no reserves.
- Tunables: `settings.json` → `"cache_robin": { "weighted": true, "urgency_alpha_pct": 50, "urgency_reference_hours": 168, "reserve_priority": 9999 }`. All fields have serde defaults, the object is omitted when it equals the default, and old files load unchanged. The values are integers because `HarnessSettings` derives `Eq`. `CacheRobinTuning::effective()` reads them, and under `cfg!(test)` it returns defaults (no host file read). `ttl_secs` (300), `min_cap` (4), `overload_factor` (1.25) and `low_quota_pct` (10) remain code defaults.
- Explanation: `mini_harness account usage -v` (text mode, strategy `cache_robin`) appends "Routing weights" tables from `explain_cache_robin` — split into separate `agy / gemini` and `agy / claude/gpt` tables for `agy` so displayed 5h/7d percentages and exhausted/cooling states never contradict actual routing — plus a "Role candidates" section showing the effective source (`main_agent json` / `settings.json` / `default`), per-candidate status, and active selection. It reads only `registry.json`, `state.json`, `quota.json`, and role settings, never credentials or the network. JSON output is unchanged.
- Role candidates (`settings/role_candidates.rs`, `tools/roles.rs`): ordered per-role candidate lists (`<backend>[@<account>]/<model>[-<level>]`) resolve with precedence `<config>/server/main_agent/role_candidates.json` (or `$MINI_HARNESS_ROLE_CANDIDATES_PATH` / server `main_agent/role_candidates.json`) → `settings.json` `role_candidates` → built-in defaults (where `coder` pairs `agy`'s primary model with `agy/sonnet` across independent quota buckets). `role_candidates.json` is written atomically (`0600`, symlink-refusing), write-protected by `WorkspaceGuard`, and human-only mutable via `mini_harness role` / REPL `/role` (refused inside subagents). On `InBandQuotaError`, oneshot `-p` and non-resumed subagents re-resolve and fail over across eligible accounts/candidates (bounded).
- Dynamic role ranking (`evaluate_account_candidate_in_store`, `accounts/weight.rs`): every candidate gets a `CandidateTier` (`primary` → `reserve` → `default` → `low` → `unavailable` → `missing`) and the winning account's `cache_robin` effective weight as `score` (`0.0` unavailable/missing, `1.0` untracked default login); healthy reserves are accounts with `priority >= reserve_priority` (default `9999`). Codex role defaults: coder `gpt-6.2-sol` (high), designer/advisor `gpt-6.3-astra` (high), fast `gpt-6-luna` (medium), research `gpt-6.3-astra` (medium).
- Priority, like add, remove, enable, disable and tag, stays a human-only mutation. The router only reads it.

#### Account isolation modes

`settings/account_isolation.rs` defines the `bwrap` prefix policy (`AccountIsolationMode`, `ConfigTarget`, `account_isolation_from`, `isolation_prefix`). `HarnessSettings.account_isolation` defaults to `dotfiles` (`AccountIsolationMode::Dotfiles`); strict isolation is opt-in via `settings.json` (`"account_isolation": "strict"`).

With `B0 = --die-with-parent --unshare-pid --bind / / --dev-bind /dev /dev --proc /proc`, `R = root`, `Hm = home`, `C = Hm/codex`, and `U = user_home`:

| Target | `dotfiles` (default) | `strict` |
|---|---|---|
| `Host` | direct (`None`) | direct (`None`) if `!has_accounts`, else `B0 --tmpfs R` |
| `Claude` | direct (`None`) | `B0 --tmpfs R --bind Hm Hm --tmpfs U/.claude` |
| `Gemini` | `B0 --bind Hm U/.gemini` | `B0 --tmpfs R --bind Hm U/.gemini` |
| `Codex` | direct (`None`) | `B0 --tmpfs R --bind C C --tmpfs U/.codex` |

- Wrapped rows fail closed when `bwrap` is unavailable or a required path (`R`, `Hm`, `U`) is missing or invalid UTF-8; direct rows require no `bwrap`.
- Native-tool risk: in `dotfiles` mode (no `--tmpfs R` mask), agent built-in/native tools running as the same OS user can read other account profiles on disk. `strict` mode restores the `--tmpfs R` root mask and masks host `~/.claude` / `~/.codex`.
- `WorkspaceGuard::check_scope` (hard-deny on `<data>/accounts`) and the `harness-core` shell tool sandbox are unchanged.

#### Mandatory Codex confinement (bug 007)

Every local `BackendPreset::Codex` ACP launch (direct `connect_local*` and pooled `connect_pooled`, named or unnamed account, either isolation mode, `allow_outside_workspace` regardless) is wrapped by `backends::codex::confine_codex` inside `acp::account_launch`, after account selection and before spawn. The wrapper starts from an empty bwrap root (never the `--bind / /` B0 of the table above), binds the workspace read-only (read-write only for `auto-all`) with the shared `harness-core` secret/`.git` protections, and exposes only the selected Codex profile `C`. Missing or unusable bubblewrap, unsafe path overlap or a failed mandatory mount aborts startup with a redacted `Codex confinement requires working bubblewrap ...` error; it is never retried unconfined and never reaches `note_account_failure`, so it is not treated as quota exhaustion. `AcpProcess::spawn(.., confined_codex, ..)` then clears the inherited environment and applies only the plan's `env_set` allowlist followed by the `env_remove` scrub (process-level `extra_env` is not forwarded; MCP env travels via the per-session MCP server config). Confined Codex processes are never pooled or reused (`pool_reuse_allowed`): masks and the writable bind are fixed at launch, so each session spawns a private process, and a permission change across the `auto-all` boundary requires a new session. Remote sessions and other backends are unchanged. Residual risk: the writable selected profile is visible to Codex native shell; see `docs/research/bug-007-codex-bwrap-tasarimi.md`.

## 5. Key Types & Data Flow

| Type | Role |
|---|---|
| HarnessConfig | Backend, command override, cwd, permission, tool policy, outside-workspace policy, model/reasoning, resume and history flags. |
| BackendPreset / BackendProvider | Preset enum and provider registry for command and model catalog resolution. |
| AccountBackend / CandidateTier | Account family (Claude/Agy/Chatgpt) and dynamic role candidate tier (primary/reserve/default/low/unavailable/missing) with `cache_robin` score. |
| AcpSession | Session facade: prompt, cancel, model/reasoning/mode, resume, park/unpark, usage and history. |
| AcpProcess / SessionRouter | One initialized agent process and its sessionId-to-handler routing. |
| CallbackHandler / HarnessEvent | Per-session permission/tool/event handling and the front-end event stream. |
| PoolKey / PoolLimits / Lease / Parked | Warm-process identity, capacity policy and slot ownership. |
| Primer | Deterministic project summary plus source hash. |
| SubagentArgs / PreparedRun | Raw tool arguments and the fully resolved run plan. |
| RoleSelection / AdvisorRuntime / RemoteSubagentTarget | Role outcome, lazy advisor session and remote/fleet connection target. |
| Broker / Ticket / BrokerClient / ForwardedRun | Tree budget, admission/cancellation ticket, nested client and root-side forwarded request. |
| UsageTracker / TokenUsage / UsageStats | Global and per-session token/cache accounting. |
| HistoryStore | JSONL persistence, summaries, resume resolution and replay formatting. |
| FleetClientTarget / FleetProfile | Fleet endpoint and saved connection profile. |

### Request/data-flow diagram

```text
CLI / client / server / worker
  |  HarnessConfig + WorkspaceGuard + event channel
  v
AcpSession ------------------------------+
  |  prompt / cancel / model / mode      |
  v                                      |
AcpProcess -- JSON-RPC (RpcClient) --> ACP agent
  |  SessionRouter (sessionId -> handler)
  v
CallbackHandler (one per session)
  |-- permission decisions / fs / terminal
  |-- loopback MCP bridge <-- mcp-proxy --connect
  |-- execute_tool_full
  |      |-- core tools (harness-core: ls/read/edit/search/shell + bwrap/rtk)
  |      |-- fleet tool --> fleet controller --> fleet server/workers
  |      +-- subagent tool
  |             |-- Broker.admit (budget/permit)
  |             |-- ProcPool / SessionPool / StaggerGate
  |             +-- remote target or fleet worker
  |-- HistoryStore
  +-- UsageTracker
```

Subagent recursion flow: parent subagent -> Broker (root socket) -> forward broker/run -> root admits and runs -> usage rolls up the task tree. If the broker socket is unreachable, the nested run falls back locally.

## 6. Security & Permission Model

### Permission modes

| Mode | Behavior |
|---|---|
| Plan | Read-only. Harness ls/read/search, subagent and fleet list are allowed; writes, edits, shell and other fleet actions are rejected without prompting. Every child subagent is forced to plan. |
| AutoRead | Allows read-only harness tools (ls/read/search), read-only built-in tool calls, subagent calls whose permission is absent/auto-read/plan, and fleet list or fleet tool with ls/read/search. |
| Ask | Prompts for every action unless already allow-always. A one-shot ACP approval can pre-approve the matching harness tool and canonical arguments for 60 s. |
| AutoAll | Allows all actions without prompting. |

Non-interactive sessions reject permission prompts. Allow-always grants are per CallbackHandler/session. `scope_request` is rejected in Plan mode. Permission prompts are emitted as HarnessEvent::PermissionPrompt and answered with select/allow-always/reject.

### Strict tool policy

allow_agent_tools defaults to false. In strict mode:

- initialize advertises no fs or terminal capability;
- ACP fs/* and terminal/* client methods are rejected with a message directing the agent to mini-harness MCP tools;
- non-harness tool permission requests are rejected;
- Claude/Claude Adapter sessions receive strict session meta with tools: [ToolSearch], preserving MCP tool loading while removing built-in tools;
- the first prompt carries the constant STRICT_TOOLS_DIRECTIVE.

allow_agent_tools=true is an explicit opt-in to native agent tools.

### Workspace and process isolation

- WorkspaceGuard enforces canonical-root containment for file and shell paths.
- The shell tool rejects sandbox=false while workspace confinement is active unless started with outside-workspace permission.
- bwrap, when used by harness-core, limits system binds to read-only paths, makes the workspace read-write, protects Git hooks/config, and can unshare the network.
- Process pool keys include the tool policy and outside-workspace flag, preventing policy leaks between sessions.

### Broker and remote security

- Broker runtime directory: 0700, owner checked; socket: 0600; 128-bit random token, constant-time comparison.
- Forwarded workspace roots are canonicalized and must be covered by a root registered with the broker; outside access is granted only when that root allowed it.
- Budgets bound depth, task count, total tokens and concurrency; dropping a ticket cancels its subtree.
- Remote ACP uses an explicit hello/welcome exchange with an optional token and optional TLS; the client verifies welcome.ok before using the connection.
- Fleet profiles are saved atomically with 0600; fleet TLS supports CA selection, server-name override and an explicit insecure-skip-verify flag.

### Settings/history exposure

Settings are JSON with atomic writes. Seed paths follow MINI_HARNESS_CONFIG_DIR, XDG_CONFIG_HOME, HOME/.config/mini_harness, then ./.mini_harness. History is JSONL under MINI_HARNESS_HISTORY_DIR or the platform data directory. Primer generation refuses symlinked .mini_harness or primer.md and skips symlinked source paths.

## 7. Testing

- There are 211 `#[test]` / `#[tokio::test]` functions across 27 source files; eight of them form the test-only acp/pool_tests.rs suite. The skills module has its own parser, discovery, render and budget tests (skills/tests.rs and per-file tests).
- Settings and history tests use a per-process tempfile sandbox so they ignore HOME, XDG_* and MINI_HARNESS_* state.
- acp/pool_tests.rs runs a scripted Python ACP agent and verifies: warm process reuse across tasks, per-session routing, session cap of one spawning a second process, park/unpark slot behavior, primer fork inheritance, fork-failure fallback to the static prefix, subagent process reuse, turn counts and cache-hit reporting.
- subagent_pool tests cover idle-session eviction and TTL, process reuse, slot caps, draining, dead-process reaping, park/unpark and pool occupancy.
- subagent_broker tests cover the Unix-socket round trip, 0700/0600 permissions and token rejection, depth/task/token budgets, parent permit release and usage rollup, slot queueing, disconnect/parent-cancellation subtree cancellation and unreachable-socket fallback.
- subagent tests cover role resolution, advisor policy defaults/clamping, timeout caps, forwarded-run fallback, background status/wait/cancel validation, output formatting, session cache/replay and dry-run backend catalogs.
- callbacks tests cover strict-mode blocking, plan-mode allow/deny, plan forcing of child subagents, fleet read-only classification, preapproval/permission flows, usage updates and replay suppression.
- mcp tests cover initialize/ping/tools/list/tools/call, tool allowlists, proxy authentication and custom schemas.
- Workspace-level e2e tests under tests/ exercise ACP, remote, fleet, TLS and tunnels with the full feature set. Unix-only tests are gated with cfg(all(test, unix)).

Typical commands:

```sh
cargo test -p harness-agent
cargo test
```
