<!-- synced_at: 970cefe -->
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
`ERR_INVALID_PARAMS` "not supported by worker-lite".

## Module roles
| Module | Internal role |
|---|---|
| `connection.rs` | `run_worker` loop, `run_worker_connection`, hello/auth/welcome, `WorkerCaps`, heartbeat watchdog, backoff, managed reload, pending-update recovery |
| `control.rs` | configure/inventory/health snapshots, `/control` drain-undrain-shutdown-restart, logs/processes/kill, self-update and OS-update handlers |
| `exec.rs` | `harness/tool_call`, remote exec approval, `fleet/exec_stream` credit/output pump, `fleet/exec_cancel` |
| `files.rs` | `files/list|stat|read`, chunked `files/write`, offset/hash/atomic-rename validation, upload slots |
| `fleet_task.rs` | `fleet/run_task`/`fleet/cancel`, ticket validation, subdir, resume compaction, pushed-skill index, `execute_fleet_task` |
| `sessions.rs` | `sessions/list|history` with cwd confinement, redaction and size budgets |
| `scope.rs` | `resolve_subdir`, `task_permission`, `--max-project-escape`, L2 `scope/grant`, scope leases/audit, protected paths |
| `policy_gate.rs` | `PolicyHost`, `LeaseState`, audit chain, path/capability/named-action gates, signed policy swaps, lease sweep/forced close |
| `tunnel.rs` | allowlist + consent + KVKK + access log, loopback-only connect, credit flow, idle/lifetime limits |
| `pty_shell.rs` | `shell/open|attach|close` handlers, PTY session I/O, credit window, replay ring, detach/reattach |
| `managed.rs` | `ManagedWorkerSettings`, permission clamping, 0600 persistence, `advertised_tools` |
| `state.rs` | `WorkerLog` ring, `RunningTaskStore` journal, state/default-path helpers |
| `escalation.rs` (acp) | `FleetEscalator`: root decider; tool/scope escalations become `fleet/permission_request`, never above the local ceiling |
| `tg_relay.rs`, `knowledge_relay.rs` (acp) | bind tool calls to opaque server refs and relay replies |

## Runtime state & lock model
`WorkerRuntime` holds: `guard: WorkspaceGuard`; `permission: Arc<tokio::RwLock<PermissionMode>>`
(shared with the ACP `CallbackHandler` so `worker/configure` is live); `managed:
Arc<std::sync::RwLock<ManagedWorkerSettings>>`; `lease_state: std::sync::Mutex<LeaseState>`;
`active_tasks`/`active_execs`/`active_shells`/`active_uploads`: `tokio::Mutex<HashMap<…>>`;
`tunnels: TunnelTable`; `running_tasks: RunningTaskStore`; policy/scope/desktop hosts.

* The **lease lock** serializes grants and signed policy updates; policy updates clear leases and
  running work while holding it. Expired leases are swept once per second (`sweep_leases`) when a
  policy host exists.
* Keep `active_*` table locks short: clone the entry out, release, then await on channels. All
  `watch`/`mpsc` senders are cancellation/credit plumbing, not shared state.
* Std mutexes go through `harness_core::sync::lock_or_recover`; the log ring and running-task
  journal are the only persisted runtime state (0600 + atomic rename).

## Data flows / gotchas
* **Exec**: one `ActiveExecEntry` per `exec_id`; output becomes `fleet/exec_out` chunks (or `gap`),
  cancellation signals a `watch` sender, lease deadlines clamp `timeout_ms`.
* **Files**: uploads hold an `UploadSlot` (`Busy`/`Ready(ActiveUpload)`); idle reaping and the
  concurrency cap live in `files.rs`; final SHA-256/size and atomic rename are mandatory.
* **Tasks**: `ActiveTaskEntry` carries `cancel_tx`, `session_id`, and the task's `ScopeSet`; the
  running-task journal is updated on start/finish and cleared after the server accepts an
  interrupted-task report.
* **Tunnels/shells**: cancellation is a `watch` sender; PTY output uses credit windows and a replay
  ring so `shell/attach` can resume after `shell/detach`.
* New `mod` declarations must be added **after** `macro_rules! wlog` in `worker.rs` so child modules
  can use `wlog!`.
* ACP-only modules (`escalation`, `tg_relay`, `knowledge_relay`, and task/session handlers) must stay
  behind `#[cfg(feature = "acp")]`; shell code behind `#[cfg(all(unix, feature = "shell-pty"))]`.
