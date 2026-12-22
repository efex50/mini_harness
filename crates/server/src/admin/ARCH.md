<!-- synced_at: b2698ec -->
# Admin server internals

[Server architecture](../../ARCHITECTURE.md) · [Admin HTTP contract](../../API.md#admin-http)

## Listener and request flow

`run_admin_server` validates the bind and enters `serve_admin_with_listener`. The bounded HTTP/1.1 parser rejects folded headers, conflicting lengths, chunked input, control characters and oversized requests. The listener applies a read timeout and separate total and unauthenticated connection budgets.

`GET /` returns JSON 404. Telegram webhook ingress uses the configured Telegram webhook secret. For Admin requests the listener validates Host, authenticates the bearer and checks Origin when supplied. It charges the per-token request budget, checks the central RBAC and group-scope table, dispatches the request, and audits mutations and denials. Authentication failures have a separate limiter.

Routes are split between `api/routes_*.rs`, `main_api` and `rmm_api`. `main_api` handles Main Agent control (`PATCH /api/main/config` is Admin-only and audited as `main.config`; `apply_config_patch` accepts only keys whose `harness_agent::settings` descriptor supports `SettingSurface::AdminApi` (today `compact_stale_ttl_secs`, `subagent_default_backend`), validates every field with `validate_json_value` before applying any, rejects unknown or empty bodies with 400, and saves `settings.json`; `null` resets a key. `subagent_default_backend` is checked against `backends::selection::settings_ids()` through the schema. The response is `config_view`: mode, backend, model, stored vs effective TTL and the default backend), projects, skills and provisioning. `rmm_api` handles inventory, usage, roles/accounts (`GET /api/accounts` is read-only for unscoped Admins and `sanitize_accounts` strips `native` and redacts secrets with no account-profile mutation/login routes; `PATCH /api/accounts/strategy` updates `account_strategy`; `/api/roles` inspects/updates role candidates), jobs, groups, webhooks and device owners. `api/helpers.rs` (`build_agent_config_payload`) populates `GET /api/agent/config` backends and models from `crate::backends` (`picker_backends()`, `merge_models`, `catalog_models_for`, `reasoning_levels_for_model`).

## Roles and claims

Viewer < Operator < Admin. Group bindings cap principals to the binding role and require all scope tags on the server's admin tag set. Empty scope grants nothing. Retagging requires Admin on both old and proposed tag sets. A bearer principal without a binding retains fleet-wide token-level access. Observed device ownership does not authorize access. `admin/device_owners.rs` manages `device_owners.json` beside the token store.

Security-lowering `PATCH /api/settings` requires Admin bearer authorization and audits the changed fields. `PUT /api/main/mode` accepts `full-auto` with an Admin bearer and `"confirm": "full-auto"`. Telegram keeps its separate private Admin step-up flow. The activation secret for approved one-worker provisioning is minted on claim and returned only to the Admin bearer caller.

## Streams, tunnels and archives

`api/sse.rs` serves `/api/events`, `/api/agent/stream`, `/api/workers/:id/stream` and `/api/exec/:id/stream`. Streams send keepalives and revalidate active credentials. Retained event rings provide bounded catch-up where supported. `project_fleet_alert` (`sanitize_fleet_alert`) projects `FleetEvent` to strictly sanitized `harness_wire::fleet_alert::FleetAlert` values for `/api/events` `alert` frames (with scope/level filtering and `safe_id`). Main Agent events reach native clients through controller RPC.

Native `fleet forward` opens a TCP tunnel over controller RPC. Admin HTTP lists and closes tunnels. Worker allowlists and consent still apply. The recording store reads `recordings/index.jsonl` and existing asciinema `.cast` files for authenticated list and download requests.

## Agent isolation

`AdminAgent` uses the authenticated loopback MCP bridge (`admin/agent/bridge.rs`, sharing `harness_core::rpc::{BridgeToolCall, rpc_result, rpc_error}` and echoing explicit `null` IDs; `admin/api.rs` uses `harness_core::tls::TlsAcceptor`). Server operation names, surface exposure (`ServerSurface::{Main, AdminMcp, TelegramAdmin}`, `SurfaceOffers`), schemas, ACP tool admission, read-only classification and approval levels live in `crate::ops` (`src/ops/`). `admin/tools.rs` is a thin wrapper over `ops`, and `admin/agent.rs` / `admin/agent/session.rs` call `render_admin_system_directive` from `ops::profile_tool_names(ServerSurface::AdminMcp, ...)` so the system prompt lists exactly the active MCP tools.

`AdminAgent` dispatch (`admin/agent/tools.rs`) computes surface/offers via `ops::surface_for_policy`, checks `ops::is_tool_admitted` and `ops::is_main_orchestration`, and resolves `ops::required_approval`. `run_approval_gate` caps human-prompted turns at `prompting_level()` even under `full-auto`, while internal/system turns without a prompter fall back to `full_auto_enabled_by()` Admin level. Loopback ACP permission handling (`admin/agent/bridge.rs`) uses `acp_permission_admits(main_tools, name)` so non-Main sessions never auto-allow `worker_*` proxies. The Admin token tool lists, freezes, unfreezes and revokes tokens; Main policy exposes only the list operation (`AutoModePolicy::ExcludedFromAutoAll`). Token creation and renewal go through human-operated Admin HTTP. The assistant stream carries redacted events and the Main Agent keeps zero subscribers on `admin_events_tx`.

## Outbound files (`tg_send`)

`admin/tg_send.rs` holds the `tg_send` tool and the file loading shared with `telegram(action="send_document")`; the input contracts are in the [MCP table](../../API.md#mcp). Arguments are validated before any approval gate. `tg_send` runs the `tg-send` binary from `PATH` (else `~/.local/bin/tg-send`) with no shell and no stdin, kills it 10 s after `timeout_secs`, and returns stdout/stderr redacted and capped at 8 KiB each. `message` is redacted; file contents are sent as they are. `send_document` uploads one non-empty file through the configured bridge. Both cap a file at 50 MiB.

A server-local file must be a regular file outside the block list, checked on the raw, normalized and canonical path: default secret files and policy files, `/proc`, `/sys`, `/dev`, `.ssh`, `.aws`, `.gnupg`, the data, config, accounts and Telegram directories, `tg-send` and `mini_harness` config/data, login and history files of other tools (`CREDENTIAL_PATHS`), and the server's token store, settings, lease key, audit log and state directory. A `worker_id` path is read over the worker file RPC after a lexical subset of these checks (secret, system, dot-directory and credential names); `tg_send` stages such files in a private temporary directory removed after the call.

Audit records (`tg_send.tool`, `telegram.tool`) hold counts, flags, target, file name and size, never message or caption text or file paths (the redacted error text of a failed call can still name a path). Approval views and summaries are redacted.

`admin/tg_contacts.rs` holds the Main-only `tg_contacts` tool over the same address book and the [stranger inbox](../telegram/ARCH.md#inbound-routing-and-roles). It never returns other config keys, and checks for an existing name or chat_id both before approval and before running `tg-send users add` (which would overwrite).

