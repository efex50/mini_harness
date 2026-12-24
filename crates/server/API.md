<!-- synced_at: b2698ec -->
# server API

[Architecture](ARCHITECTURE.md) · [CLI](#cli) · [Admin HTTP](#admin-http) · [Fleet and ACP RPC](#fleet-and-acp-rpc) · [MCP](#mcp) · [Rust library](#rust-library)

The workspace crate is unpublished. Use the module paths below for Rust callers and the wire sections for protocol clients.

## CLI

From [the server binary](src/main.rs) and [serve_cli](src/serve_cli.rs):

- `server serve` starts the fleet listener and the optional admin listener. The root binary also exposes `mini_harness serve`. See [ServeArgs](src/serve_cli/API.md#serveargs) for flag types, Clap options, environment bindings and conflicts.
- Listener and ACP flags include `--config`, `--profile dev|lan|internet`, `-l/--listen`, `--backend`, `--cmd`, `--token`, `--worker-token`, `--ctl-token`, `--max-acp`, `--remote-idle-release-secs`, `--remote-use-accounts`, `--remote-allow-account-pin`, `--account-health-interval-secs` and `--allow-agent-tools`. The heartbeat override is hidden.
- Admin and trust flags include `--tls-cert`, `--tls-key`, `--admin-listen`, `--admin-token`, `--admin-host`, `--admin-insecure`, `--token-store`, `--audit-log`, `--no-audit-log`, `--admin-agent-autoapprove`, `--require-worker-approval`, `--disable-legacy-worker-token`, `--proxy-protocol-from` and `--manager-timeout-secs`. Legacy flags are described in [ServeArgs](src/serve_cli/API.md#serveargs). `serve --reset-totp` exits with a retirement diagnostic.
- Telegram flags include `--telegram-enabled`, `--telegram-mode poll|webhook`, `--telegram-bot-token-file`, `--telegram-bot-token`, `--telegram-reset-webhook`, `--telegram-webhook-secret-file`, `--telegram-webhook-secret` and `--telegram-webhook-path-id`.
- `server serve init [--dir PATH] [--profile PROFILE] [--tls] [--san NAME]…` generates configuration. Defaults are `.` and `dev`. The internet profile implies TLS.
- `server tls-keygen [--out-dir PATH] [--san NAME]…` writes `server.crt` and `server.key` (default directory `./certs`). Use both PEM paths together. Startup rejects incompatible profile, bind and TLS combinations.
- `server admin-mcp --connect ADDR [--telegram-safe] [--with-ask-human]` is the hidden stdio entry point used by the admin agent.

## Admin HTTP

[Admin router](src/admin/api.rs) · [Role and scope table](src/admin/rbac.rs). Admin requests use `Authorization: Bearer <token>` and are subject to Host/Origin checks, RBAC, and group scope. JSON errors use `error`. Invalid input normally returns 400, failed authentication 401, forbidden operations 403, missing resources 404, conflicting state 409, and exhausted budgets 429. Authenticated rate limits include `Retry-After`.

| Area | Methods and paths (relative to `/api` unless shown otherwise) |
|---|---|
| Public | Absolute `GET /` returns JSON 404. When configured, `POST /telegram/webhook/{path_id}` accepts Telegram ingress using the Telegram webhook secret. |
| Access | `GET /tokens`, `GET /tokens/presets`, `POST /tokens`, `POST /tokens/{id}/{renew,freeze,unfreeze,revoke}`; `GET /enroll`, `POST /enroll`; `GET /pairings`, `POST /pairings/approve`, `POST /pairings/{id}/{approve,deny}`. Pairing approval binds the code to the fingerprint. |
| Fleet and workers | `GET /overview`, `GET /stats`, `GET /connections`, `POST /connections/{id}/disconnect`; `GET /workers`, `GET /workers/install-command`, `PATCH /workers/{id}`, `DELETE /workers/{id}`, `PATCH /workers/{id}/config`, `POST /workers/{id}/{approve,reject,freeze,unfreeze,revoke,reactivate}`, `POST /workers/{id}/leases`, `DELETE /workers/{id}/leases/{lease_id}`. |
| Worker operations | `POST /workers/{id}/{prompt,exec,cancel,control}`; `GET /workers/{id}/{sessions,logs,processes,shells,files}`, `GET /workers/{id}/sessions/{session_id}`, `POST /workers/{id}/sessions/{session_id}/{resume,terminate}`, `POST /workers/{id}/processes/kill`, `GET /workers/{id}/files/download`, `POST /workers/{id}/files/upload`, `POST /files/copy`. File scope applies to both sides of a copy. An upload with `subdir` resolves `path` inside it and needs a worker with the `confined` capability. |
| Exec, tasks and runbooks | `GET /exec`, `POST /exec`, `GET /exec/{id}`, `POST /exec/{id}/cancel`; `GET /tasks`, `GET /tasks/{id}`, `GET /tasks/{id}/output`, `GET /agents` (live agent tree), `POST /tasks/{id}/rerun`; `GET /runbooks`, `POST /runbooks`, `GET /runbooks/{id}`, `PUT /runbooks/{id}`, `DELETE /runbooks/{id}`, `POST /runbooks/{id}/run`. |
| Inventory and RMM | `GET /inventory`, `POST /workers/{id}/inventory`, `GET /usage`, `GET /accounts`, `PATCH /accounts/strategy`, `GET /roles`, `PUT /roles`; `GET /jobs`, `POST /jobs`, `DELETE /jobs/{id}`; `GET /groups`, `POST /groups`, `DELETE /groups/{id}`; `GET /webhooks`, `POST /webhooks`, `DELETE /webhooks/{id}`; `GET /device-owners`, `POST /device-owners`. |
| Admin assistant and settings | `GET /agent/config`, `POST /agent/{prompt,cancel,reset,approve}`, `GET /approvals`, `POST /approvals/{id}`; `GET /audit`, `GET /settings`, `PATCH /settings` ([SettingsPatch](src/server_settings/API.md#settingspatch)); `GET /telegram`, `PUT /telegram`, `POST /telegram/test`, `GET /telegram/commands`, `PUT /telegram/commands`. |
| Projects and provision | `GET /provision`, `POST /provision/{id}/{approve,deny,claim}`. Only an Admin bearer caller can claim an approved, single-worker request. Only the claim response carries the newly minted secret. `GET /projects`, `POST /projects`, `GET /projects/{id}`, `PUT /projects/{id}`, `DELETE /projects/{id}`, `PUT /projects/{id}/escape/{net_policy,podman_policy}`. Project create/update takes [ProjectSpec](src/projects/API.md#projectspec). `confined` is one-way; enabling Podman (also git or outside access, from any surface) on a confined project returns 409. |
| Main Agent | `GET /main/{prompt,config,schedules,history,memory,handoffs,designs}`, `POST /main/{prompt,cancel,approve}`, `POST /main/ask/{id}`, `GET /main/queue`, `DELETE /main/queue`, `DELETE /main/queue/{id}`, `PATCH /main/config`, `PUT /main/mode`, `DELETE /main/schedules/{id}`. An Admin bearer sets the mode. For `auto-all` or `full-auto`, send the matching `confirm` string. Native Main Agent clients receive live [`MainEventFrame`](../harness-wire/API.md#maineventframe) notifications over controller RPC (`main/event`). |
| Skills | `GET /main/skills`, `GET /projects/{id}/skills`; `PUT` and `DELETE` on `/main/skills/{name}` and `/projects/{id}/skills/{name}`. |
| SSE | `GET /events` (`alert` frames emit [`FleetAlert`](../harness-wire/API.md#harness_wirefleet_alert)), `GET /agent/stream`, `GET /workers/{id}/stream`, `GET /exec/{id}/stream`. |
| Tunnels and archives | `GET /tunnels` and `DELETE /tunnels/{id}` list and close native `fleet forward` tunnels. An Admin bearer can list existing shell recordings with `GET /recordings` or download a cast with `GET /recordings/{id}`. |

## Fleet and ACP RPC

The first newline-delimited JSON object selects `worker_hello` (→ [crates/harness-core/API.md#WorkerHello](../harness-core/API.md#workerhello)), `ctl_hello` (→ [crates/harness-core/API.md#CtlHello](../harness-core/API.md#ctlhello)), or legacy `hello`. Worker and controller connections receive → [crates/harness-core/API.md#Welcome](../harness-core/API.md#welcome). Use the authenticated connection for subsequent JSON-RPC. [Controller dispatcher](src/fleet/server/ctl.rs) · [Worker dispatcher](src/fleet/server/connection.rs) · [Legacy ACP bridge](src/remote.rs).

| Channel | Methods and contract |
|---|---|
| Controller inventory and work | `fleet/list` (selector), `fleet/exec` (selector and command), `fleet/tool` (selector, tool `name` and arguments), `fleet/prompt` (single worker, prompt and optional backend/model/timeout), `fleet/cancel` (`task_id`), `fleet/approve` (connection-bound approval). `fleet/event` and `fleet/result` carry streaming updates and results. Tool scope is derived from the actual tool, including when the caller uses `fleet/tool`. |
| Controller files | `fleet/files_list`, `fleet/files_stat`, `fleet/files_read`, `fleet/files_write`, `fleet/files_copy`. Worker and path checks precede dispatch. Copy checks source and destination independently. |
| Tunnel | `tunnel/open` accepts `worker` and nonzero `port` and returns `tunnel_id`. `tunnel/data` (`b64`), `tunnel/credit` (`bytes`) and `tunnel/close` (`reason`) use that ID, bound to the owning connection. |
| Controller Main Agent | `main/attach` (optional `since`, returns status and streams `main/event`), `main/prompt` (`text`), `main/cancel`, `main/approve` (`req_id`, `allow`), `main/history` (`limit`, default 100, max 500). Requires explicit `main` scope and a running hub. The caller acts at Operator level. |
| Worker to server | `fleet/permission_request` is a request. Notifications include `fleet/event`, `fleet/exec_out`, `fleet/task_done`, `shell/output`, `shell/exit`, `tunnel/data`, `tunnel/credit`, `tunnel/close`, `worker/interrupted_tasks` and `worker/goodbye`. See → [crates/harness-core/API.md#PermissionRequestParams](../harness-core/API.md#permissionrequestparams) and the fleet protocol types in that crate. |
| Legacy ACP | Standard ACP session methods are forwarded with server-side session ID mapping, neutral cwd and the MCP proxy. `harness/tool_call` is the MCP reverse bridge and `harness/account` conveys selected-account changes; in-band `⚠` quota warnings on turns are gated by `family_for(family).spec().in_band_quota_warnings`. The bridge handles `remote/file_transfer_start`, `remote/file_transfer_chunk` and `remote/file_transfer_finish` before allocating ACP capacity. The 32 MiB transfer cap, 128 KiB chunk cap, confined paths and digest checks apply. |

Protocol errors include `ERR_INVALID_PARAMS` (-32602) for malformed arguments, `ERR_METHOD_NOT_FOUND` (-32601) for unknown methods, `ERR_NO_WORKERS` (-32001) for empty eligible worker sets, `ERR_WORKER_BUSY` (-32003), `ERR_ACP_CAPACITY` (-32004), `ERR_WORKER_DISCONNECTED` (-32005), `ERR_DENIED` (-32006), `ERR_TIMEOUT` (-32008), and `ERR_TARGET_EXISTS` (-32009).

Legacy `hello` accepts an optional `token` or the pair `fleet_task,ticket`, plus `backend,cwd,role,model,reasoning,account,parent_account` and string arrays `tools,extra_tools` (only the scope-request, `skill_read`, `inbox` and `bug_report` extra tools are honored). Explicit account pins need the corresponding server policy and an eligible account. A successful `welcome` has `ok: true`, the selected `backend` and optional `model,reasoning,role,role_fallback,role_note,account`. The rejected form has `ok: false` and a redacted `error`.

The worker request dispatcher also accepts `fleet/tg_send`, `fleet/knowledge_call` and `fleet/bug_report`. All derive authorization from worker/task context; knowledge calls are refused for confined projects, while `fleet/bug_report` accepts any live task and returns only the bug id (see [bugs::judge](src/bugs/API.md#bugsjudge)). See → [crates/harness-core/API.md#TgSendParams](../harness-core/API.md#tgsendparams) and → [crates/harness-core/API.md#KnowledgeCallParams](../harness-core/API.md#knowledgecallparams). Server-to-worker calls include:

- `fleet/run_task` and `fleet/cancel` (→ [crates/harness-core/API.md#RunTaskParams](../harness-core/API.md#runtaskparams), [CancelTaskParams](../harness-core/API.md#canceltaskparams)). For a confined project the server sets `confined`, turns Podman, host git, knowledge and outside access off, denies scope requests, and refuses (`ERR_DENIED`) a worker without the `confined` capability.
- `fleet/steer` (mode `steer`, `queue` or `interrupt`) delivers a message to a running prompt task on a worker with the `task_steer` capability.
- `fleet/exec_stream`, `fleet/exec_cancel` and `harness/tool_call` (→ [crates/harness-core/API.md#ExecStreamParams](../harness-core/API.md#execstreamparams), [ExecCancelParams](../harness-core/API.md#execcancelparams), [ToolCallParams](../harness-core/API.md#toolcallparams)). Shell tool calls already approved by Main `auto-all`/`full-auto` carry `pre_approved` to workers with the `pre_approved_exec` capability.
- `shell/open`, `shell/attach`, `shell/close`, `shell/input`, `shell/resize`, `shell/ack` (→ [crates/harness-core/API.md#ShellOpenParams](../harness-core/API.md#shellopenparams)). Worker and server track the shell ID, viewer authority and output credits.
- `ping`, `worker/control`, `worker/configure`, `worker/logs`, `worker/kill`, `worker/probe_subdir`, `worker/lease_grant`, `worker/lease_revoke`. Worker capabilities, scope and connection ownership gate dispatch.

## MCP

[Ops registry](#ops) · [Admin schemas](src/admin/tools.rs) · [Main schemas](src/main_agent/tools.rs). Below, fields are strings unless typed otherwise. All inputs are objects. Both schema families disallow undeclared top-level properties. The Main action-based schema builder declares `action` required even where handlers default an omitted action.

| Tool | Actions and input fields |
|---|---|
| `admin_tokens` | `list` (default), `freeze`, `unfreeze`, `revoke`. Mutations take `id`. Main exposes `list` only. Token creation and renewal are human-operated Admin HTTP operations. |
| `admin_connections` | `list` or `disconnect`, which requires `conn_id` (integer ≥1). |
| `fleet` | `list`, `exec`, `tool`, `prompt`. Fields `selector,command,tool_name,prompt,backend,model,reasoning,cwd`; `tool_args` (object), `timeout_ms` (integer ≥0), `parallel` (integer 1–128). `action=tool` resolves `tool_name` through the same descriptor-first admission as the `worker_*` proxies (canonical name, alias, or proxy name; case and surrounding whitespace ignored); opted-out descriptors, recursive `fleet` and unknown tools are rejected. |
| `ask_human` | Main and optionally enabled for the Admin agent. Requires `question` and `options` (1–8 strings). Optional `timeout_secs` (integer 5–3600). The Admin agent schema also allows `chat_id` (integer, approved Admin chat). |
| `inbox` | Exposed on Main, Admin, and Telegram Admin when enabled (`OfferCondition::Inbox`; schema from `harness_agent::tools::inbox::schema`). Actions `peek, read` (read-only); lets an agent inspect pending queued/steer inbox messages. |
| `provision` | `request,status,cancel`. Fields `id,kind,name,profile,worker_id,note`, `tags` (string array), and `ttl_secs` (positive integer). Kind `worker,reactivate`, profile `restricted,full`. Excluded from `AutoAll`, but under Admin-enabled `FullAuto`, `request` immediately auto-approves the newly created request under the enabling Admin principal. |
| `update_request` | `request`. Fields `mode` (`source,binary`), `pull` (boolean), `source,sha256,worker_lite_source,worker_lite_sha256`. The handler accepts an older `build_web` input as a no-op. Source paths and binary sources are operator-controlled. |
| `project` | `list,show,create,pause,archive,annotate,approvals_list`; `id,name,worker_id,subdir,approval_id,note`. Human-owned permission and escape policy are enforced by the registry. |
| `handoff` | `list,start,status,cancel,reply,steer,transcript`; `id,project_id,title,spec,workflow,panel,text`, `mode` (`steer` default, `queue`, `interrupt`; for `steer`, which needs `id` and `text` and reaches the live manager task of a `direct` handoff), `acceptance` (string array), `limit` (integer 1–200), `timeout_secs` (integer ≥0). Workflow `direct,design_loop`. |
| `main_memory` | `list,read,write,delete`; `name,content`. |
| `knowledge` | `index,search,get,upsert,link,unlink,links,delete,refresh`; `project_id,slug,parent_slug,query,title,body`, `kind` ([PageKind](src/knowledge/API.md#pagekind), snake case), `limit` (integer 1–50), `depth` (integer 1–2). Links use `link_kind` ([LinkKind](src/knowledge/API.md#linkkind)), `relation` ([LinkRelation](src/knowledge/API.md#linkrelation)), `target_project_id,target_slug,target_ref,label` directly or as entries of `links` (up to 64 objects, see [PageLinkInput](src/knowledge/API.md#pagelinkinput)). Attribution is server-derived. |
| `bug_report` | `report,list,show`; `id,title,kind,severity,component,repro,error_excerpt,status`, `limit` (integer 1–100). See [BugKind](src/bugs/API.md#bugkind), [Severity](src/bugs/API.md#severity), [BugStatus](src/bugs/API.md#bugstatus). A `report` missing `kind`, `severity` or `component` is queued for background classification. |
| `schedule` | `create,list,cancel`; `id,label,prompt`, `delay_secs` (integer 10–2592000), `interval_secs` (integer 60–2592000). |
| `diagnostics` | `overview,worker_logs,handoff_detail,config`; `worker_id,id`, `limit` (integer 1–200). |
| `telegram` | `status,list,get_commands,set_commands,force_sync_commands,notify,send_document`; `commands` (up to 30 objects with required string `command,description`), `chat_id` (integer, configured chat; defaults to the approval Admin chats), `text` (for `notify`), and for `send_document`: `path`, `worker_id` (read `path` from that worker), `caption`, `filename`. Reads need no approval. On Main, `notify` and `send_document` need none and the other mutations need Admin; on AdminMcp and TelegramAdmin every mutation needs Admin. |
| `tg_send` | Send through the host `tg-send` CLI to any chat it can reach, not only configured ones. `message`, `files` (string array, up to 10; at least one of the two), `to` or `chat_id` (integer), `worker_id`, `parse_mode` (`Markdown,MarkdownV2,HTML`), `no_group,separate_message,silent,dry_run` (booleans), `timeout_secs` (integer 5–120, default 60). On Main, Admin approval only when a recipient is not registered in the `tg-send` address book (also asked under `auto-all`); Admin approval on AdminMcp and TelegramAdmin. |
| `tg_contacts` | Main only. `action` (`list,unregistered,add`, default `list`). `list` returns `name,chat_id,role,note` of the `tg-send` address book. `unregistered` returns the stranger inbox newest first as untrusted `<data>`, without registered chats; `limit` (default 20, max 50), `chat_id` filter. `add` takes `name` (1–32 letters, digits, `_.-`), non-zero `chat_id`, optional single-line `role,note` (100 chars); it refuses an existing name or chat_id, runs `tg-send users add`, needs Admin approval (also under `auto-all`) and only allows sending, not bot access. |
| `skill_read` | Schema from → [crates/harness-agent/API.md#skills](../harness-agent/API.md#skills-crateskills). Requires a string `id` from the session's skill index. The server derives the skill tier and scope. |
| `worker_<tool>` | Main profile only. One proxy per workspace descriptor that opts into remote execution (`FleetWorker` surface, `project_remote`, a valid worker rule); today `worker_ls`, `worker_read`, `worker_edit`, `worker_shell`, `worker_search`. Input `{ project_id \| worker_id, arguments }`: exactly one of `project_id` (registered active project, confines the call to its worker subdirectory) or `worker_id` (exact worker ID, requires worker-wide authority), plus `arguments` matching the descriptor's own input schema. Anything else is rejected, including `project_root`, leases, dispatch IDs and principals, which are server-owned. Execution happens on the worker; the server never reads its own workspace for these calls. Read rules need no approval; edit and exec rules need an operator. |

### Operation registry, recognition, and directives

`crate::ops` (`src/ops/`) is the single source of truth for static server MCP operations (`SERVER_OPS`), profile/surface exposure (`ServerSurface::{Main, AdminMcp, TelegramAdmin}`, `SurfaceOffers`), schemas, ACP name resolution/admission (`canonical_server_op_name`, `is_tool_admitted`), read-only and approval classifiers (`is_admin_tool_read_only`, `required_approval`), and `AutoModePolicy` (`Covered` by default; `ExcludedFromAutoAll` on `admin_tokens`, `provision`, `update_request`, `tg_send`, `tg_contacts`; under `auto-all` these still allow what their `auto_safe` admits). `main_agent::tools` and `admin::tools` are thin wrappers over `crate::ops`:

- `MAIN_TOOL_NAMES` lists only the static Main operations; `ADMIN_TOOL_NAMES` lists the `admin_base` operations (`admin_tokens`, `admin_connections`, `fleet`).
- `ops::main_tool_names()` (re-exported in `main_agent::tools`) chains `MAIN_TOOL_NAMES` with each remote spec's canonical `worker_<name>` (from `harness_core::tools::remote_workspace_tools()`); `is_main_tool(&str) -> bool` is its exact (case- and whitespace-sensitive) membership test.
- `main_agent::tools::worker_proxy_schemas() -> Vec<Value>` generates one strict schema per spec: an object with `project_id`, `worker_id` and `arguments` (the descriptor schema, with `$defs`/`definitions` hoisted to the root), `required: ["arguments"]`, `oneOf: [{required: ["project_id"]}, {required: ["worker_id"]}]` and `additionalProperties: false`. `ops::main_tool_schemas()` appends them. Adding a descriptor that opts in is enough to advertise it; `ops` validates prefix/collision invariants via `validate_catalog()`.
- `MAIN_DIRECTIVE` (`main_agent/mod.rs`) and `render_admin_system_directive` (`admin/agent.rs`, used in `admin/agent/session.rs`) render their tool lists directly from `ops`.

`admin-mcp` serves `ops::admin_mcp_schemas(main_profile, opts, telegram)`: `main_tool_schemas()` when `MINI_HARNESS_ADMIN_MCP_PROFILE=main`, otherwise the Admin MCP tools (which include `inbox`, `tg_send`, optional `ask_human`, and optional `telegram`, and never list `worker_*`), rejecting any unadvertised call before forwarding.

ACP permission recognition (`is_admin_mcp_tool`) resolves canonical names via `ops::canonical_server_op_name` (including `worker_*` names), while `admin/agent/bridge.rs` (`acp_permission_admits`) blocks `worker_*` proxies on non-Main sessions. `is_admin_tool_read_only` classifies an exact `worker_*` proxy name by its descriptor rule alone and `fleet(action=tool)` by `fleet::server::admit_ctl_tool(tool_name)`, so direct and nested calls cannot disagree: `ReadPath`/`Traverse` rules and the legacy `ls`/`search` routes are read-only; edit, exec, `subagent`, opted-out and unknown tools are not. Whether a read-only call needs approval is decided by the approval gate, not by this classification.

## Rust library

[src/lib.rs](src/lib.rs) exports the modules below. It also re-exports `acp`, `backends`, `config`, `history`, `mcp`, `settings`, and `tools` from [harness-agent](../harness-agent/API.md), and `permission` and `rpc` from [harness-core](../harness-core/API.md). Public wire DTOs (`TokenView`, `MainEventFrame`, `MainEventBody`, `FleetAlert`) live in [harness-wire](../harness-wire/API.md). Type blocks show public fields and variants. Signature blocks omit method bodies and opaque fields. Derived traits and explicit trait implementations appear with the associated type. Public visibility and compilation guards follow the source. The crate itself declares no optional Cargo features.

### Modules

Each module's API reference lives next to its source. Anchors below resolve to the owning file.

| Module | API reference |
|---|---|
| `account_health` | [src/account_health/API.md](src/account_health/API.md) |
| `admin` | [src/admin/API.md](src/admin/API.md) |
| `bugs` | [src/bugs/API.md](src/bugs/API.md) |
| `db` | [src/db/API.md](src/db/API.md) |
| `fleet` | [src/fleet/API.md](src/fleet/API.md) |
| `knowledge` | [src/knowledge/API.md](src/knowledge/API.md) |
| `main_agent` | [src/main_agent/API.md](src/main_agent/API.md) |
| `ops` | [ops](#ops) |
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

### ops

[Source](src/ops/mod.rs) (`catalog`, `policy`, `registry` submodules, all `pub`).

```rust
pub const WORKER_PROXY_PREFIX: &str = "worker_";
pub const INTENTIONAL_AGENT_TOOL_OVERLAPS: &[&str];
pub const SERVER_OPS: &[ServerOpDescriptor];
pub const ADMIN_TOOL_NAMES: &[&str];
pub const MAIN_TOOL_NAMES: &[&str];

pub enum ServerSurface { Main, AdminMcp, TelegramAdmin }
pub enum OfferCondition { Always, AskHuman, TelegramBridge, Inbox }
pub enum AutoModePolicy { Covered /* default */, ExcludedFromAutoAll }
pub struct SurfaceExposure { pub surface: ServerSurface, pub condition: OfferCondition, pub schema: fn() -> Value }
pub struct SurfaceOffers { pub with_ask_human: bool, pub with_telegram: bool, pub with_inbox: bool }
impl SurfaceOffers {
    pub const fn main() -> Self;
    pub const fn admin(opts: AdminMcpOptions, with_telegram: bool) -> Self;
    pub const fn telegram_admin(with_telegram: bool) -> Self;
    pub const fn matches(self, condition: OfferCondition) -> bool;
}
pub struct ServerOpDescriptor {
    pub id: &'static str, pub name: &'static str, pub aliases: &'static [&'static str],
    pub surfaces: &'static [SurfaceExposure], pub admin_base: bool, pub is_main_orchestration: bool,
    pub read_only: fn(&Value) -> bool, pub approval: fn(ServerSurface, &Value) -> Option<AdminLevel>,
    pub auto_safe: fn(&Value) -> bool, pub auto_mode: AutoModePolicy,
}
impl ServerOpDescriptor {
    pub const fn is_admin_base(&self) -> bool;
    pub const fn is_main(&self) -> bool;
    pub fn exposure(&self, surface: ServerSurface) -> Option<&'static SurfaceExposure>;
    pub fn is_offered(&self, surface: ServerSurface, offers: SurfaceOffers) -> bool;
    pub fn matches_normalized(&self, lower: &str) -> bool;
}
pub enum OpRegistryError { /* InvalidId, DuplicateId, InvalidName, DuplicateNameOrAlias, ReservedWorkerPrefix, WorkerProxyCollision, AccidentalAgentOverlap, StaleIntentionalOverlap, EmptySurfaces, DuplicateSurface, InvalidSchema */ }

pub fn surface_for_policy(policy: &AdminToolPolicy, has_telegram_hub: bool) -> (ServerSurface, SurfaceOffers);
pub fn server_op(name: &str) -> Option<&'static ServerOpDescriptor>;
pub fn main_op(name: &str) -> Option<&'static ServerOpDescriptor>;
pub fn canonical_server_op_name(name: &str) -> Option<&'static str>;
pub fn normalize_op_name(raw: &str) -> String;
pub fn main_tool_names() -> impl Iterator<Item = &'static str>;
pub fn is_main_tool(name: &str) -> bool;
pub fn is_main_orchestration(name: &str) -> bool;
pub fn is_tool_admitted(surface: ServerSurface, offers: SurfaceOffers, name: &str) -> bool;
pub fn profile_tool_names(surface: ServerSurface, offers: SurfaceOffers) -> Vec<&'static str>;
pub fn profile_schemas(surface: ServerSurface, offers: SurfaceOffers) -> Vec<Value>;
pub fn admin_tool_schemas_with_opts(opts: AdminMcpOptions) -> Vec<Value>;
pub fn admin_mcp_schemas(main_profile: bool, opts: AdminMcpOptions, telegram: bool) -> Vec<Value>;
pub fn main_tool_schemas() -> Vec<Value>;
pub fn is_admin_tool_read_only(name: &str, arguments: &Value) -> bool;
pub fn required_approval(surface: ServerSurface, name: &str, args: &Value) -> Option<AdminLevel>;
pub fn main_orchestration_required_approval(name: &str, args: &Value) -> Option<AdminLevel>;
pub fn main_mode_allows(mode: MainApprovalMode, tool_name: &str, args: &Value) -> bool;
pub fn validate_ops(ops: &[ServerOpDescriptor]) -> Result<(), OpRegistryError>;
pub fn validate_catalog() -> Result<(), OpRegistryError>;
```
