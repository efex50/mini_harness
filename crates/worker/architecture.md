# worker crate architecture

## 1. Purpose & role in the workspace

`crates/worker` is the **fleet worker daemon** library plus the `worker` binary. It connects
outbound to the fleet server, authenticates, and exposes the machine to the fleet control plane:
remote exec, file access, health/inventory, log/process introspection, optional ACP agent tasks,
optional interactive PTY shells, port-forward tunnels, signed policy/self-update.

It is a workspace member and is consumed three ways:

* `worker` binary (`src/main.rs`, `required-features = ["acp"]`) — full worker.
* `crates/worker-lite` depends on it with `default-features = false`; the `worker-lite` binary
  reuses `worker::cli`, `worker::fleet::worker::run_worker` and the admin subcommands without
  ACP or PTY support.
* The root `mini_harness` package has `worker = ["dep:worker", "worker/acp"]` and
  `shell-pty = ["worker", "worker/shell-pty"]`, so the main binary can embed the full worker.

The crate description states the role: *"Fleet worker daemon (exec, files, health, inventory;
optional ACP tasks and PTY shells)"*.

### Feature flags (Cargo.toml)

| Feature | Definition | Effect in code |
|---|---|---|
| `default` | `["acp", "shell-pty"]` | Full worker build |
| `acp` | `["dep:harness-agent"]` | Enables `harness-agent`; `lib.rs` re-exports `harness_agent::{acp, config, history, tools}`; gates `fleet/run_task`, `sessions/*`, ACP callbacks and the `worker` bin |
| `shell-pty` | `[]` (no deps; Unix-only code) | Gates `fleet::pty`, `shell/open`, `shell/attach`, `shell/resize`, `shell/input`, `shell/ack`, `shell/detach`, `shell/close` and the shell-pty capability |

Without `acp` the crate re-exports `harness_core::tools` instead, advertises no
`subagent`/`fleet` tools, and answers `sessions/list`, `sessions/history`,
`fleet/run_task` with "not supported by worker-lite". Without `shell-pty` (or off Unix)
`shell/open` answers "remote shell is disabled".

`lib.rs` also has `#![cfg_attr(not(feature = "acp"), allow(dead_code))]` for shared plumbing
unused by worker-lite.

## 2. Dependencies & feature gates

Workspace dependencies: `harness-core` (fleet protocol, health, identity, policy, leases, KVKK,
update, TLS, RPC, tools, inventory types), optional `harness-agent` (`acp` feature), `anyhow`,
`clap`, `ring` (SHA-256 / Ed25519 helpers), `serde`, `serde_json`, `tokio`.

Target-specific: `libc` on `cfg(unix)` (PTY, terminal consent, process-group kill).
Dev: `tempfile`.

Everything the worker needs on the wire, plus identity/signing, lives in `harness_core`;
the worker crate contributes the daemon loop, dispatch, local enforcement, deployment helpers
and the update/rollback state machine.

## 3. Module map

| Module / file | Responsibility |
|---|---|
| `src/lib.rs` | Public module list; conditionally re-exports `harness-agent` (`acp`, `config`, `history`, `tools`) or `harness_core::tools`; always re-exports `inventory_detail`, `kvkk`, `permission`, `rpc`, `tls`. |
| `src/main.rs` | `worker` binary: clap parsing, subcommand dispatch, calls `run_worker`, shuts down the ACP subagent pool on exit, propagates non-zero exit codes. |
| `src/cli.rs` | Shared `WorkerArgs` for `worker` and `worker-lite`: server/token/activation-token(-file), managed mode + max permission, policy file/keys dir, audit/running-task files, update keys / `--no-self-update`, identity, TLS, permission mode, workspace/cwd, tool allowlist, prompt, limits (tasks, inflight, task seconds, approval timeout, history), remote control/shell/upload, shell limits, port-forward allowlist, desktop consent/KVKK/access-log paths. `into_config()` builds `WorkerConfig`; `normalize_server_addr()` defaults port 7878 (IPv4/IPv6/UNC forms); `print_access_log()` renders/verifies the KVKK access log; UTC formatter. |
| `src/desktop_consent.rs` | R4 consent/indicator/notifications: `DesktopConsentGate`, `ConsentDecision` (approved/unattended/denied/timeout), hook command built with `MH_*` env vars only (`request`, `session_start`, `session_end`), terminal fallback prompt, requester sanitization, `END_SESSION_EXIT_CODE`. |
| `src/install.rs` | U4 one-command install: pure systemd unit builder (restart policy, hardening, state dir, TLS, profile flags), source selection (`worker-lite` when present), binary copy 0755, activation token file 0600, unit 0644, uninstall, post-install steps, dry-run. |
| `src/inventory.rs` | R7 detailed inventory collector (blocking): Linux `/proc`, `/sys`, `/etc/os-release`, dpkg/rpm, `who`, admin groups; bounded helper execution (20 s timeout, 4 MiB cap, no shell); parsers; `sanitize()` and content hash. |
| `src/policy_cli.rs` | Offline admin helpers: `policy-keygen` (Ed25519 pkcs8 0600 + public key) and `policy-sign` (signed `PolicyEnvelope` for `worker/policy_update`). |
| `src/update.rs` | F8/R9 self-update state machine: pending marker, artifact staging/install with `.new`/`.old` renames, commit/rollback/recovery, artifact byte readers (b64/path/`file://`; HTTP refused), OS package-manager update detection and parsing with a 120 s timeout. |
| `src/platform/mod.rs` | Cross-platform primitives: `OsKind`/`current_os`, `os_info`, `PermissionState`, `ServiceStart`, platform-neutral `ServiceConfig`, `native` alias to the host implementation. |
| `src/platform/linux.rs` | systemd wrapper: unit through `install::build_systemd_unit`, atomic unit-file write, `systemctl daemon-reload/enable/disable` argv, best-effort `run_install`. |
| `src/platform/macos.rs` | launchd plist builder/writer, `launchctl bootstrap/bootout` argv, TCC service/pane mapping, `sqlite3` TCC query, Screen Recording / Accessibility probes (CoreGraphics/ApplicationServices FFI, macOS only). |
| `src/platform/windows.rs` | `sc.exe` install/uninstall scripts (LocalService + restart actions + `icacls`), PowerShell argv / encoded command, Windows path normalization and component-wise workspace confinement (UNC, drive, `..`, ADS, reserved names, trailing dot/space). |
| `src/fleet/mod.rs` | Re-exports `harness_core::fleet::*`; declares `pty` under `all(unix, feature = "shell-pty")` and `worker`. |
| `src/fleet/pty.rs` | PTY process for remote interactive shells: `openpty`, non-blocking master, `setsid`+`TIOCSCTTY` in `pre_exec`, read/write/resize, session-wide SIGKILL sweep, drop cleanup. Uses `build_interactive_shell_command` so the shell inherits workspace/bwrap policy. |
| `src/fleet/worker.rs` | Module root: `WorkerConfig`, `WorkerRuntime`, `wlog!` macro, `handle_request` JSON-RPC dispatch; declares the `fleet/worker/` submodules below and their re-exports. |
| `src/fleet/worker/connection.rs` | `run_worker` loop (reconnect/backoff, managed reload), `run_worker_connection` (hello/auth/welcome), `WorkerCaps` advertisement, heartbeat watchdog. |
| `src/fleet/worker/control.rs` | `worker/configure`, `worker/inventory_collect`, health snapshot, `worker/control` (drain/undrain/shutdown/restart), `worker/logs`, `worker/processes`, `worker/kill`, self-update and OS-update handlers. |
| `src/fleet/worker/escalation.rs` | `acp` only. `FleetEscalator`: root decider for a fleet task; tool and scope escalations go to the server as `fleet/permission_request`, never above the local ceiling. |
| `src/fleet/worker/exec.rs` | `harness/tool_call` (`handle_tool_call`), core tool execution, remote exec approval, `fleet/exec_stream` and `fleet/exec_cancel`. |
| `src/fleet/worker/files.rs` | `files/list`, `files/stat`, `files/read`, `files/write` (chunked upload) and their blocking helpers, with `WorkspaceGuard` checks. |
| `src/fleet/worker/fleet_task.rs` | `fleet/run_task` and `fleet/cancel` (`acp`): subdir resolution, resume compaction, pushed-skill index, `execute_fleet_task`, remote permission prompts. |
| `src/fleet/worker/managed.rs` | `ManagedWorkerSettings`, clamping to permission ceilings, 0600 persistence, `advertised_tools`, installed backends. |
| `src/fleet/worker/pty_shell.rs` | `shell/open`, `shell/attach`, `shell/close` handlers and PTY session I/O (`run_pty_shell`, credit window, replay ring). |
| `src/fleet/worker/scope.rs` | Project scoping: `resolve_subdir`, per-task permission ceiling (`task_permission`), `--max-project-escape` ceiling, L2 scope grants (`scope/grant`), scope leases and scope audit. |
| `src/fleet/worker/sessions.rs` | `sessions/list` and `sessions/history` (`acp`): worker-cwd confinement, redaction, size budgets. |
| `src/fleet/worker/state.rs` | Worker log ring (`WorkerLog`), running-task journal (`RunningTaskStore`), state and default-path helpers. |
| `src/fleet/worker/tg_relay.rs` | `acp` only. Telegram reply relay: binds `telegram_reply` tool calls on a worker task to an opaque `OriginRef` and forwards replies to the server. |
| `src/fleet/worker/tests.rs` | Worker test suite (38 tests), driven through a `tokio::io::duplex` peer `RpcClient`. |
| `src/fleet/worker/policy_gate.rs` | Local policy (G14) and lease (G15) enforcement: `PolicyHost`, protected files, audit chain, path/capability gates, named actions, signed policy updates, lease grant/revoke/expiry sweep and forced close of running work. |
| `src/fleet/worker/tunnel.rs` | R1/F21 port forwarding and R4/R12 desktop host: allowlist check, consent gate, loopback-only connect, credit-based data flow, idle/lifetime limits, access-log records. |

Note: `platform::{linux,macos,windows}` are reusable, mostly pure builders/parsers. The
`install` CLI path currently builds a **systemd** unit; the macOS/Windows modules are not wired
into `install.rs` and are compiled/tested on every host.

## 4. Connection lifecycle, RPC dispatch & data flows

### Lifecycle (`run_worker` / `run_worker_connection`)

1. Validate worker id; if `--managed`, load and apply `worker-managed.json`; build
   `WorkspaceGuard`; generate a per-process nonce; load the local policy host (fatal on an
   invalid policy or `--policy-keys-dir` without `--policy-file`).
2. Recover any pending self-update marker. `AwaitingCommit` arms a 90 s health deadline;
   `RolledBack`/errors are logged.
3. Load KVKK policy/consent host, purge the access log, start a 24 h retention purge task, and
   install SIGINT/SIGTERM handling (second signal exits 130).
4. Loop: reload managed settings, run one connection, back off on failure
   (`backoff_delay`, capped at 60 s; a connection healthy for ≥60 s resets the attempt count).
   Fatal errors/exit codes stop the loop; a drained shutdown exits 0.
5. Per connection: TLS/TCP `connect_stream` → send `worker_hello` with protocol version,
   nonce, version/OS/arch/hostname/cwd/tags/permission and `WorkerCaps`.
   Authentication paths:
   * saved Ed25519 credential (sign challenge, optionally rotate to a new key),
   * activation token (generate keypair, `__activate__` signature, save credential, delete
     token file),
   * legacy shared token (`--token`) without identity,
   * `--reactivate` ignores the existing credential; `--rotate-key` without identity is fatal.
6. Handle `welcome`: `unauthorized` and invalid-hello/proto errors are fatal; id conflict,
   frozen, pending approval and generic handshake rejections retry with backoff. On success,
   remove the activation-token file and commit a pending update.
7. Start `RpcClient` (4 MiB frame limit), create `WorkerRuntime`, report
   `worker/interrupted_tasks` from the journal, then select over requests, notifications,
   heartbeat watchdog (3× server heartbeat, min 15 s), remote exit code and shutdown signal.
8. On exit: stop new work, drop all leases, cancel tunnels/tasks/execs/shells/uploads, send
   `worker/goodbye` when requested, drain with a short grace period, then reconnect/shutdown.

Capabilities advertised: tools (feature/allowlist filtered), prompt (`acp` + `allow_prompt`),
max tasks/inflight, remote control, exec stream, shell PTY/reattach, introspection, remote
approval (effective mode `ask`), sessions (acp + history), files, upload, Ed25519 auth,
configure (managed). `subdir` is always advertised; `scope` and `skills` only with `acp`.

### Dispatch

`handle_request` first runs `policy_gate` (deny-by-default when `--policy-file` is set),
then matches the JSON-RPC method:

| Method | Handler | Main gate |
|---|---|---|
| `ping` | health snapshot/pong | none (updates watchdog) |
| `worker/control` | drain/undrain/shutdown/restart | `allow_remote_control` |
| `worker/action` | named policy actions | policy + optional lease + ask approval |
| `worker/policy_update` | signed policy swap | envelope signature, serial, worker id, key dir |
| `worker/lease_grant` / `lease_revoke` / `task_ended` | lease lifecycle | policy required |
| `worker/configure` | managed runtime settings | `--managed`, local ceiling, policy ceiling |
| `scope/grant` | L2 project scope grant | `--max-project-escape` ceiling, scope audit chain |
| `worker/inventory_collect` | inventory (hash short-circuit) | policy allowlist |
| `worker/logs` / `processes` / `kill` | introspection | none beyond policy gate; shell kill needs remote shell |
| `worker/self_update` | signed self-update | `allow_self_update` (not in the policy allowlist) |
| `worker/os_updates` | OS package update status | policy gate only |
| `sessions/list` / `sessions/history` | history read (acp) | cwd confinement, redaction, size budgets |
| `files/list`, `files/stat`, `files/read` | workspace file read | tool allowlist, workspace guard, policy |
| `files/write` | chunked upload | `allow_remote_upload`, `edit` allowlist, not plan mode, policy |
| `harness/tool_call` | harness tools | allowlist, permission mode, policy, ask approval for shell |
| `fleet/run_task` | ACP agent task (acp) | `allow_prompt`, max tasks, leases, ticket, `subdir` confinement, pushed skills |
| `fleet/cancel`, `fleet/exec_cancel` | cancellation | none |
| `fleet/exec_stream` | streamed shell | shell allowlist, `auto-all` or ask approval |
| `tunnel/open` | port forward | `--allow-port-forward`, consent/KVKK (policy forbids tunnels) |
| `shell/open`, `shell/attach`, `shell/close` | PTY session | `allow_remote_shell`, Unix + shell-pty |

Notifications handled separately: `tunnel/data|credit|close` and, with shell-pty,
`shell/input|resize|ack|detach`. Unknown methods return `method not found`.

### Diagram

```
                       fleet server
                            │  JSON-lines over TCP/TLS (harness_core::rpc)
                            ▼
   run_worker ──► run_worker_connection ──► RpcClient
        │                                      │ req_rx            ┌──────────────┐
        │                                      ├──────────────────►│ handle_request│
        │                                      │                   └──────┬───────┘
        │                                      │                          ▼
        │                                      │                   policy_gate (deny by default,
        │                                      │                   paths/leases/actions)
        │                                      │                          │
        │                                      │        ┌─────────────────┼───────────────────┐
        │                                      │        ▼                 ▼                   ▼
        │                                      │   files/*          exec_stream          run_task (acp)
        │                                      │   WorkspaceGuard   run_shell_streaming  AcpSession
        │                                      │   spawn_blocking   │                    │
        │                                      │        │           notify fleet/exec_out  notify fleet/event
        │                                      │        │           + reply              + fleet/task_done
        │                                      │        ▼
        │                                      │   shell/* ──► PtyProcess ── notify shell/output, shell/exit
        │                                      │   tunnel/open ──► 127.0.0.1:<port> ── tunnel/data, tunnel/credit
        │                                      │   self_update ──► update::{stage,install}
        │                                      │   configure/policy/lease/inventory/logs/...
        │                                      │
        │                                      └── notify/response ◄── worker/*
        │
        └── heartbeat watchdog, backoff, signals, managed reload, pending-update recovery
```

### Important data flows

* **Exec stream**: per-`exec_id` entry → combined stdout/stderr chunks base64 in
  `fleet/exec_out` notifications (or `gap`) → final reply with status/exit/summary/sandbox/
  bytes/chunk count. Cancellation signals the watch channel; output size and command time are
  capped; lease deadlines clamp `timeout_ms`.
* **Files**: reads are chunked/seeked and capped; downloads/stat hash the content; writes are
  chunked with offset validation, concurrent-upload cap, idle reaping, mandatory final SHA-256
  and size check, temp file + atomic rename.
* **Agent task** (`acp`): ticket-based remote ACP session in the worker cwd; events are
  sequenced into `fleet/event`; remote permission prompts become
  `fleet/permission_request`; completion reports `fleet/task_done` with usage; the running-task
  journal survives crashes and is reported on the next connection.
* **Resumed sessions** (`acp`): a resumed history above 40 entries or 48,000 chars is compacted
  with `/compact` before the task prompt (Claude backends, 60 s timeout). Failures are logged and
  the task continues; other backends keep the bounded replay.
* **Tunnels**: server sends data/credit/close; worker connects only to `127.0.0.1:port`,
  enforces credit windows/limits, and writes access-log start/end/reject records.

## 5. Security, local policy, leases, desktop consent/KVKK & self-update

### Workspace, permission and tool limits
`WorkspaceGuard` confines relative paths to `--cwd`; `--allow-outside-workspace` is explicit.
Symlinks are rejected on write targets, parent traversal is rejected by the guard. Permission
modes: `auto-read`, `plan`, `ask`, `auto-all`. Read-only tools are allowed broadly; write/
shell tools follow the mode. In `ask`, exec/shell requires a remote
`fleet/permission_request`; anything but an explicit `allow` (or a timeout/transport failure)
denies, and remote approvals never select `allow_always`. `--allow-tools` is a hard allowlist
for tool names and for shell/exec/file operations.

### Local policy (G14) and leases (G15)
`--policy-file` makes the gate deny-by-default: only the listed methods are reachable, paths
must satisfy `[paths]` read/write rules, and capabilities (`allow_free_exec`,
`allow_free_shell`, `allow_free_files`, per-action capabilities) must be granted. The policy's
own file, public keys, audit log, identity, activation-token file and managed config are
"protected" and never exposed through file RPCs or action arguments. Recursive `ls`/`search`
requires free file access with no deny rules and no protected path in scope.

Signed policy updates (`worker/policy_update`) are verified against `<key_id>.pub` files in
`--policy-keys-dir`, must target this worker, carry a higher serial and be unexpired; the new
policy is checked for executables, written atomically 0600, activated under the lease lock, and
all leases/running work are stopped. `worker policy-keygen` / `policy-sign` are the offline
counterparts.

Leases are `TaskLease` values verified with the policy's lease keys and `max_lease_ttl_secs`.
Scoped (v2, `MHLEASEv2` signing domain) leases carry a path `scope` and always need a trusted signature;
they are in-memory per connection and track capabilities/uses/deadlines. Grants are audited;
expired leases are swept every second; revoke/task-ended/disconnect/policy-update close the
corresponding shell, exec or task. Leased exec/shell/action timeouts are clamped to the lease
deadline.

### Project scope (subdir), scope grants and pushed skills
`subdir` on `fleet/run_task` is resolved by `scope::resolve_subdir` through `WorkspaceGuard`: it must
be relative, contain no `..`, stay inside the worker root and be a directory; otherwise the task
fails with `invalid subdir`. Subdir tasks spawn subagents only with `--allow-task-subagents`, and
get `auto-all` only with `--allow-project-auto-all`. `--max-project-escape` sets the local ceiling for
L2 scope grants; admitted grants go to the scope audit chain and are revoked with their lease.
Server-pushed skills are indexed in memory for that task only (at most 32 skills and 64 KiB,
hash-verified). Nothing is written to disk and host `user:` skills are never loaded.

### Audit and KVKK access log
When a policy is active, a hash-chained audit log (`worker-audit.jsonl` by default) records
policy applied/rejected, lease grant/use/denial/revoke/expiry, action start/finish and tunnel
open/close. Failure to write it denies the corresponding policy-gated operation. The
employee-viewable access log (`access.jsonl`) records tunnel/session start/end/rejections with
requester, port, consent, duration, recording flag and detail; `worker access-log` prints it and
warns on a broken chain.
Tunnel session start fails closed if the access entry cannot be written. Retention days are
purged at startup and daily.

### Desktop consent and KVKK policy
Consent is decided by the worker, not the server. Non-desktop ports are "not_required";
desktop ports (5900/3389) require the gate: `--allow-unattended-desktop` (local flag only) or
a configured `--desktop-consent-cmd` hook (details passed only via `MH_*` environment,
secrets stripped; exit 0 = allow for `request`) or an interactive terminal prompt (y/yes/e/
evet); headless denial is the fallback. The hook also serves as the on-screen indicator
(`session_start`, `END_SESSION_EXIT_CODE` ends the session) and `session_end` notification.
KVKK policy JSON supplies disclosure notice, retention, `require_consent`, and
`recording_enabled`; `require_consent=false` is refused unless the local unattended flag is
also set, and recording is only accepted for desktop ports with recording enabled.

### Remote upload safety
Uploads require explicit opt-in, the `edit` tool allowance and a non-plan mode. The writer
rejects symlinks, directories, non-regular targets and path escapes, enforces chunk, total and
concurrency limits, validates offsets and the final SHA-256, writes a 0600 temp file next to
the target, syncs, applies the requested/preserved mode, and atomically renames.

### Managed configuration
`--managed` lets the server call `worker/configure` at runtime. Settings (permission,
remote shell/upload/control, max tasks, tags) are validated, clamped to `--max-permission`
and the local policy ceiling, persisted atomically at 0600, reloaded before reconnects, and
applied live (the shared permission lock also affects the ACP handler). A managed worker
without a managed-config file refuses configuration.

### Self-update and OS updates
`--no-self-update` disables the RPC; otherwise the signed manifest (Ed25519 over the exact
manifest bytes, version/target/channel, expiry) is verified with `--update-pubkey` keys or the
compiled-in set. Artifact bytes (base64, local path or `file://`; HTTP is refused) must match
the manifest size/SHA-256 and stay under 256 MiB. The binary is staged as `<exe>.new`, the old
one renamed to `<exe>.old`, the new one renamed into place, and `update_pending.json` (0600)
is written. On startup the first attempt waits for a healthy authenticated connection, which
commits (removes backup/marker); a second unsuccessful start, or no healthy connection within
90 s, rolls back and exits 75 so the supervisor restarts the old binary. Optional
`restart` exits with the worker restart code. `worker/os_updates` detects apt/dnf/
softwareupdate/Windows Update, runs bounded commands with a 120 s timeout, and reports counts/
errors without failing the RPC.

## 6. Testing

The crate has **68** `#[test]` / `#[tokio::test]` functions:

* `fleet/worker/tests.rs` (38) and `fleet/worker/scope.rs` (2): running-task journal, default paths, tunnel allowlist and desktop
  consent, exec stream/permissions/allowlist, control drain/undrain/exit codes, workspace
  traversal guard, injected cwd/allow-outside handling, unknown method, remote shell opt-in/
  limits/credit/detach, log ring, introspection (logs/processes/kill), remote permission
  selection, sessions list/history (cwd, redaction, budgets), files security, uploads
  (checksum/offset/overwrite/mkdir/mode), managed configure (ceiling, 0600 persistence), ask
  approval/timeout, policy deny/lease/path gating, named actions/revocation/disconnect, signed
  policy updates, and "no policy" refusals. Tests use a `tokio::io::duplex` peer `RpcClient`
  (`spawn_test_runtime`) to exercise the real dispatch path, plus `tempfile` workspaces.
* `update.rs` (5): stage/install/commit/rollback sequence, second unhealthy start rollback,
  size/hash rejection, artifact readers, apt/dnf/softwareupdate/Windows parsing.
* `platform/{linux,macos,windows}` (9): Linux unit/argv/temp-file install; macOS
  plist/TCC/launchctl; Windows service script, PowerShell encoding and path-confinement traps.
  These run on Linux because the builders/parsers are pure.
* `install.rs` (3): unit hardening/secret-file invariants, full profile flags, temp-dir
  install/uninstall and dry-run.
* `fleet/pty.rs` (3): interactive shell + resize + process-group kill, cleared environment,
  confined PTY uses bwrap or fails closed.
* `desktop_consent.rs` (3): deny/allow/timeout decisions, unattended opt-in, sanitization.
* `inventory.rs` (2): parsers and hashed document.
* `cli.rs` (2) and `platform/mod.rs` (1): UTC formatting, host detection/os info.

Feature-gated tests naturally drop out for `worker-lite`; workspace-level integration tests
(`e2e_fleet`, `e2e_tunnels`, etc., gated on the root `worker`/`server`/`client` features)
exercise the crate end-to-end from outside.
