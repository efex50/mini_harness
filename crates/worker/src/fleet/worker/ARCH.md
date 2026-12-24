<!-- synced_at: 18a5c08 -->
# `fleet::worker` internal architecture

This directory is the worker daemon core. `worker.rs` owns `WorkerConfig`, the private
`WorkerRuntime` and the `handle_request` dispatcher; the sibling modules implement one concern each.
Public API stays in `worker.rs` re-exports / `API.md`; everything here is `pub(super)` or private.

## Request flow
```
RpcClient req ─► WorkerRuntime::handle_request
                     │
                     ├─ policy_gate(req)  (deny-by-default with --policy-file)
                     │     paths / capabilities / leases / named actions / audit
                     └─ match method ─► handler (exec, files, fleet_task, control, pty_shell, …)
                                          └─ responder.ok/err  ─► RpcClient
notifications ─► handle_notification (tunnel/*, shell/input|resize|ack|detach)
```

`handle_request` always runs the policy gate first, even for introspection. Unknown methods get
`ERR_METHOD_NOT_FOUND`. Without `acp`, `sessions/*` and `fleet/run_task` return
`ERR_INVALID_PARAMS` and `fleet/steer` returns `ERR_METHOD_NOT_FOUND`, all "not supported by
worker-lite".

## Module roles
| Module | Internal role |
|---|---|
| `connection.rs` | `run_worker` loop, `run_worker_connection`, hello/auth/welcome, `WorkerCaps`, heartbeat watchdog, backoff, managed reload, pending-update recovery |
| `control.rs` | configure/inventory/health snapshots, `/control` drain-undrain-shutdown-restart, logs/processes/kill, self-update and OS-update handlers |
| `exec.rs` | `harness/tool_call` (ask-mode shell checks, `pre_approved`), remote exec approval, `fleet/exec_stream` credit/output pump, `fleet/exec_cancel` |
| `scoped_tool.rs` | `harness/tool_preflight_v1` / `harness/tool_call_v1` (`ScopedToolCallParams`), confined `WorkspaceGuard`, lease & `Ask`-approval rechecks |
| `files.rs` | `files/list|stat|read`, chunked `files/write`, offset/hash/atomic-rename validation, upload slots |
| `fleet_task.rs` | `fleet/run_task`/`fleet/cancel`/`fleet/steer`, per-task inboxes, ticket validation, `task_workspace` (subdir), confined-task checks, resume compaction, pushed-skill index, cache-stable advisor prompt prefix, `execute_fleet_task` |
| `user_memory.rs` (acp, Linux) | confined tasks: `scaffold`, `context_block`, `MemoryTurn` (history, locked files) |
| `sessions.rs` | `sessions/list|history` with cwd confinement, redaction and size budgets |
| `scope.rs` | `resolve_subdir`, `task_permission`, `--max-project-escape`, L2 `scope/grant`, scope leases/audit, protected paths |
| `policy_gate.rs` | `PolicyHost`, `LeaseState`, audit chain, path/capability/named-action gates, signed policy swaps, lease sweep/forced close |
| `tunnel.rs` | allowlist + consent + KVKK + access log, loopback-only connect, credit flow, idle/lifetime limits |
| `pty_shell.rs` | `shell/open|attach|close` handlers, PTY session I/O, credit window, replay ring, detach/reattach |
| `managed.rs` | `ManagedWorkerSettings`, permission clamping, 0600 persistence, `advertised_tools`, `installed_backends` (`backends::primary_backends`) |
| `state.rs` | `WorkerLog` ring, `RunningTaskStore` journal, state/default-path helpers |
| `escalation.rs` (acp) | `FleetEscalator`: root decider; tool/scope escalations become `fleet/permission_request`, never above the local ceiling |
| `tg_relay.rs`, `knowledge_relay.rs` (acp) | bind tool calls to opaque server refs and relay replies |
| `bug_relay.rs` (acp) | `WorkerBugSink`: per-task `bug_report` sink relayed over `fleet/bug_report` |

## Runtime state & lock model
`WorkerRuntime` holds: `guard: WorkspaceGuard`; `permission: Arc<tokio::RwLock<PermissionMode>>`
(shared with the ACP `CallbackHandler` so `worker/configure` is live); `managed:
Arc<std::sync::RwLock<ManagedWorkerSettings>>`; `lease_state: std::sync::Mutex<LeaseState>`;
`active_tasks`/`active_execs`/`active_shells`/`active_uploads`: `tokio::Mutex<HashMap<…>>`;
`task_inboxes` (acp): `std::sync::Mutex<HashMap<…>>`; `tunnels: TunnelTable`;
`running_tasks: RunningTaskStore`; policy/scope/desktop hosts.

* The **lease lock** serializes grants and signed policy updates; policy updates clear leases and
  running work while holding it. Expired leases are swept once per second (`sweep_leases`) when a
  policy host exists.
* Keep `active_*` table locks short: clone the entry out, release, then await on channels. All
  `watch`/`mpsc` senders are cancellation/credit plumbing, not shared state.
* Std mutexes go through `harness_core::sync::lock_or_recover`. The log ring is in memory; the
  running-task journal is persisted (0600 + atomic rename), and confined tasks keep memory history
  under `<data>/worker/user-memory`.

## Data flows / gotchas
* **Exec**: one `ActiveExecEntry` per `exec_id`; output becomes base64 `fleet/exec_out` chunks (or `gap`),
  cancellation signals a `watch` sender, lease deadlines clamp `timeout_ms`.
* **Scoped tool calls** (`scoped_tool.rs`): `WorkerCaps` advertises `scoped_tool_call: true`. `policy_gate` lets `harness/tool_preflight_v1` (`METHOD_TOOL_PREFLIGHT_V1`) and `harness/tool_call_v1` (`METHOD_TOOL_CALL_V1`) pass to `handle_scoped_tool_call`, which checks draining/inflight capacity, parses `ScopedToolCallParams` (`exec_id`, canonical `remote_workspace_tool` name, validated args), enforces `PermissionMode` (`AutoRead`/`Plan` allow `ReadPath`/`Traverse` only), confines `WorkspaceGuard` to `project_root` (`resolve_subdir` + `check_not_secret` + `confined_child`), resolves the target (no symlinks on `EditPath`, no `sandbox=false` on `Shell`, `check_not_secret`), and runs `gate_scoped_tool` under the lease lock (`consume=false` on preflight or before `Ask` approval; the protected-path check is on the target, so for `Shell` on the `cwd`). A `pre_approved` `Shell` call skips the `Ask` request; otherwise approval is followed by a re-check of permission, `project_root` directory identity and target (for `Shell` also the `cwd` directory identity). Then a `Shell` call narrows the guard to its `cwd` and marks it confined (siblings and ancestors unreachable, bwrap required), the lease is consumed (`consume=true`) and the shell timeout clamped before `execute_workspace_tool`.
* **Legacy shell calls** (`harness/tool_call`, `exec.rs`): in `ask` mode `validate_legacy_shell_args` (no `sandbox=false`; `cwd` an existing non-secret directory that does not overlap a protected path) runs before approval and again after it, together with the permission mode; `pre_approved` skips the request only. The sandbox root stays the worker root. Output is redacted.
* **Task steering** (`fleet_task.rs`): each task owns an `AgentInbox` (so its session has the `inbox` tool) and a weak handle to the running session's `CallbackHandler`. `fleet/steer` delivers through the handler during a prompt; with none attached (connecting, failover) the message is buffered and `interrupt` becomes a front-of-queue steer. Unknown tasks get `ERR_TASK_NOT_FOUND`; cancel and timeout detach the inbox without draining it.
* **Advisor prompts** (`fleet_task.rs`): when `params.advisor` is enabled and `subagents` is permitted, `execute_fleet_task` wraps `task_prompt` with `format_advisor_prompt`: a `LazyLock`-cached `ADVISOR_PROMPT_PREFIX` (built from `HARNESS_TOOL_NAMES` `subagent` and `SubagentAction::Advise`) leads, followed by the task and a trailing `[Advisor limits] up to <max_calls> advise call(s); advisor: <backend>/<model>.` line (matching `harness_agent`'s `format_advisor_prompt`).
* **Files**: uploads hold an `UploadSlot` (`Busy`/`Ready(ActiveUpload)`); idle reaping and the
  concurrency cap live in `files.rs`; final SHA-256/size and atomic rename are mandatory. Reads
  are chunked and downloads hashed; writes check offsets.
* **Tasks**: `ActiveTaskEntry` carries `cancel_tx`, `session_id`, and the task's `ScopeSet`; the
  running-task journal is updated on start/finish and cleared after the server accepts an
  interrupted-task report. A task runs a ticketed ACP session in its cwd, emits `fleet/event` and `fleet/agents` (live agent tree, every 2 s on change, else every 15 s),
  forwards `fleet/permission_request` and reports `fleet/task_done`; resumed history over 40 entries
  or 48k chars is `/compact`ed (Claude, 60 s).
* **Confined tasks** (`RunTaskParams.confined`): `check_confined_task` refuses them without a
  `subdir` or bwrap; `build_task_scope` marks the `ScopeSet` confined, `task_workspace` forces
  `allow_outside=false`, scope grants are ignored (logged), `restrict_task_tools` keeps only
  `CORE_WORKSPACE_TOOLS` and subagents/advisor are off.
* **User memory** (`user_memory.rs`): `execute_fleet_task` wraps the task so the memory turn is
  finished on every outcome before `fleet/task_done` (`Drop` finishes it on a thread). Turns on one
  directory are serialized. `begin_turn` scaffolds `memory/`, `artifacts/`, `skills/` without
  overwriting and commits outside edits; `finish_turn` restores files whose committed version has
  `locked: true` frontmatter, then commits. A `turn-open` marker makes the next turn restore locks
  before snapshotting after a crash. Only `memory/` is versioned (1 MiB/file, 2000 files, 32 MiB,
  depth 8; nested `.git` skipped). The tree is agent-writable, so access walks with `openat` +
  `O_NOFOLLOW` (only singly linked regular files), and the bare repo
  (`<data>/worker/user-memory/<sha256(cwd)>.git`) is fed by `git fast-import` with a cleared
  environment. New sessions get `INDEX.md` + `core/*.md` prepended to the prompt as redacted,
  escaped `<data source="user-memory">` (16 KiB/file, 48 KiB total). Memory failures are logged
  (reasons and names, never contents) and never fail the turn.
* **Bug reports**: the sink exists only with `RunTaskParams.bug_report_enabled` and is inherited by
  the task's subagents; it sends `(task_id, ticket)` for the server to derive the project. 15 s
  timeout, pending calls fail on disconnect, report text is never logged.
* **Tunnels/shells**: cancellation is a `watch` sender; PTY output uses credit windows and a replay
  ring so `shell/attach` can resume after `shell/detach`. Tunnels connect only to
  `127.0.0.1:<port>`, with credit windows and access-log records.
* New `mod` declarations must be added **after** `macro_rules! wlog` in `worker.rs` so child modules
  can use `wlog!`.
* ACP-only modules (`escalation`, `tg_relay`, `knowledge_relay`, `bug_relay`, and task/session
  handlers) must stay behind `#[cfg(feature = "acp")]` (`user_memory` also
  `target_os = "linux"`); shell code behind `#[cfg(all(unix, feature = "shell-pty"))]`.
