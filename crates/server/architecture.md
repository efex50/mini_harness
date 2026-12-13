# server crate architecture

## 1. Purpose & role in the workspace

`server` is the workspace's fleet/ACP bridge and admin-panel server. It exposes one TCP listener that multiplexes three protocols (fleet workers, fleet controllers, legacy ACP `connect` clients), a separate HTTP/HTTPS admin listener with an embedded web UI, SSE streams and WebSocket endpoints, and the shared `FleetState` that backs all of them. The crate ships:

- a library (`src/lib.rs`) consumed by the root `mini_harness` binary and workspace integration tests;
- a `server` binary (`src/main.rs`) with the `serve` and `tls-keygen` subcommands.

Typical startup is `server serve` (or `mini_harness serve`). `serve_cli` resolves CLI flags/env, `settings.json`, `serve.toml` and profile defaults, binds the fleet listener and optionally starts the admin listener in the same Tokio runtime.

The crate is an orchestrator, not a worker: apart from its two agents (the web admin assistant in `admin/agent.rs` and the Server Main Agent in `main_agent/`), it does not run agent tools and only relays/authorises operations performed by workers.

## 2. Dependencies & boundaries

Declared in `crates/server/Cargo.toml`:

- workspace crates: `harness-core`, `harness-agent`;
- async/runtime: `tokio`, `futures-util`;
- serialization: `serde`, `serde_json`;
- TLS/crypto: `rustls`, `tokio-rustls`, `rustls-pemfile`, `webpki-roots`, `rcgen`, `ring`;
- CLI: `clap`;
- errors: `anyhow`;
- WebSockets: `tokio-tungstenite`;
- Unix-only: `libc`;
- tests: `tempfile`, `tokio-tungstenite`.

Important boundaries:

- The ACP protocol, fleet protocol types (`fleet/proto`), worker/controller implementations, tool registry and agent configuration live in `harness-agent` / `harness-core`. `server::fleet` re-exports `harness_agent::fleet::*` and extends it with server-only stores and handlers.
- `harness_core::cast` owns the asciicast v2 format; `admin/recording.rs` keeps only server-side storage, retention and the writer task.
- `harness_core::proxy_proto` and `harness_core::tls` provide PROXY-header parsing and TLS plumbing; `harness_core::rpc::RpcClient` provides the JSON-RPC framing used for worker/controller/ACP links.
- The admin UI is compiled into the binary with `include_str!("../../../../web/dist/index.html")`; building the server therefore expects the web bundle at `web/dist/`.
- The crate does not depend on `worker`, `worker-lite` or `client`; those connect to it over the wire.
- `lib.rs` also re-exports `harness_agent::{acp, backends, config, history, mcp, settings, tools}` and `harness_core::{permission, rpc}`, making the server library a convenient façade for tests and the root binary.

## 3. Module map

Every file under `crates/server/src/`:

| Module / file | Responsibility |
|---|---|
| `lib.rs` | Public module tree (`account_health`, `admin`, `fleet`, `main_agent`, `projects`, `provision`, `remote`, `serve_cli`, `telegram`, …); re-exports harness-agent/harness-core modules; declares test-only `listener_tests`. |
| `main.rs` | Clap CLI: `serve` (delegates to `serve_cli::run`) and `tls-keygen` (calls `tls::generate_self_signed_cert`). |
| `profile.rs` | `SecurityProfile` (`dev`, `lan`, `internet`), profile defaults, loopback detection and `check_bind` (loopback/TLS/admin-insecure rules). |
| `tls.rs` | Re-exports `harness_core::tls`; `accept_client` applies PROXY protocol before optional TLS; self-signed certificate generation. |
| `serve_config.rs` | Dependency-free parser for `serve.toml` (flat keys or one `[server]` table; strings, integers, booleans, multiline string arrays, including `remote_use_accounts`, `remote_allow_account_pin` and `account_health_interval_secs`); resolves relative paths against the file. |
| `serve_cli.rs` | `ServeArgs`/`InitArgs`, precedence resolution into `ServePlan` (including `--remote-use-accounts`, `--remote-allow-account-pin` and `--account-health-interval-secs`), startup line, `run`, `serve init`; binds listeners, wires `FleetState`/`AdminCore` and spawns `account_health::run_monitor`. |
| `account_health.rs` | Periodic enabled-account health monitor (`DEFAULT_ACCOUNT_HEALTH_INTERVAL_SECS = 3600`, `0` disables): runs `probe_account_health` 2 min after boot and every interval, evaluates pure state transitions (`evaluate_probes`), logs/audits (`account.health.{logged_out,recovered,login_expiring}`), and sends redacted Telegram Admin alerts via `TelegramHub::notify_text` without mutating accounts. |
| `server_settings.rs` | Runtime-mutable `ServerSettings`, sparse `SettingsPatch` persisted to `settings.json`, validation, profile invariants, security-lowering detection, step-up/persistence. |
| `listener_tests.rs` | Listener-level tests: PROXY v1/v2, fail-closed behaviour, settings/step-up/token HTTP API. |
| `remote.rs` | Main listener and legacy ACP bridge: hello dispatch (`role`/`model`/`reasoning`/`account`/`parent_account`), welcome fields, lazy ACP slots, server-side account routing (`ServerConfig::remote_use_accounts`, `remote_allow_account_pin`, `account_health_interval_secs`), `harness/account` notifications, `remote.account.select` / `remote.account.pin` audit events, agent spawn/restore, client JSON-RPC forwarding, MCP tool proxy, permission blocking, chunked file transfer. |
| `remote_slot.rs` | Per-connection ACP state while no slot is held: stable client session ids, backend mapping, replay transcript, in-flight/agent-request tracking, idle generation. |
| `remote/idle_release_tests.rs` | End-to-end idle-release tests with a real server, a scripted ACP agent and a raw client. |
| `fleet/mod.rs` | Re-exports `harness_agent::fleet::*`; declares server-side fleet stores and exports `AdminCore`. |
| `fleet/server.rs` | `FleetState` (process hub), `WorkerHandle`, `AdminCore` and shared approval/task/exec/shell types; declares the submodules below and re-exports `handle_worker` / `handle_ctl`. |
| `fleet/server/connection.rs` | `handle_worker`: worker handshake, auth modes, registration, heartbeat and cleanup. |
| `fleet/server/ctl.rs` | `handle_ctl`: controller RPC channel. |
| `fleet/server/ctl_ops.rs` | Controller method implementations and per-method token-scope checks. |
| `fleet/server/tasks.rs` | Prompt task lifecycle and worker cancellation. |
| `fleet/server/exec.rs` | Exec streaming and results. |
| `fleet/server/shell.rs` | Remote PTY shell sessions. |
| `fleet/server/approvals.rs` | Remote permission approvals. |
| `fleet/server/admin.rs`, `admin_remote.rs` | `AdminCore` methods: inventory views, worker lifecycle and remote-worker operations. |
| `fleet/server/transport.rs` | Killable stream wrappers and abort handles for worker connections. |
| `fleet/server/tests.rs` | Fleet server tests (39 test functions). |
| `fleet/registry.rs` | Live connection registry (`ConnEntry`, `ConnView`, kinds, events, kill/watch handles) and health-history ring. |
| `fleet/tokens.rs` | `TokenStore`: managed `mht_*` tokens, CLI tokens, roles `worker/client/ctl/admin`, scopes, status, TTLs, activation/enrollment/reactivation, constant-time authentication, persistence. |
| `fleet/audit.rs` | Append-only JSONL audit log, file rotation, in-memory tail ring, query filters, denial coalescing. |
| `fleet/inventory.rs` | Persistent known-worker inventory (`workers.json`): metadata, tags/overrides/notes, approval and identity state, detailed inventory store, CSV export. |
| `fleet/rmm.rs` | `Rmm` bundle (details, jobs, webhooks, usage, groups, SSO, health) and the 3-second background loop for inventory, jobs, usage, expiry and notifications. |
| `fleet/scheduler.rs` | 5-field UTC cron parser/evaluator, deployment jobs (exec/script/package), persistent offline queue, at-most-once delivery ledger. |
| `fleet/webhooks.rs` | Outbound webhook store, HMAC-SHA256 signing, formats (generic/Slack/Discord/ntfy), SSRF policy, retry/backoff and dead-letter ring. |
| `fleet/tunnels.rs` | Server-side tunnel registry and flow control between one consumer (controller or admin WebSocket) and one worker. |
| `fleet/leases.rs` | Ed25519 task-lease signing key and `worker/lease_grant` / `worker/lease_revoke` RPCs. |
| `fleet/runbooks.rs` | Parameterized saved shell commands (`runbooks.json`), placeholder validation and shell quoting. |
| `fleet/task_history.rs` | Persistent task history (`tasks.jsonl`), per-task output files, querying, restart-abort finalisation. |
| `fleet/events.rs` | Internal broadcast `FleetEvent`s (alerts, approvals, enrollments) for decoupled subscribers such as the Telegram bridge. |
| `fleet/usage.rs` | Hourly usage buckets per worker/token (RPCs, exec seconds, bytes, prompt/cache tokens). |
| `fleet/httpc.rs` | Re-export of `harness_core::httpc`: minimal HTTP/1.1 client over rustls with caller-pinned addresses, no redirects, timeout and response cap; used by webhooks and OIDC. |
| `fleet/store_util.rs` | Shared JSON persistence helpers: sibling paths, atomic owner-only (0600) replaces, logged saves. |
| `admin/mod.rs` | Admin module tree; re-exports `AdminServerConfig`, `run_admin_server`, `serve_admin_with_listener`, `ShellRecording`. |
| `admin/api.rs` | Admin HTTP/HTTPS server entry: accept loop, bounds, request dispatch, embedded UI and auth/RBAC/step-up gates; endpoints live in `admin/api/`. |
| `admin/api/routes_access.rs`, `routes_admin.rs`, `routes_jobs.rs`, `routes_workers.rs`, `routes_worker_ops.rs` | Route tables split by area (access/admin, jobs/tasks, workers, worker operations). |
| `admin/api/handlers.rs`, `helpers.rs` | Shared handler logic and request/response helpers. |
| `admin/api/audit.rs` | Audit action naming for routed admin requests. |
| `admin/api/sse.rs` | SSE streams. |
| `admin/api/shell_ws.rs` | Interactive shell PTY WebSocket. |
| `admin/api/tunnel_ws.rs` | Tunnel/VNC/RDP WebSocket relay. |
| `admin/api/tests.rs`, `audit_helper_tests.rs` | Admin API unit tests. |
| `admin/auth.rs` | Admin credentials/sessions: token hash, cookie sessions, CSRF/Origin/Host checks, login and step-up re-auth, rate limits, SSO session creation, principal validity. |
| `admin/http.rs` | Bounded HTTP/1.1 request parser and response writer (security headers, JSON/HTML helpers, SSE framing). |
| `admin/rbac.rs` | Central `(method, path) -> AdminLevel` table, group-scope routing rules, anti-escalation retag rule. |
| `admin/groups.rs` | Persisted `GroupBinding` store (subject, role, required admin tags); bindings scope principals to workers. |
| `admin/oidc.rs` | OIDC Authorization Code + PKCE, discovery, token exchange, claim validation, group-to-role mapping, flow store and device-owner store. |
| `admin/rmm_api.rs` | HTTP handlers for inventory, usage, jobs, groups, webhooks, device owners and OIDC login/callback; R10 scope gate. |
| `admin/agent.rs` | Web admin assistant (`AdminAgent`): ACP child, admin MCP bridge, event ring/broadcast, approvals, token mutation guards and prompt lifecycle; the base the Main Agent composes. |
| `admin/workers.rs` | Per-worker admin console hub: prompt/exec start, bounded event ring and SSE fan-out, cancellation. |
| `admin/bulk.rs` | Bulk exec across a selector with bounded parallelism, per-worker rows/groups, bounded stream history and SSE. |
| `admin/shell.rs` | Single-use shell WebSocket tickets (open/reattach/shadow), dimension clamps and WS upgrade helpers. |
| `admin/vnc.rs` | Single-use tunnel/VNC tickets and binary WebSocket relay; optional RFB screen recording. |
| `admin/rdp.rs` | Optional RDP through a loopback `guacd`; Guacamole instruction framing, handshake, one-shot splice listener. |
| `admin/recording.rs` | Shell recording store: `.cast` files, index, retention/size caps and async writer task. Format types, `CastWriter` and `Utf8ChunkDecoder` come from `harness_core::cast` (the decoder is re-exported). |
| `admin/tools.rs` | JSON schemas for `admin_tokens`, `admin_connections`, `fleet`; `is_admin_mcp_tool` allowlist derived from `ADMIN_TOOL_NAMES` + `MAIN_TOOL_NAMES`; read-only classification; stdio MCP bridge entry point. |
| `admin/main_api.rs` | HTTP handlers for provisioning, projects and Main Agent routes (e.g. `handoffs`). |
| `admin/ratelimit.rs` | Per-token millitoken-bucket rate limiter for authenticated admin API requests. |
| `admin/totp.rs` | Step-up TOTP 2FA (RFC 6238) with replay protection and single-use recovery codes. |
| `projects.rs` | `ProjectRegistry`: which worker directory a Middle Manager owns, plus the human-authored permission and escape policy (`projects.json`). |
| `project_gate.rs` | Per-project policy gate and permission/escape enforcement helpers. |
| `project_naming.rs` | Project slug/naming validation and normalization. |
| `provision.rs` | `ProvisionBroker`: deterministic, secret-blind provisioning; agents request, humans approve, activation secret is minted at claim time (`provision.json`). |
| `bugs/` | Bug report store, policy, autofix orchestration, and GitHub issue sync (`mod.rs`, `store.rs`, `policy.rs`, `autofix.rs`, `github.rs`). |
| `update.rs`, `update/` | Server self-update orchestration (`apply.rs`, `pending.rs`, `swap.rs`, `verify.rs`, `tests.rs`). |
| `main_agent/mod.rs` | `MainAgentHub`, `MainApprovalMode`, Main Agent events and turn lifecycle. |
| `main_agent/workflow.rs` | Executor for `workflow_core` handoffs and design-loop state; completion reports. |
| `main_agent/tools.rs` | Main Agent MCP tools; origins, permissions and escape policies come from the server, never model arguments. |
| `main_agent/project_notes.rs` | Per-project notes storage and injection for Main Agent turns. |
| `main_agent/schedule.rs` | One-shot and recurring Main Agent prompts. |
| `main_agent/skills.rs` | Operator-managed `main:` and `project:` skills. |
| `main_agent/store.rs` | Owner-only, symlink-refusing storage under `<data>/main_agent/`. |
| `knowledge/` | FTS5 project knowledge base (`mod.rs`, `store.rs`, `sanitize.rs`, `chunk.rs`, `bootstrap.rs`): SQLite schema migration, `<data source="knowledge">` framing, `[[slug]]`/structured `wiki_links`, server-derived attribution. |
| `telegram/mod.rs` | Telegram bot runtime and module tree. |
| `telegram/commands.rs` | Single source of truth for slash commands and `setMyCommands` menu. |
| `telegram/dispatch.rs` | Command parsing and handling (`status`, `workers`, `tasks`, `task`, `approvals`, `token(s)`, `cancel`, `mode`, `run`, `exec`, `ask`, `accounts`, `bugs`, `update`, `yolo`, ACL commands). |
| `telegram/accounts.rs`, `bugs_cmd.rs`, `update_cmd.rs`, `yolo_cmd.rs` | Telegram handlers for `/accounts`, `/bugs`, `/update`, and `/yolo`. |
| `telegram/acl.rs`, `acl_cmd.rs`, `acl_target.rs`, `targets.rs`, `agent_approvals.rs`, `relay.rs` | Telegram ACL store & commands (`/channel_token`, `/auth`, `/chats`, `/revoke_chat`, `/allow_user`, `/revoke_user`, `/users`), target resolution, agent approvals, and Middle Manager reply relay. |
| `telegram/project_cmd.rs`, `telegram/projects_cmd.rs`, `telegram/project_route.rs` | `/project` listing & policy toggles (`net`/`podman`/`git`/`timeout`/`allow-outside-workspace`/`allow-all`), `/projects` management & chat-target routing. |
| `telegram/media.rs` | Inbound media: bounded download, private storage, conversion to prompt text or ACP content blocks. |
| `telegram/auth.rs` | Principal resolution; runs before any dispatch. |
| `telegram/client.rs`, `poller.rs`, `ratelimit.rs`, `render.rs`, `session.rs`, `state.rs`, `types.rs`, `notify.rs`, `interact.rs`, `config.rs` | Bot API client, polling, rate limits, HTML rendering, sessions, persisted state, types, notifications, interactive replies and configuration. |
| `telegram/tests.rs` | Telegram tests. |

## 4. Runtime architecture

### 4.1 Listeners

`serve_with_listener` owns the fleet TCP listener (default `127.0.0.1:7878`). Each accepted connection is moved through `tls::accept_client`, which:

1. applies the configured PROXY protocol allowlist/parser before any TLS;
2. performs an optional server TLS handshake with a 10-second timeout;
3. returns the effective client address plus an opaque stream.

The first newline-delimited JSON line is read with a 10-second/64 KiB bound and dispatched by `type`:

| first line | handler | purpose |
|---|---|---|
| `worker_hello` | `handle_worker` | fleet worker registration and control channel |
| `ctl_hello` | `handle_ctl` | controller RPC channel (list/exec/tool/prompt/cancel/files/tunnels) |
| `hello` | `handle_legacy` | legacy ACP `connect` bridge to a local ACP backend |

`serve_cli::run` binds the listener, installs settings on `FleetState`, then starts:

- the fleet listener;
- optionally a private loopback fleet listener when the admin agent's dial address is itself a trusted PROXY source (so the agent does not need to forge a PROXY header);
- the admin listener.

The admin listener is enabled by `--admin-listen` (or generated config); when only a host is given, its default port is 7879. It uses the same TLS certificate/key as the fleet listener. It refuses a non-loopback bind without TLS unless `--admin-insecure` is explicitly set.

### 4.2 Fleet hub (`FleetState` / `AdminCore`)

`FleetState` is the process-wide hub:

- `cfg: FleetServerConfig` plus runtime `settings: SettingsStore`;
- `tokens: TokenStore`, `registry: ConnRegistry`, `audit: AuditLog`;
- persistent stores: inventory, task history, runbooks, RMM bundle, lease key;
- in-memory worker/task/approval/exec/shell maps and the `tunnels` registry;
- a global ACP semaphore (`max_acp`, default 8), connection/task sequence counters and enrollment rate map.

`AdminCore` is a cloneable façade over the same state for admin HTTP handlers and the admin agent. It exposes token operations, connection listing/kick, overview, worker inventory and lifecycle operations, prompts/execs/sessions/logs/files, leases, job delivery and the event subscription.

Worker lifecycle in `handle_worker`:

1. protocol-version check;
2. authentication by mode:
   - **activate**: verify an activation token (finite uses, default 1), Ed25519 challenge/response, redeem the token, register/reactivate the identity, optionally mark pending approval;
   - **ed25519 / rotate**: look up the approved worker identity, verify the stored public key and a signed challenge, support key rotation;
   - **legacy**: shared worker token unless disabled by settings/profile; enrollment tokens bind a worker id once; anti-hijack rejects legacy auth for ids bound to Ed25519 identities;
3. per-IP enrollment/activation rate limiting (profile-dependent), inventory/pending caps, and pending approval refusal before token redemption where possible;
4. conflict handling for duplicate worker ids (same nonce or an unresponsive old connection);
5. registration in the connection registry, `RpcClient` spawn, heartbeat monitor (server `ping`, worker `pong`), notification routing (`fleet/event`, `fleet/exec_out`, `shell/output`, `tunnel/*`, `fleet/task_done`, `worker/interrupted_tasks`, `worker/goodbye`);
6. cleanup on disconnect: remove the worker only if its connection id is current, fail its tasks, drop approvals, close tunnels and shells.

Worker capabilities (`WorkerCaps`) gate prompts, exec streaming, PTY shells, reattach, introspection, remote approvals, sessions, files and upload. Effective tags are server-side admin tags plus worker hello tags after removals/filtering; selectors and token scopes match those effective tags.

`handle_ctl` authenticates a controller token, registers the connection and serves JSON-RPC requests concurrently. Supported methods include `fleet/list`, `fleet/files_*`, `fleet/exec`, `fleet/tool` (fan-out), `fleet/prompt` (exactly one worker), `fleet/cancel`, `fleet/approve`, and `tunnel/open`. Scope checks gate the handlers and the security-relevant operations are audited; a controller disconnect cancels its owned tasks and closes its tunnels.

Prompt tasks acquire a global ACP slot (with a queue timeout), create a task entry with a random ticket and `TaskHandle`, call the worker's `fleet/run_task`, stream events to the caller, and append history. The ticket can later be claimed by the worker's sidecar to take the already-reserved slot. Permission requests from workers become server-side approvals resolved by an operator/controller or timed out. Execs use `fleet/exec_stream` when supported, otherwise fall back to the harness `shell` tool; output is bounded and gaps are reported. PTY shells support open/input/resize/ack/close, detach/reattach, read-only shadow viewers and disconnected-worker cleanup.

### 4.3 Admin HTTP/WS API

`run_admin_server` validates the bind address, builds `AdminAuth`, seeds shell-recording policy from config, and starts `serve_admin_with_listener`. The listener is a hand-written HTTP/1.1 server:

- bounds: 16 KiB headers, 256 KiB body, 64 headers, 10-second read timeout, 256 concurrent connections, 64 unauthenticated connections;
- strict `Host` allowlist and `Origin` checks; cookie-authenticated mutations require `X-MH-CSRF`; responses carry `X-Content-Type-Options`, `Referrer-Policy`, `Cache-Control: no-store`; the UI document gets a per-request CSP nonce;
- public routes: `GET /` (embedded UI), `GET /api/session`, `GET /auth/oidc/login`, `GET /auth/oidc/callback`, `POST /api/login`;
- every other `/api/*` route authenticates via bearer token or `mh_admin` cookie, then applies the central RBAC level and the group-scope gate before dispatch.

Route dispatch is split across `admin/api/routes_*.rs`, with shared logic in `handlers.rs`/`helpers.rs`, SSE in `sse.rs` and WebSockets in `shell_ws.rs`/`tunnel_ws.rs`. Provisioning, project and Main Agent routes are handled by `admin/main_api.rs`.

Major route groups:

- overview/statistics/connections and disconnect;
- tokens: list/presets/create/freeze/unfreeze/revoke/renew, enrollment and worker install/reactivate commands;
- workers: list/patch tags+notes, approve/reject, freeze/unfreeze/revoke identity, configure, control (drain/undrain/shutdown/restart), shell ticket, prompt/exec/cancel, sessions/history/resume/terminate, logs, processes/kill, files list/read/download/upload, copy, leases;
- tasks: query/output/rerun; runbooks CRUD/run; bulk `/api/exec`; approvals;
- tunnels: list/create/delete, VNC/RDP tickets;
- recordings: list/download;
- settings: GET/PATCH with step-up for security-lowering changes;
- admin agent: config, prompt/cancel/reset/approve, stream;
- provisioning, projects and Main Agent routes from `main_api` (e.g. `handoffs`, `main prompt`);
- RMM routes from `rmm_api`: inventory (JSON/CSV), usage, jobs, groups, webhooks, device owners, OIDC SSO.

Streaming endpoints:

- `GET /api/events`: live connection/token/registry events via SSE, with keepalives and periodic credential revalidation;
- `GET /api/agent/stream`: admin-agent events/approvals via SSE;
- `GET /api/workers/:id/stream`: per-worker prompt/exec event ring via SSE;
- `GET /api/exec/:id/stream`: bulk-exec events via SSE;
- `GET /api/workers/:id/shell`: interactive PTY WebSocket after redeeming a single-use ticket;
- `GET /ws/tunnel?t=...`: raw/VNC WebSocket after redeeming a tunnel ticket;
- `GET /ws/rdp?t=...`: RDP WebSocket into `guacd`.

`AdminWorkerHub` and `BulkExecManager` keep bounded in-memory rings/broadcast channels so late SSE clients can catch up without unbounded memory.

### 4.4 Remote ACP slots (`connect` bridge)

A legacy `hello` connection authenticates a client token (or claims a fleet task ticket) and then bridges the client to a local ACP backend process (`resolve_backend_command`). The server starts the agent in a neutral temporary directory keyed by workspace/worker scope, injects an MCP proxy server for harness tools, and forwards JSON-RPC both ways.

Key behaviour:

- **Lazy slots**: an interactive client does not take an ACP slot until it sends a request. `SlotState` moves `Idle -> Acquiring -> Active -> Releasing -> Idle`; requests are buffered (up to 256 messages) while acquiring, and requests beyond that get a `busy` error.
- **Global capacity**: acquisition takes from `FleetState`'s `max_acp` semaphore with a 30-second wait; failure is reported as `busy`. Fleet task tickets can already own a permit.
- **Idle release**: default 300 seconds; zero disables. A slot is released only when no client request, agent request/permission, or bridge call is outstanding. The process is killed and the permit freed; the client connection stays open.
- **Session continuity**: `remote_slot::ConnState` keeps client-visible session ids stable and maps them to the current backend session ids. On re-acquire it re-initialises the agent, tries `session/load` when advertised, otherwise creates a new session and injects a bounded previous-conversation replay; it also reapplies recorded `session/set_*` settings.
- **Tool bridge**: `session/new|load` params get the neutral cwd and the MCP proxy server; client-supplied `_meta` is sanitised. When `allow_agent_tools` is false, non-harness built-in tool permission requests are intercepted and forced to a reject/cancel outcome.
- **File transfer**: `remote/file_transfer_*` requests are handled by the bridge itself (never consume an ACP slot), confined with `WorkspaceGuard`, limited to 32 MiB and 128 KiB chunks, SHA-256 verified, written to a `.part` file and published with fsync + rename.
- **No slot for notifications**: heartbeats are answered directly; notifications are dropped when no agent is active.

### 4.5 Tunnels (TCP / VNC / RDP)

`fleet/tunnels.rs` keeps one entry per open tunnel. The server only relays bytes; the worker enforces its own allowlist/consent and decides what port may be reached.

- **TCP**: `tunnel/open` asks a worker to connect to a loopback port; the consumer sends/receives base64 chunks through `tunnel/data`, `tunnel/credit` and `tunnel/close`. Flow control uses a 256 KiB credit window with 16 KiB chunks; a worker may have at most 64 tunnels, and watchdogs close idle (15 min) or over-long (8 h) tunnels. A controller can own the consumer side; admin WebSockets can also attach.
- **VNC**: `POST /api/tunnels/vnc` issues a 30-second, single-use ticket bound to principal (and session when present), peer IP, worker, port and Origin. The browser opens `/ws/tunnel?t=...`, the server redeems the ticket, opens/attaches the tunnel and relays binary WebSocket frames. Optional RFB recording stores only the screen direction in `.vncrec` files (0600, 30-day purge, 256 MiB cap).
- **RDP**: `POST /api/tunnels/rdp` requires `--guacd-addr` (loopback only). The browser opens `/ws/rdp`; the server performs the Guacamole handshake with local `guacd`, creates a one-shot loopback splice listener, and passes RDP credentials only inside the Guacamole `connect` instruction. Credentials are never stored or logged. RDP always targets port 3389 and has no recording.

Every tunnel open/close is audited with actor, worker, port, byte counters and duration. Disconnect of the owning worker/controller or revocation of its credential closes the tunnel.

### 4.6 Scheduler

`fleet/scheduler.rs` implements deployment jobs persisted in `jobs.json`:

- job kinds: `exec`, `script`, and `package` (apt/winget/brew; apt install supports a SHA-256 pin);
- schedules: once or a 5-field UTC cron expression (Vixie day-of-month/day-of-week semantics, `7` = Sunday, leap-day search horizon);
- selector matching against approved known workers;
- a persisted offline queue: if a matching worker is offline and `run_if_offline` is set, the slot waits until it reconnects;
- **at-most-once** delivery: the `(idempotency_key, worker, slot)` key is recorded as delivered before the exec is sent; a crash cannot re-run it. A worker returning `busy` is explicitly requeued;
- jobs stop delivering when their managed creator token is no longer active; expires_at drops pending/next runs;
- runs are delivered through `start_exec`, recorded in the job and task history, counted in usage, audited and optionally emitted as webhooks.

The RMM loop calls `run_due_jobs` every 3 seconds.

### 4.7 Webhooks, OIDC and RBAC

```
Browser ──GET /auth/oidc/login──▶ IdP ──code──▶ /auth/oidc/callback
                                              │
                            discovery + token exchange + PKCE
                                              │
                         validate iss/aud/azp/exp/nonce, group claim
                                              │
                         group_role_map ──▶ AdminLevel (no match = reject)
                                              │
                                   mh_admin cookie session
                                              │
Browser ──/api/* (cookie+CSRF or bearer)──▶ AdminAuth
                                              │
                                  required_level(method,path)
                                              │
                              group bindings + server-side admin tags
                                              │
                                          handler
                                              │
                                        FleetState / stores
```

- **Webhooks**: configured URLs must use HTTPS (a loopback-HTTP mode exists only for tests); every resolved address is checked against `is_public_ip` before connecting (no redirects), so DNS rebinding cannot bypass the SSRF check. `MINI_HARNESS_WEBHOOK_ALLOW` can permit named internal hosts. Events: `worker.offline`, `task.failed`, `token.expiring`, `disk.high`, `task.interrupted`. Bodies are signed `sha256=HMAC(secret, "<ts>.<body>")`; formats are generic JSON, Slack, Discord and ntfy. Failed deliveries retry up to 5 times with exponential backoff and land in a bounded dead-letter ring. Listing masks URL paths and never returns secrets.
- **OIDC**: configuration is `oidc.json` next to the token store. Issuer must be HTTPS; redirect URI must be HTTPS or loopback. Flow state, PKCE verifier and nonce are generated per login and bound to a browser cookie. The id_token is accepted directly from the token endpoint over validated TLS (OIDC Core §3.1.3.7), with `iss`, `aud`/`azp`, `exp` (60 s skew) and `nonce` checked. The configured group claim is mapped through `group_role_map`; a user with no mapped group is refused. SSO sessions last up to 8 hours and create subjects `user:<name>`, `group:<idp group>`, `token:<id>` for group bindings. Device owners are manual or observed from worker inventory; observed ownership never grants access.
- **RBAC**: three levels, `viewer < operator < admin`. `admin/rbac.rs` is an explicit allowlist; unknown routes and methods default to `admin`. Group bindings require all `scope_tags` to match server-side admin tags (worker-reported tags never grant scope); an empty scope grants nothing. Scoped principals are capped to the binding role, and retagging a worker requires admin on both the old and the new tag set. A principal with no binding keeps fleet-wide token-level access.

### 4.8 Server Main Agent (`main_agent/`)

`MainAgentHub` (`main_agent/mod.rs`) runs one persistent Main Agent built from `AdminAgent` with `AdminToolPolicy::main()`. It reads only its own redacted `events_tx` stream and never subscribes to the web assistant's `admin_events_tx`.

- **`MainApprovalMode`**: `ask` (default), `auto-safe`, `auto-all`; set from Telegram `/mode main <mode>`. `set_approval_mode` applies live immediately, auto-resolving matching in-flight pending approvals (subject to G11 level checks) and emitting `mode_changed`; `provision`, `update_request`, and `admin_tokens` are never skipped by `auto-all`.
- **Handoffs** (`workflow.rs`): the executor for the Sans-IO `workflow_core::WorkflowRegistry`. Handoffs persist under `handoffs/`, design-loop state under `designs/<id>/`, and a project may have only one active handoff.
- **Completion trigger** (event-driven, no polling): when a handoff reaches `done` or `failed`, the hub publishes `handoff_done` and `report_completion` starts a Main Agent turn that reports the result once the agent is idle. Adopted designs are reported through `PromptMain` instead.
- **Tools & Session Resilience** (`tools.rs`, `admin/agent.rs`): MCP tools whose origins, permissions, escape policies and design targets are never taken from model arguments. Internal orchestration/knowledge tools (`knowledge`, `main_memory`, `diagnostics`, `skill_read`, `bug_report`, `schedule`, `handoff`, `project` except `archive`, `telegram` reads/`notify`) run autonomously with audit trails. Non-admin ACP permission blocks are audited as `admin_agent.acp_blocked` without secrets; clean non-broken RPC/policy errors preserve the live ACP session, and `run_turn` uses an RAII finalization guard so failed turns cannot stall `busy`.
- **Knowledge Base** (`knowledge/`): FTS5 project knowledge base with autonomous access for Main Agent and project Middle Managers (`manager_knowledge_call` / handoff ingest), server-derived attribution (`added_by`, `author_role`, `updated_by`, `updated_role`, timestamps), structured `wiki_links` + inline `[[slug]]` references with backlinks and cycle-safe traversal, idempotent SQLite schema migration, `<data source="knowledge">` framing, and metadata-only audit logs.
- **Schedules** (`schedule.rs`): one-shot and recurring Main Agent prompts in `schedules.json`.
- **Skills** (`skills.rs`): `main:` skills (`<data>/main_agent/skills/`, Main Agent only, never sent to a worker) and `project:` skills (`<data>/projects/<id>/skills/`, pushed only with that project's tasks).
- **Store** (`store.rs`): owner-only, symlink-refusing storage for history, memory, the handoff ledger and design artifacts.

### 4.9 Projects, provisioning and Telegram

- **Projects** (`projects.rs`): `ProjectRegistry` in `projects.json`. Humans alone write `permission` and `escape` (admin API with fresh step-up, and Telegram `/mode` or `/project` for `permission`/`escape`); no model-facing path can change them. `EscapePolicy.allow_outside_workspace` is human-only via `ProjectRegistry::set_allow_outside_workspace` (never accepted from `ProjectSpec` `create`/`update`), forwarded via `RunTaskParams.allow_outside_workspace`, and still bounded by the worker's `--allow-outside-workspace` flag and `<data>/accounts` hard-deny; it allows L2 auto-grant in `triage_scope` while L3 still requires human approval and `check_scope_path` denylist still applies.
- **Provisioning** (`provision.rs`): `ProvisionBroker` in `provision.json`. An agent may only request; a human approves; the activation secret is minted at claim time and returned only to the claiming HTTP caller. No record, event or audit line holds a secret.
- **Telegram** (`telegram/`): commands are parsed and handled in `dispatch.rs`, and only after `auth::resolve_principal` succeeds. `/mode` changes approval modes: `/mode main <ask|auto-safe|auto-all>` and `/mode <project_id> <ask|auto-read|plan|auto-all> [ttl]` (TTL capped at 30 days). `/project` (`list`, `help`, `net`, `podman`, `git`, `timeout`, `allow-outside-workspace`, `allow-all [ttl_mins]`) is Admin + private DM only and audited under `tg.project.policy`; `allow-all` sets `permission.mode = AutoAll` and never bypasses `provision`, `<data>/accounts` hard-deny, or secret redaction.
- **Telegram approval cards** (`notify.rs::format_worker_approval_card_html`, enriched in `TelegramHub::notify` via `FleetState::get_approval` / `task_project_id`): show project/worker/tool/command, reason approval is needed, and untrusted notes, redacting secrets before HTML escaping; `Notify` chats never receive inline approval buttons.
- **Inbound media** (`media.rs`): bounded download into a private `telegram_media/` directory (swept), sniffed, then converted to `<data>` text blocks or ACP content blocks. Media the Main Agent cannot read goes to the optional `[media_reader] vision` backend from `serve.toml`.
- **Toolset**: `ToolGroup::Telegram` (`harness-core`) is opt-in only, requested by an explicit `@telegram` spec and never part of a preset.

## 5. Security, profiles, step-up auth, PROXY protocol, audit/persistence

### Security posture

- Token roles are disjoint (`worker`, `client`, `ctl`, `admin`); managed secrets are `mht_<id>_<hex>` and verified in constant time. CLI secrets are validated non-empty; weak CLI secrets produce warnings without logging the value.
- The admin listener validates `Host` and `Origin`, requires CSRF for cookie mutations, rate-limits login and bearer failures, caps sessions, and expires cookie sessions on idle/absolute TTL or when their backing managed token dies.
- Response security headers and CSP nonces are applied centrally. Request parsing rejects folding, chunked bodies, conflicting lengths, CRLF/control characters and oversized inputs.
- Worker output to the admin agent and admin response payloads are bounded/redacted (viewer placeholders, token secrets redacted, exec output caps).
- Shell/runbook/scheduler paths validate ids, arguments and quoting; tunnel and file-transfer paths are confined and bounded.
- Audit redacts secrets and truncates free text.

### Profiles

`--profile dev|lan|internet` selects coherent defaults:

| setting | unprofiled | dev | lan | internet |
|---|---|---|---|---|
| worker approval | off | off | off | **on** |
| disable legacy worker token | off | off | **on** | **on** |
| step-up TTL | 300 s | **0 (off)** | 900 s | 300 s |
| TLS required for non-loopback | no | no | no | **yes** |
| loopback-only binds | no | **yes** | no | no |
| auth failure budget/window | 5 / 60 s | 5 / 60 s | 5 / 60 s | 5 / 15 min |
| enrollment per minute | 30 | 30 | 30 | 10 |

`check_bind` refuses non-loopback binds in `dev`, non-loopback binds without TLS in `internet`, and `--admin-insecure` under `internet`. Profile invariants are re-checked for runtime settings changes: `internet` cannot disable approval, legacy-token blocking, or step-up, and cannot be selected if the current bind/TLS/worker-token state would make the next start fail.

### Step-up authentication

Sensitive admin actions require a cookie session to have re-authenticated recently (default 5 minutes, configurable via `step_up_ttl_secs`, capped at 12 hours). Bearer requests are always considered fresh because the token is presented per request. `POST /api/reauth` accepts the same admin token as the session principal; failures count against the login limiter. `remember_session` extends step-up for the session lifetime but is disallowed on the `internet` profile. `POST /api/settings` also requires step-up when a change lowers security (profile, approval, legacy token, auto-approve, step-up, recording, audit retention, default token TTL); the settings store reports which fields were lowered and audits `settings.security_lowered`. Tightening the step-up window immediately drops remembered grants.

### PROXY protocol

`--proxy-protocol-from` (repeatable/comma-separated CIDRs, also `serve.toml`) configures trusted proxies for both listeners. `tls::accept_client` consumes the PROXY v1/v2 header **before** TLS and replaces the peer with the header's client address. The policy is fail-closed:

- trusted peers must send a valid, complete header;
- malformed/truncated headers are dropped without a response;
- a header from a peer outside the allowlist is treated as spoofing and dropped;
- direct clients outside the allowlist keep their real socket address.

Tests cover v1/v2, missing headers, malformed headers, spoofing and the admin listener. Because the admin agent dials the fleet over loopback, if loopback is a trusted proxy source `serve_cli` starts a private loopback listener without PROXY for the agent.

### Audit and persistence

`AuditLog` writes one JSON object per line to `audit.jsonl` (0600), rotates at 10 MiB by default and keeps 5 files; the newest 2000 records are also kept in memory for `GET /api/audit`. Every security-relevant action records actor (token id/name, role, peer, admin level), target, outcome (`ok`/`error`/`denied`), detail and a truncated error. Unauthenticated denial floods are coalesced per IP (first 5 per 60 s, plus a global budget) into `auth.suppressed` summaries. `audit_retention_days` optionally prunes rotated files.

State is persisted next to `tokens.json` when a token store is configured; without one, stores are memory-only:

| file / dir | contents |
|---|---|
| `tokens.json` | managed tokens, statuses, scopes, TTLs |
| `settings.json` | sparse web-panel overrides |
| `serve.toml` | startup defaults (CLI/settings win) |
| `audit.jsonl` (+ `.1`…`.N`) | audit log |
| `workers.json` | known-worker inventory, tags, approval/identity state |
| `inventory_detail.json` | detailed worker inventory (hardware/software/users) |
| `tasks.jsonl`, `tasks/<id>.log` | task history and bounded output |
| `runbooks.json` | saved commands |
| `jobs.json` | scheduler jobs, pending queue, delivery ledger |
| `webhooks.json` | webhook definitions |
| `usage.json` | hourly usage buckets |
| `groups.json` | group/RBAC bindings |
| `device_owners.json` | SSO/device owner mapping |
| `oidc.json` | SSO configuration |
| `lease-key.pk8` | Ed25519 lease-signing key |
| `recordings/` | `index.jsonl`, shell `.cast` files, VNC `.vncrec` files |
| `projects.json` | project registry (permission/escape policy) |
| `provision.json` | provisioning requests and state |
| `main_agent/` | Main Agent history, memory, `handoffs/`, `designs/<id>/`, `schedules.json`, `skills/`, `role_candidates.json` (human-only, `0600`, write-protected by `WorkspaceGuard`) |
| `telegram_media/` | short-lived private Telegram downloads (swept) |

Writes use atomic owner-only replacement where the module owns the file. Task history finalises records left `running` by a server crash as `aborted (server restart)`.

## 6. Testing

The crate contains **272 test functions** (as counted by `#[test]` / `#[tokio::test]` attributes) in 48 of its 94 `.rs` files, mostly inline `#[cfg(test)]` modules:

- `listener_tests.rs` spawns the real fleet and admin listeners and checks PROXY v1/v2 client addresses, fail-closed parsing/spoofing, settings PATCH step-up/remember/audit, and token presets/TTL/expiry/renew.
- `remote/idle_release_tests.rs` runs a real server, a scripted ACP agent and a raw client to verify lazy release, restore via `session/load`, history replay when load is unsupported, and that zero idle release keeps the slot.
- Tests cover profiles/bind rules, config parsing and precedence, settings security-lowering, token store authentication/roles/scopes/activation, cron/offline queue/at-most-once delivery, webhooks (including SSRF and dead-letter retry), audit rotation/coalescing, inventory persistence, runbook quoting, task history, tunnels flow control (integration), RBAC table/scope/anti-escalation, admin HTTP parsing/headers, auth CSRF/rate limits/step-up, shell tickets, VNC/RDP framing, recording, OIDC claims/PKCE, admin agent tool gating, and remote-slot mapping.

Workspace integration tests in `tests/` exercise the server through its public library: `admin_http_e2e.rs`, `admin_agent.rs`, `rmm_http_e2e.rs`, `token_auth_e2e.rs`, `e2e_acp_and_remote.rs`, `e2e_fleet.rs`, `e2e_fleet_files.rs`, `e2e_tls_and_fleet_tool.rs` and `e2e_tunnels.rs`. Their required root features are declared in the workspace `Cargo.toml` (`server`, `admin-web`, `worker`, `client`, etc.).

