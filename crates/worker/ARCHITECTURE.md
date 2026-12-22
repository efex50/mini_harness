<!-- synced_at: 023f97c -->
# worker crate architecture

## Purpose & boundaries
`crates/worker` is the **fleet worker daemon** library plus the `worker` binary. It dials out to
the fleet server and exposes the machine: remote exec, files, health/inventory, introspection,
optional ACP agent tasks, optional PTY shells, port-forward tunnels, signed policy/self-update.

Consumers: the `worker` bin (`src/main.rs`, `required-features=["acp"]`); `crates/worker-lite`
with `default-features=false` (reuses `worker::cli`, `run_worker`, admin subcommands); root
`mini_harness` via `worker`/`shell-pty`. Wire protocol, identity/signing, policy, leases, KVKK,
TLS, RPC and inventory types live in `harness_core`; the worker adds the daemon loop, dispatch,
local enforcement, deployment helpers and the update/rollback machine.

### Feature flags
| Feature | Definition | Effect |
|---|---|---|
| `default` | `["acp","shell-pty"]` | Full worker |
| `acp` | `["dep:harness-agent"]` | Re-exports `harness_agent::{acp,config,history,tools}`; gates `fleet/run_task`, `sessions/*`, ACP callbacks and the `worker` bin |
| `shell-pty` | `[]` (Unix-only code) | Gates `fleet::pty`, `shell/*` and the shell capability |

Without `acp`: re-exports `harness_core::tools`, no `subagent`/fleet tools, and `sessions/list`,
`sessions/history`, `fleet/run_task` answer "not supported by worker-lite". Without `shell-pty`
(or off Unix): `shell/open` answers "remote shell is disabled". `lib.rs` keeps
`#![cfg_attr(not(feature="acp"), allow(dead_code))]`.

## Module map
| Area | Responsibility |
|---|---|
| `lib.rs` / `main.rs` / `cli.rs` | Modules + re-exports; bin parse/dispatch; `WorkerArgs` → `WorkerConfig` |
| `fleet/mod.rs` / `pty.rs` | `pub use harness_core::fleet::*`; PTY process (`openpty`, `setsid`, resize, SIGKILL) |
| `fleet/worker.rs` | `WorkerConfig`, private `WorkerRuntime`, `wlog!`, `handle_request` dispatch |
| `.../connection.rs` / `control.rs` | Reconnect loop, hello/auth/welcome, caps, heartbeat; configure/health/control/logs/kill/updates |
| `.../exec.rs` / `scoped_tool.rs` / `files.rs` | `harness/tool_call`, `harness/tool_{preflight,call}_v1`, exec stream/cancel; `files/*` with `WorkspaceGuard` |
| `.../fleet_task.rs` / `sessions.rs` | acp tasks (subdir, resume, pushed skills) and session history |
| `.../user_memory.rs` | confined tasks only: memory/artifact scaffold, memory block for new sessions, per-turn git history kept in `<data>/worker/user-memory` (outside the agent-writable directory), restore of `locked: true` files |
| `.../scope.rs` / `policy_gate.rs` | Subdir/per-task/L2 grants; G14 policy + G15 leases + audit |
| `.../tunnel.rs` / `pty_shell.rs` | Port forwarding + consent/access log; shell open/attach/close |
| `.../managed.rs` / `state.rs` | Managed settings; log ring, running-task journal, path helpers |
| `.../tg_relay.rs` / `knowledge_relay.rs` / `bug_relay.rs` / `escalation.rs` | acp-only relays and `FleetEscalator` |
| `desktop_consent.rs` / `install.rs` / `inventory.rs` | Consent hook; install + systemd unit; blocking inventory |
| `policy_cli.rs` / `update.rs` / `platform/*` | Offline keygen/sign; self/OS update; cross-platform builders |

## Lifecycle & dispatch
`run_worker`: validate id → apply managed settings → `WorkspaceGuard` → nonce → load policy host
(fatal on bad policy or keys-dir without policy-file) → recover pending update → load
KVKK/consent, purge access log, daily retention, signals → loop [reload managed, one connection,
backoff (cap 60 s; ≥60 s healthy resets)].

Per connection: connect → `worker_hello` (proto, nonce, host info, permission, `WorkerCaps`) → auth
(saved Ed25519 credential / activation token / legacy `--token` / `--reactivate` / `--rotate-key`)
→ `welcome` (unauthorized/invalid hello/proto fatal; id conflict/frozen/pending retry with
backoff) → `RpcClient` (4 MiB frames), report `worker/interrupted_tasks`, select over requests,
notifications, heartbeat watchdog (3× server heartbeat, min 15 s), exit code and shutdown. On
exit: drop leases, cancel tunnels/tasks/execs/shells/uploads, send `worker/goodbye`, drain.

`handle_request` runs `policy_gate` first (deny-by-default when `--policy-file` is set), then
dispatches the method (matrix in `API.md`). Notifications: `tunnel/data|credit|close` and, with
shell-pty, `shell/input|resize|ack|detach`; unknown methods return `method not found`.

Flows: **exec** streams base64 `fleet/exec_out`/`gap`, cancels via `watch`, clamps leases; **scoped tools** (`harness/tool_{preflight,call}_v1`) confine calls to `project_root`, check/spend leases + `Ask` approvals, and run `execute_workspace_tool`. **Files** read chunked, hash downloads, write atomically with SHA-256/offset checks.
**Tasks** (`acp`) run ticketed ACP in cwd, emit `fleet/event`, forward `fleet/permission_request`, report `fleet/task_done`; history >40 entries / 48k chars `/compact`s (Claude, 60 s). **Tunnels** target `127.0.0.1:<port>` with credits and access logs.

## Security invariants
* `WorkspaceGuard` confines relative paths to `--cwd`; `--allow-outside-workspace` is explicit; symlinks rejected on writes; parent traversal rejected.
* Modes `auto-read`, `plan`, `ask`, `auto-all`; `ask` needs remote `fleet/permission_request` (only explicit `allow` passes, never `allow_always`). `--allow-tools` hard-allows tool/shell/exec/file ops.
* `--policy-file` is deny-by-default (methods, `[paths]`, capabilities); policy/pubkeys/audit/identity/token/managed files are protected. Signed updates verify `<key_id>.pub`, target, higher serial, expiry, check executables, write 0600, swap under lease lock and stop leases/work. In-memory leases verify policy keys/`max_lease_ttl_secs`; v2 (`MHLEASEv2`) path leases require trusted signatures; expired leases sweep every second; revoke/task-end/disconnect/policy-update stop matching work.
* `subdir` must be relative, no `..`, inside the worker root and a directory; tasks get `auto-all`
  only with `--allow-project-auto-all`; pushed skills are in-memory, ≤32 / 64 KiB, hash-verified,
  never written to disk; host `user:` skills never loaded.
* A `confined` task (personal workspaces) needs a `subdir` and bwrap (advertised as
  `WorkerCaps.confined` only when both work). Whatever the flags say it has no outside access, grants,
  `scope_request`, host git, Podman, `subagent` or `fleet`; terminals are refused. Its shells bind
  only system directories and the project (no `.git`-file gitdir, no `~/.cargo`), with an env of
  `PATH`, `HOME`, `LANG`, `TERM`, and never fall back to an unsandboxed shell. Network policy still
  applies. This does not confine the ACP backend process on the server host.
* `files/write` with `subdir` roots its guard at that directory.
* Hash-chained audit log (`worker-audit.jsonl`) and employee access log (`access.jsonl`) record
  policy/lease/action/tunnel and session events; write failure or a missing access entry denies the
  operation (tunnel start fails closed).
* Desktop consent is decided by the worker: desktop ports need `--allow-unattended-desktop`, a
  `--desktop-consent-cmd` hook (details only via stripped `MH_*` env) or a terminal prompt;
  headless denial is the fallback. `require_consent=false` is refused without the local flag.
* Uploads need `--allow-remote-upload`, the `edit` tool and non-plan mode; the writer rejects
  symlinks, directories, non-regular targets and escapes; 0600 temp file + fsync + atomic rename.
* Managed settings are validated, clamped to `--max-permission`/policy ceiling, persisted 0600,
  reloaded before reconnect and applied live (shared permission lock reaches the ACP handler).
* Self-update: signed manifest (Ed25519 over exact bytes, version/target/channel, expiry) checked
  with `--update-pubkey` or compiled-in keys; artifacts from b64/local path/`file://` only (HTTP
  refused), ≤256 MiB, size/SHA-256 verified; renames `.new`→`.old`→target, marker 0600; next start
  commits after a healthy connection, else rolls back and exits 75.

## Decisions & gotchas
* The server can only ask for *less* than local flags/policy allow; the local ceiling wins
  (managed settings, project escape, auto-all, consent). The worker owns consent/KVKK so a
  compromised control plane cannot silently open a desktop session.
* Reconnects are stateless: leases/tunnels are per-connection; only managed config, identity and
  the running-task journal persist.
* New `mod` declarations in `fleet/worker.rs` must come **after** `macro_rules! wlog`.
* `active_tasks`/`active_execs`/`active_shells`/`active_uploads` are async `tokio::Mutex`es; do not
  hold them across an `.await` while re-acquiring the same table. Std mutexes use `lock_or_recover`.
* `worker-lite` builds with `default-features=false`; guard ACP/PTY code with the right `cfg`.
