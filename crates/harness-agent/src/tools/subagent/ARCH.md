<!-- synced_at: 023f97c -->
# tools/subagent — Internal ARCH

Subagent delegation, its pools, background jobs, advisor and the tree-wide broker. Public contract: [`../../../API.md`](../../../API.md). Details moved from the old crate overview.

## Files

| File | Responsibility |
|---|---|
| `subagent.rs` | Module wiring and re-exports. |
| `args.rs` | `SubagentArgs`, `RemoteSubagentTarget`, env constants, `ADVISOR_PROMPT_PREFIX` / `format_advisor_prompt`, spawn-grant attenuation, permission/account-policy parsing. |
| `prepare.rs` | Role/backend/model resolution, sub-workspace guard, primer, role directive & prompt assembly (`insert_after_directive`), account policy, timeout caps, remote prompt preparation. |
| `exec.rs` | Admission, remote/pooled/fresh connection choice, event collection, output formatting, recursive-depth guard. |
| `jobs.rs` | Background jobs: status/wait/cancel, message delivery (`queue`/`steer`/`interrupt`), live output/tool snapshot, `queued=N`, escalation grant/deny. |
| `advisor.rs` | Lazy advisor session shared per subagent run, policy building, call cap. |
| `collect.rs` / `format.rs` / `progress.rs` | Event snapshot, header/usage formatting, `list_backends` catalog view (`backends::{picker,all}_backends`), progress plumbing. |
| `subagent_pool.rs` | Idle session `Pool`, warm `ProcPool`, leases/parking, occupancy, `StaggerGate`. |
| `subagent_broker/` | Tree budget/admission, Unix-socket server, nested client, escalations, task tree. |

## Run pipeline

`run_subagent*` adds depth, then `run_subagent_with_allowed` prepares a run:
1. role resolution (`tools::roles`) → backend/model/reasoning (explicit overrides role defaults; installed-fallback unless custom);
2. permission, timeout (clamped by `effective_max_timeout_ms`), recursion depth;
3. a sub-workspace guard and optional root-cwd optimization;
4. primer selection, advisor policy, cache-stable prompt/directive assembly, and parent broker task id:
   - If `advisor` is enabled, `args::format_advisor_prompt` prepends constant `ADVISOR_PROMPT_PREFIX` (built from `HARNESS_TOOL_NAMES`/`subagent` and `SubagentAction::Advise` via `tools::roles` const helpers) and appends a trailing `[Advisor limits] up to <max_calls> advise call(s); advisor: <backend>/<model>.` line so prefixes stay cache-stable.
   - `prepare.rs` then prepends `roles::role_directive(&selection.role)`: `manager_directive()` for `designer`/`manager` (from `SUBAGENT_ROLES` + `EXTERNAL_CLI_AGENT_POLICY`), `advisor_directive()` for `advisor` (with `EXTERNAL_CLI_AGENT_POLICY`), or `RESEARCH_DIRECTIVE` for `research`. `EXTERNAL_CLI_AGENT_POLICY` in `tools/roles.rs` embeds the `subagent` tool name and forbids unrequested `agy -p`/`claude -p`/`codex -p`/`codex exec`/`mini_harness -p` invocations via bash/shell `-p`. `exec.rs` inserts the skill index via `insert_after_directive` after the leading role directive.
   - On the first ACP turn in strict tools mode (`!allow_agent_tools`, `acp/mod.rs`), `STRICT_TOOLS_DIRECTIVE` / `strict_tools_directive` / `strict_tools_directive_with_extras` list active MCP tools (`HARNESS_TOOL_NAMES` or `allowed_tools` + `extra_tools`, or `STRICT_TOOLS_NONE_DIRECTIVE` when empty) and append `EXTERNAL_CLI_AGENT_POLICY` whenever `shell` is included;
5. spawn-time `scope_grants` are canonicalized and attenuated to the caller's own scope (max 16).

`execute_admitted` connects to a remote target, a pooled local process with child broker env, or a fresh session. Events are collected into a snapshot; the result header shows backend/role/model/session/stop/elapsed plus tools, blocked built-ins and errors; it returns worker turns and usage. Background jobs add `status`/`wait`/`cancel` and `message` (`mode=queue|steer|interrupt`; local, broker, or forwarded-broker path; rejects non-running jobs and never applies to completed jobs). Advisor runs are lazy, shared for one run and capped by policy; subagent/advisor/fork-base/forwarded sessions deliberately clear the `knowledge` and `telegram_reply` task-locals.

## Pools

- **Session pool** (`Pool<PooledSession>`): up to `POOL_MAX_IDLE` (4) finished sessions for 300 s, keyed by session id, so `resume_session` continues without replay while the process lives. Over-cap/same-key/TTL values are closed.
- **Process pool** (`ProcPool<AcpProcess>`): `PoolKey` = backend, model, reasoning, canonical cwd, permission, account, `cfg_hash` (program/args/sorted env/allow flags). Acquire takes the fullest live process with a free slot; `key_lock` prevents duplicate spawns. `PoolLimits` = session cap (5 for claude/opencode/agy, 1 custom), max warm (8), max served (32), idle TTL (300 s). `Lease::release` keeps warm; `park`/`unpark` convert a slot; `discard` drains; a stale process is retried once. Codex bypasses this pool (launch-time confinement).
- **StaggerGate:** background subagents sharing backend/model/reasoning/cwd wait up to `STAGGER_TIMEOUT` (20 s) for the leader's first chunk so they hit a warm provider cache; a gate older than `STAGGER_GATE_FRESH` (300 s) is replaced. Default on.

## Broker (tree-wide budget)

- `Budget` from env: `max_depth` (2), `max_tasks`/`max_tokens` (0 = unlimited), `max_concurrent` (8). `Broker::admit` checks depth/tasks/tokens, registers a node, then waits for a semaphore permit.
- **Deadlock rule:** a task waiting on a child holds no execution permit. A parent releases its permit when its last child is outstanding and re-acquires it when that child finishes.
- `Ticket::finish(usage)` records usage upward and resumes the parent; dropping a `Ticket` without finishing cancels the whole subtree. Finished trees are pruned past `MAX_NODES` (512).
- Node state: parent, depth, own/subtree usage, children, permit, waiting-children, cancellation watch, escalation binding. `TaskSnapshot` is the read-only view.

### Socket and client
The root starts `BrokerServer` on a Unix socket under `XDG_RUNTIME_DIR/mini_harness` (or a per-UID temp dir): directory 0700, owner checked, socket 0600, random 128-bit token compared in constant time. Forwarded runs must name a canonical workspace root covered by a root registered with the broker; outside access is granted only if that root allowed it. Nested harnesses read socket/token/root-task/depth from env. `BrokerClient` forwards `broker/run`; `Unreachable` runs locally, `Failed` is not retried. `CURRENT_TASK` attributes tool calls to the issuing node.

## Escalation and scope grants

- `scope_request` classifies a canonical path: `L0` inside the requester root, `L1` inside the parent root, `L2` elsewhere in the worker root, `L3` everything else. The broker recomputes the level; a requester-supplied value is ignored.
- An `EscalationRequest` is `Tool`, `Scope` or `Browser`. An L1 request is offered to the parent (`ParentDecider`) with `L1_DECISION_TIMEOUT` (120 s), then forwarded to the root `EscalationContext`/`Escalator`. Decisions are `Grant { grant }`, `Deny { reason }` or `ForwardUp`. Per-task caps: `MAX_PENDING_ESCALATIONS` (2), `MAX_TOTAL_ESCALATIONS` (10).
- Granted paths become time-boxed `ScopeSet` entries in `harness-core`. `ESCALATE_ENV` tells a child that a decider exists behind `broker/escalate`.
- `EscalationBinding` is top-level or per-subagent; `with_escalation_context` scopes the root decider for all sessions/subagents it starts.

## Gotchas

- Keep `token_matches` XOR fold and the `is_loopback` `cfg(unix)`/`cfg(not(unix))` branches in `subagent_broker`.
- `token_matches`/socket dirs must stay fail-closed; never log the token.
- Background job ids, escalation request ids and scope grant ids are harness-assigned; LLM input only names paths/actions.
- `current_depth_from_env` takes the max of `DEPTH_ENV` and `BROKER_DEPTH_ENV`.
