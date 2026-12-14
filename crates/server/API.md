<!-- synced_at: 61aa028 -->
# server API

[Architecture](ARCHITECTURE.md) · [CLI](#cli) · [Admin HTTP](#admin-http) · [Fleet and ACP RPC](#fleet-and-acp-rpc) · [MCP](#mcp) · [Rust library](#rust-library)

The workspace crate is unpublished. Use the module paths below for Rust callers and the wire sections for protocol clients.

## CLI

From [the server binary](src/main.rs) and [serve_cli](src/serve_cli.rs):

- `server serve` starts the fleet listener and the optional admin listener. The root binary also exposes `mini_harness serve`. See [ServeArgs](src/serve_cli/API.md#serveargs) for flag types, Clap options, environment bindings and conflicts.
- Listener and ACP flags include `--config`, `--profile dev|lan|internet`, `-l/--listen`, `--backend`, `--cmd`, `--token`, `--worker-token`, `--ctl-token`, `--max-acp`, `--remote-idle-release-secs`, `--remote-use-accounts`, `--remote-allow-account-pin`, `--account-health-interval-secs` and `--allow-agent-tools`. The heartbeat override is hidden.
- Admin and trust flags include `--tls-cert`, `--tls-key`, `--admin-listen`, `--admin-token`, `--admin-host`, `--admin-insecure`, `--token-store`, `--audit-log`, `--no-audit-log`, `--admin-agent-autoapprove`, `--require-worker-approval`, `--disable-legacy-worker-token`, `--shell-recording`, `--shell-record-input`, `--proxy-protocol-from`, `--guacd-addr`, `--manager-timeout-secs` and `--reset-totp`. Optional Boolean switches with `require_equals` accept a bare flag (true) or `--flag=false`.
- Telegram flags include `--telegram-enabled`, `--telegram-mode poll|webhook`, `--telegram-bot-token-file`, `--telegram-bot-token`, `--telegram-reset-webhook`, `--telegram-webhook-secret-file`, `--telegram-webhook-secret` and `--telegram-webhook-path-id`.
- `server serve init [--dir PATH] [--profile PROFILE] [--tls] [--san NAME]…` generates configuration. Defaults are `.` and `dev`. The internet profile implies TLS.
- `server tls-keygen [--out-dir PATH] [--san NAME]…` writes `server.crt` and `server.key` (default directory `./certs`). Use both PEM paths together. Startup rejects incompatible profile, bind and TLS combinations.
- `server admin-mcp --connect ADDR [--telegram-safe] [--with-ask-human]` is the hidden stdio entry point used by the admin agent.

## Admin HTTP

[Admin router](src/admin/api.rs) · [Role and scope table](src/admin/rbac.rs). Cookie mutations require CSRF and Host/Origin checks. Authenticated routes also enforce the minimum level, group scope and action-specific step-up. Error bodies use `error`; a stale step-up returns 403 with `step_up_required`. Invalid input normally returns 400, failed authentication 401, forbidden operations 403, missing resources 404, conflicting state 409 and exhausted request budgets 429 (authenticated limits include `Retry-After`). SSE and WebSocket handlers perform their own authentication and ticket checks.

| Area | Methods and paths (relative to `/api` unless shown otherwise) |
|---|---|
| Public and session | `GET /` (HTML, absolute), `GET /session`, `POST /login`, `POST /logout`, `POST /reauth`. Absolute `GET /auth/oidc/login`, `GET /auth/oidc/callback` and `POST /telegram/webhook/{path_id}` when enabled and configured. |
| Access | `GET /totp/status`, `POST /totp/enroll`, `POST /totp/confirm`, `POST /totp/disable`, `DELETE /totp/{subject}`; `GET /tokens`, `GET /tokens/presets`, `POST /tokens`, `POST /tokens/{id}/{renew,freeze,unfreeze,revoke}`; `GET /enroll`, `POST /enroll`; `GET /pairings`, `POST /pairings/approve`, `POST /pairings/{id}/{approve,deny}`. Pairing approval binds the code to the fingerprint. |
| Fleet and workers | `GET /overview`, `GET /stats`, `GET /connections`, `POST /connections/{id}/disconnect`; `GET /workers`, `GET /workers/install-command`, `PATCH /workers/{id}`, `DELETE /workers/{id}`, `PATCH /workers/{id}/config`, `POST /workers/{id}/{approve,reject,freeze,unfreeze,revoke,reactivate}`, `POST /workers/{id}/leases`, `DELETE /workers/{id}/leases/{lease_id}`. |
| Worker operations | `POST /workers/{id}/{prompt,exec,cancel,control}`; `GET /workers/{id}/{sessions,logs,processes,shells,files}`, `GET /workers/{id}/sessions/{session_id}`, `POST /workers/{id}/sessions/{session_id}/{resume,terminate}`, `POST /workers/{id}/processes/kill`, `GET /workers/{id}/files/download`, `POST /workers/{id}/files/upload`, `POST /files/copy`. File scope applies to both sides of a copy. |
| Exec, tasks and runbooks | `GET /exec`, `POST /exec`, `GET /exec/{id}`, `POST /exec/{id}/cancel`; `GET /tasks`, `GET /tasks/{id}`, `GET /tasks/{id}/output`, `POST /tasks/{id}/rerun`; `GET /runbooks`, `POST /runbooks`, `GET /runbooks/{id}`, `PUT /runbooks/{id}`, `DELETE /runbooks/{id}`, `POST /runbooks/{id}/run`. |
| Inventory and RMM | `GET /inventory`, `POST /workers/{id}/inventory`, `GET /usage`, `GET /accounts`, `PATCH /accounts/strategy`, `GET /roles`, `PUT /roles`; `GET /jobs`, `POST /jobs`, `DELETE /jobs/{id}`; `GET /groups`, `POST /groups`, `DELETE /groups/{id}`; `GET /webhooks`, `POST /webhooks`, `DELETE /webhooks/{id}`; `GET /device-owners`, `POST /device-owners`. |
| Admin assistant and settings | `GET /agent/config`, `POST /agent/{prompt,cancel,reset,approve}`, `GET /approvals`, `POST /approvals/{id}`; `GET /audit`, `GET /settings`, `PATCH /settings` ([SettingsPatch](src/server_settings/API.md#settingspatch)); `GET /telegram`, `PUT /telegram`, `POST /telegram/test`, `GET /telegram/commands`, `PUT /telegram/commands`. |
| Projects and provision | `GET /provision`, `POST /provision/{id}/{approve,deny,claim}`. The claim response alone carries the newly minted secret. `GET /projects`, `POST /projects`, `GET /projects/{id}`, `PUT /projects/{id}`, `DELETE /projects/{id}`, `PUT /projects/{id}/escape/{net_policy,podman_policy}`. Project create/update takes [ProjectSpec](src/projects/API.md#projectspec). |
| Main Agent | `GET /main/{prompt,config,schedules,history,memory,handoffs,designs}`, `POST /main/{prompt,cancel,approve}`, `POST /main/ask/{id}`, `PATCH /main/config`, `PUT /main/mode`, `DELETE /main/schedules/{id}`. Mode changes require step-up. `auto-all` and `full-auto` require the matching `confirm` string. `full-auto` also requires an Admin. |
| Skills | `GET /main/skills`, `GET /projects/{id}/skills`; `PUT` and `DELETE` on `/main/skills/{name}` and `/projects/{id}/skills/{name}`. |
| SSE | `GET /events`, `GET /agent/stream`, `GET /main/stream`, `GET /workers/{id}/stream`, `GET /exec/{id}/stream`. |
| Tickets and WebSockets | `POST /workers/{id}/shell/ticket` → `GET /workers/{id}/shell`; `GET /tunnels`, `POST /tunnels`, `DELETE /tunnels/{id}`; `POST /tunnels/vnc` → absolute `GET /ws/tunnel`, `POST /tunnels/rdp` → absolute `GET /ws/rdp`. `GET /recordings`, `GET /recordings/{id}`. |

## Fleet and ACP RPC

The first newline-delimited JSON object selects `worker_hello` (→ [crates/harness-core/API.md#WorkerHello](../harness-core/API.md#workerhello)), `ctl_hello` (→ [crates/harness-core/API.md#CtlHello](../harness-core/API.md#ctlhello)), or legacy `hello`. Worker and controller connections receive → [crates/harness-core/API.md#Welcome](../harness-core/API.md#welcome). Use the authenticated connection for subsequent JSON-RPC. [Controller dispatcher](src/fleet/server/ctl.rs) · [Worker dispatcher](src/fleet/server/connection.rs) · [Legacy ACP bridge](src/remote.rs).

| Channel | Methods and contract |
|---|---|
| Controller inventory and work | `fleet/list` (selector), `fleet/exec` (selector and command), `fleet/tool` (selector, tool `name` and arguments), `fleet/prompt` (single worker, prompt and optional backend/model/timeout), `fleet/cancel` (`task_id`), `fleet/approve` (connection-bound approval). `fleet/event` and `fleet/result` carry streaming updates and results. Tool scope is derived from the actual tool, including when the caller uses `fleet/tool`. |
| Controller files | `fleet/files_list`, `fleet/files_stat`, `fleet/files_read`, `fleet/files_write`, `fleet/files_copy`. Worker and path checks precede dispatch. Copy checks source and destination independently. |
| Tunnel | `tunnel/open` accepts `worker` and nonzero `port` and returns `tunnel_id`. `tunnel/data` (`b64`), `tunnel/credit` (`bytes`) and `tunnel/close` (`reason`) use that ID, bound to the owning connection. |
| Controller Main Agent | `main/attach` (optional `since`, returns status and streams `main/event`), `main/prompt` (`text`), `main/cancel`, `main/approve` (`req_id`, `allow`), `main/history` (`limit`, default 100, max 500). Requires explicit `main` scope and a running hub. The caller acts at Operator level. |
| Worker to server | `fleet/permission_request` is a request. Notifications include `fleet/event`, `fleet/exec_out`, `fleet/task_done`, `shell/output`, `shell/exit`, `tunnel/data`, `tunnel/credit`, `tunnel/close`, `worker/interrupted_tasks` and `worker/goodbye`. See → [crates/harness-core/API.md#PermissionRequestParams](../harness-core/API.md#permissionrequestparams) and the fleet protocol types in that crate. |
| Legacy ACP | Standard ACP session methods are forwarded with server-side session ID mapping, neutral cwd and the MCP proxy. `harness/tool_call` is the MCP reverse bridge and `harness/account` conveys selected-account changes. The bridge handles `remote/file_transfer_start`, `remote/file_transfer_chunk` and `remote/file_transfer_finish` before allocating ACP capacity. The 32 MiB transfer cap, 128 KiB chunk cap, confined paths and digest checks apply. |

Protocol errors include `ERR_INVALID_PARAMS` (-32602) for malformed arguments, `ERR_METHOD_NOT_FOUND` (-32601) for unknown methods, `ERR_NO_WORKERS` (-32001) for empty eligible worker sets, `ERR_WORKER_BUSY` (-32003), `ERR_ACP_CAPACITY` (-32004), `ERR_WORKER_DISCONNECTED` (-32005), `ERR_DENIED` (-32006), `ERR_TIMEOUT` (-32008), and `ERR_TARGET_EXISTS` (-32009).

Legacy `hello` accepts an optional `token` or the pair `fleet_task,ticket`, plus `backend,cwd,role,model,reasoning,account,parent_account` and string arrays `tools,extra_tools`. Explicit account pins need the corresponding server policy and an eligible account. A successful `welcome` has `ok: true`, the selected `backend` and optional `model,reasoning,role,role_fallback,role_note,account`. The rejected form has `ok: false` and a redacted `error`.

The worker request dispatcher also accepts `fleet/tg_send` and `fleet/knowledge_call`. Both derive authorization from worker/task context. See → [crates/harness-core/API.md#TgSendParams](../harness-core/API.md#tgsendparams) and → [crates/harness-core/API.md#KnowledgeCallParams](../harness-core/API.md#knowledgecallparams). Server-to-worker calls include:

- `fleet/run_task` and `fleet/cancel` (→ [crates/harness-core/API.md#RunTaskParams](../harness-core/API.md#runtaskparams), [CancelTaskParams](../harness-core/API.md#canceltaskparams)).
- `fleet/exec_stream`, `fleet/exec_cancel` and `harness/tool_call` (→ [crates/harness-core/API.md#ExecStreamParams](../harness-core/API.md#execstreamparams), [ExecCancelParams](../harness-core/API.md#execcancelparams), [ToolCallParams](../harness-core/API.md#toolcallparams)).
- `shell/open`, `shell/attach`, `shell/close`, `shell/input`, `shell/resize`, `shell/ack` (→ [crates/harness-core/API.md#ShellOpenParams](../harness-core/API.md#shellopenparams)). Worker and server track the shell ID, viewer authority and output credits.
- `ping`, `worker/control`, `worker/configure`, `worker/logs`, `worker/kill`, `worker/probe_subdir`, `worker/lease_grant`, `worker/lease_revoke`. Worker capabilities, scope and connection ownership gate dispatch.

## MCP

[Admin schemas](src/admin/tools.rs) · [Main schemas](src/main_agent/tools.rs). Below, fields are strings unless typed otherwise. All inputs are objects. Both schema families disallow undeclared top-level properties. The Main action-based schema builder declares `action` required even where handlers default an omitted action.

| Tool | Actions and input fields |
|---|---|
| `admin_tokens` | Web: `list`, `create`, `freeze`, `unfreeze`, `revoke`. Telegram-safe omits `create`. Main exposes `list` only. Mutations take `id` or creation fields `name`, `role` (worker/client/ctl), `ttl_secs` (integer 60–2592000), optional `max_uses` (integer 1–100), `scope` (object with string arrays `workers`, `actions`, `tools`). Schema actions are `list,exec,tool,prompt,cancel,files,files.write` and tools are `ls,read,edit,shell,search,subagent,fleet`. Ctl creation requires a nonempty action scope. Creation delivers plaintext to the operator channel. |
| `admin_connections` | Web: `list` or `disconnect`, which requires `conn_id` (integer ≥1). |
| `fleet` | `list`, `exec`, `tool`, `prompt`. Fields `selector,command,tool_name,prompt,backend,model,reasoning,cwd`; `tool_args` (object), `timeout_ms` (integer ≥0), `parallel` (integer 1–128). |
| `ask_human` | Main and optional web tool. Requires `question` and `options` (1–8 strings). Optional `timeout_secs` (integer 5–3600). The web schema also allows `chat_id` (integer, approved Admin chat). |
| `provision` | `request,status,cancel`; `id,kind,name,profile,worker_id,note`, `tags` (string array), `max_uses,ttl_secs` (positive integers). Kind `worker,worker_batch,reactivate`, profile `restricted,full`. |
| `update_request` | `request`; `mode` (`source,binary`), `pull,build_web` (booleans), `source,sha256,worker_lite_source,worker_lite_sha256`. Source path and binary sources are operator-controlled. |
| `project` | `list,show,create,pause,archive,annotate,approvals_list`; `id,name,worker_id,subdir,approval_id,note`. Human-owned permission and escape policy are enforced by the registry. |
| `handoff` | `list,start,status,cancel,reply,transcript`; `id,project_id,title,spec,workflow,panel,text`, `acceptance` (string array), `limit` (integer 1–200), `timeout_secs` (integer ≥0). Workflow `direct,design_loop`. |
| `main_memory` | `list,read,write,delete`; `name,content`. |
| `knowledge` | `index,search,get,upsert,link,unlink,links,delete,refresh`; `project_id,slug,parent_slug,query,title,body`, `kind` ([PageKind](src/knowledge/API.md#pagekind), snake case), `limit` (integer 1–50), `depth` (integer 1–2). Links use `link_kind` ([LinkKind](src/knowledge/API.md#linkkind)), `relation` ([LinkRelation](src/knowledge/API.md#linkrelation)), `target_project_id,target_slug,target_ref,label` directly or as entries of `links` (up to 64 objects, see [PageLinkInput](src/knowledge/API.md#pagelinkinput)). Attribution is server-derived. |
| `bug_report` | `report,list,show`; `id,title,kind,severity,component,repro,error_excerpt,status`, `limit` (integer 1–100). See [BugKind](src/bugs/API.md#bugkind), [Severity](src/bugs/API.md#severity), [BugStatus](src/bugs/API.md#bugstatus). |
| `schedule` | `create,list,cancel`; `id,label,prompt`, `delay_secs` (integer 10–2592000), `interval_secs` (integer 60–2592000). |
| `diagnostics` | `overview,worker_logs,handoff_detail,config`; `worker_id,id`, `limit` (integer 1–200). |
| `telegram` | Requires `action` (`status,get_commands,set_commands,force_sync_commands,notify`); `commands` (up to 30 objects with required string `command,description`), `chat_id` (integer), `text` (for `notify`). Applicable approval mode and Admin authority govern mutations. |
| `skill_read` | Schema from → [crates/harness-agent/API.md#skills](../harness-agent/API.md#skills-crateskills). Requires a string `id` from the session's skill index. The server derives the skill tier and scope. |

## Rust library

[src/lib.rs](src/lib.rs) exports the modules below. It also re-exports `acp`, `backends`, `config`, `history`, `mcp`, `settings`, and `tools` from [harness-agent](../harness-agent/API.md), and `permission` and `rpc` from [harness-core](../harness-core/API.md). Type blocks show public fields and variants. Signature blocks omit method bodies and opaque fields. Derived traits and explicit trait implementations appear with the associated type. Public visibility and compilation guards follow the source. The crate itself declares no optional Cargo features.

### Modules

Each module's API reference lives next to its source. Module sections were moved verbatim out of this index; anchors below resolve to the owning file.

| Module | API reference |
|---|---|
| `account_health` | [src/account_health/API.md](src/account_health/API.md) |
| `admin` | [src/admin/API.md](src/admin/API.md) |
| `bugs` | [src/bugs/API.md](src/bugs/API.md) |
| `db` | [src/db/API.md](src/db/API.md) |
| `fleet` | [src/fleet/API.md](src/fleet/API.md) |
| `knowledge` | [src/knowledge/API.md](src/knowledge/API.md) |
| `main_agent` | [src/main_agent/API.md](src/main_agent/API.md) |
| `profile` | [src/profile/API.md](src/profile/API.md) |
| `project_gate` | [src/project_gate/API.md](src/project_gate/API.md) |
| `project_naming` | [src/project_naming/API.md](src/project_naming/API.md) |
| `projects` | [src/projects/API.md](src/projects/API.md) |
| `provision` | [src/provision/API.md](src/provision/API.md) |
| `remote` | [src/remote/API.md](src/remote/API.md) |
| `serve_cli` | [src/serve_cli/API.md](src/serve_cli/API.md) |
| `serve_config` | [src/serve_config/API.md](src/serve_config/API.md) |
| `server_settings` | [src/server_settings/API.md](src/server_settings/API.md) |
| `telegram` | [src/telegram/API.md](src/telegram/API.md) |
| `tls` | [src/tls/API.md](src/tls/API.md) |
| `update` | [src/update/API.md](src/update/API.md) |
