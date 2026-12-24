<!-- synced_at: 18a5c08 -->
# server crate architecture

`server` hosts the fleet and legacy ACP bridge, the bearer-only Admin HTTP/SSE API, and the Server Main Agent. The standalone `server` binary exposes `serve` and `tls-keygen`. The Admin API assistant and Main Agent are server-side ACP sessions with bounded MCP surfaces.

- [Public API, CLI and wire contracts](API.md)
- [Fleet hub and persistence](src/fleet/server/ARCH.md)
- [Admin listener, auth and streams](src/admin/ARCH.md)
- [Main Agent, projects and knowledge](src/main_agent/ARCH.md)
- [Telegram dispatch, ACL and media](src/telegram/ARCH.md)

## Layers and ownership

| Layer | Responsibility |
|---|---|
| Startup | `serve_cli` resolves flags/env, sparse settings, `serve.toml` and profile defaults, then starts the listeners and account-health monitor on Tokio. Relative config paths resolve against the config file. |
| Transport | `tls` applies the trusted PROXY policy before optional TLS. `remote` reads the fleet hello and dispatches to worker, controller or legacy ACP handlers. |
| Fleet | `FleetState` owns connections, tokens, inventory, task/exec/shell/tunnel state and ACP capacity. `AdminCore` exposes the same state to the admin listener and agents. The RMM loop handles inventory, due jobs, usage, expiry and notifications. |
| Access | The admin listener serves bearer-authenticated JSON and four SSE streams. Telegram verifies the principal before dispatch and relays to authorized projects. |
| Ops registry | `ops` (`catalog`, `registry`, `policy`) owns static server MCP tool names, surface exposure (`Main`, `AdminMcp`, `TelegramAdmin`), schemas, ACP admission, read-only/approval classifiers, and `AutoModePolicy` (default `Covered`). `admin/tools` and `main_agent/tools` are thin wrappers; `MAIN_DIRECTIVE` and `render_admin_system_directive` render tool lists from it. |
| Orchestration | `main_agent` composes `AdminAgent` with the Main policy, drives Sans-IO workflows, and owns handoffs, design state, schedules and skills. `projects` owns the human-authored policy, `provision` brokers worker enrollment, `knowledge` owns the FTS5 wiki, `bugs` tracks reports, triages them with a tool-less judge and syncs to GitHub, and `update` verifies and applies staged server updates. |

`harness-core` owns protocol types, JSON-RPC framing/envelopes (`BridgeToolCall`, `rpc_result`/`rpc_error`), PROXY/TLS plumbing (`TlsAcceptor`), `paths::resolve_app_dir`, `private_file` atomic storage, HTTP client and asciicast v2. `harness-wire` owns public wire DTOs (`TokenView`, `MainEventFrame`/`MainEventBody`, `FleetAlert`). `harness-agent` owns ACP, provider routing and agent tools. `workflow-core` owns pure workflow state machines. Workers and clients talk over the wire.

## Listeners and legacy ACP slots

The fleet listener defaults to `127.0.0.1:7878` (first NDJSON line cap 64 KiB / 10 s: `worker_hello`, `ctl_hello`, or legacy `hello`). The optional admin listener defaults to port 7879 on bare hosts, shares the fleet TLS cert/key, and requires TLS on non-loopback binds unless the profile allows an explicit insecure override.

Trusted PROXY sources must send a valid v1/v2 header before TLS (malformed, missing, or spoofed headers fail closed); untrusted peers keep their socket address. Startup binds a private loopback fleet listener without PROXY when the server-side admin agent would otherwise dial through a trusted PROXY source.

Legacy clients receive a welcome before consuming an ACP slot. `SlotState` goes `Idle → Acquiring → Active → Releasing → Idle`. The shared semaphore defaults to 8 slots. Acquisition waits up to 30 seconds and buffers up to 256 requests. Overflow and capacity exhaustion return busy. The default idle-release timeout is 300 seconds. Each connection keeps stable client session IDs and tracks backend IDs, in-flight requests and replay history. When a quiescent slot is released, the next ACP request acquires capacity and restores with `session/load` when supported, or starts a session with bounded conversation replay and recorded `session/set_*` settings. Zero idle-release seconds keeps the slot. Heartbeats and file transfer run in the bridge. Transfers are workspace-confined, capped at 32 MiB and 128 KiB per chunk, SHA-256 checked and published from a `.part` path with fsync and rename.

Remote account routing uses server configuration and can allow explicit pins. Account selection changes are reported by `harness/account` and audited without credential values; in-band `⚠` quota warnings on remote turns read `family_for(...).spec().in_band_quota_warnings`. The enabled-account health monitor starts after a two-minute warmup and defaults to hourly checks (zero disables). It sends redacted Admin alerts for health transitions without modifying profiles. The ACP bridge sanitizes client `_meta`, inserts the MCP proxy and neutral cwd on session creation or load, and rejects non-harness built-in tool permissions when agent tools are disabled.

## Security and state

- Worker, controller, client and admin credentials are distinct. Ed25519 worker identity and TLS-only pairing bind activation to proof of possession. The server never accepts a legacy worker credential for an ID bound to an Ed25519 identity.
- Admin HTTP checks a bearer credential, Host and Origin, then enforces RBAC and group scope. Audit and output boundaries redact secrets, cap payloads and coalesce repeated unauthenticated denials. Telegram retains step-up for sensitive bot actions. Agent file sends (`tg_send`, `telegram(action="send_document")`) refuse secret, credential and server-state paths.
- `MainAgentHub` publishes typed `MainEventBody` into `MainEventFrame` (`MainEvent`), reads its own redacted stream and never subscribes to `admin_events_tx`; `/api/events` projects `FleetEvent` to `FleetAlert`. `AutoModePolicy::ExcludedFromAutoAll` keeps human gates on `admin_tokens`, `provision` and `update_request` under `auto-all`. Admins enable `full-auto` via Telegram Admin step-up or bearer `PUT /api/main/mode` (`"confirm": "full-auto"`), which auto-approves new `provision` requests, `update_request` and Main-origin worker/scope approvals. Project policy stays human-owned and subject to worker constraints.
- `confined` projects (personal Telegram workspaces) keep tasks in their own directory without escapes or shared knowledge. Agent-origin bugs are never auto-synced or auto-fixed.
- An Admin bearer caller claims one-worker provisioning secrets after approval. The API reads existing recording archives and lists or closes native `fleet forward` tunnels. The device ownership store remains in `device_owners.json` and is implemented by `admin/device_owners.rs`.
- File-backed stores generally derive paths from `tokens.json` (`paths::resolve_app_dir`) and use `private_file` for 0600 atomic writes (`fleet/store_util`, `fleet/tokens/persist`, `server_settings`, `update/pending` with `SyncParent`). Audit and task history append logs; SQLite + `db` back knowledge, bugs and `accounts_mirror` (via `AccountBackend::{as_db_str, from_db_str}`). Interrupted tasks mark aborted after restart.

## Profile defaults

| Setting | Unprofiled | dev | lan | internet |
|---|---:|---:|---:|---:|
| Worker approval | off | off | off | on |
| Disable legacy worker token | off | off | on | on |
| Step-up TTL | 300 s | off | 900 s | 300 s |
| Non-loopback requires TLS | no | no | no | yes |
| Loopback-only binds | no | yes | no | no |
| Auth failures per window | 5 / 60 s | 5 / 60 s | 5 / 60 s | 5 / 15 min |
| Enrollment per minute | 30 | 30 | 30 | 10 |

Runtime updates revalidate active and next-start profile constraints. The internet profile requires worker approval, legacy worker token blocking and a positive configured step-up TTL, and disallows `--admin-insecure`. Admin bearer authorization permits security-lowering settings changes, which are audited.

## Verification map

`listener_tests.rs` covers real listeners, PROXY policy, runtime settings and token lifecycles; `remote/idle_release_tests.rs` covers slot release with a scripted ACP agent. Workspace end-to-end suites cover the rest of the wire surfaces.
