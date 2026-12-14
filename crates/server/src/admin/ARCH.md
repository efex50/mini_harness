<!-- synced_at: 5c1165e -->
# Admin server internals

[Server architecture](../../ARCHITECTURE.md) · [Admin HTTP contract](../../API.md#admin-http)

## Listener and request flow

`run_admin_server` validates the bind and enters `serve_admin_with_listener`. The bounded HTTP/1.1 parser rejects folded headers, conflicting lengths, chunked input, control characters and oversized requests. The listener applies a read timeout and separate total and unauthenticated connection budgets.

`GET /` returns JSON 404. Telegram webhook ingress uses the configured Telegram webhook secret. For Admin requests the listener validates Host, authenticates the bearer and checks Origin when supplied. It charges the per-token request budget, checks the central RBAC and group-scope table, dispatches the request, and audits mutations and denials. Authentication failures have a separate limiter.

Routes are split between `api/routes_*.rs`, `main_api` and `rmm_api`. `main_api` handles Main Agent control, projects, skills and provisioning. `rmm_api` handles inventory, usage, roles/accounts, jobs, groups, webhooks and device owners.

## Roles and claims

Viewer < Operator < Admin. Group bindings cap principals to the binding role and require all scope tags on the server's admin tag set. Empty scope grants nothing. Retagging requires Admin on both old and proposed tag sets. A bearer principal without a binding retains fleet-wide token-level access. Observed device ownership does not authorize access. `admin/device_owners.rs` manages `device_owners.json` beside the token store.

Security-lowering `PATCH /api/settings` requires Admin bearer authorization and audits the changed fields. `PUT /api/main/mode` accepts `full-auto` with an Admin bearer and `"confirm": "full-auto"`. Telegram keeps its separate private Admin step-up flow. The activation secret for approved one-worker provisioning is minted on claim and returned only to the Admin bearer caller.

## Streams, tunnels and archives

`api/sse.rs` serves `/api/events`, `/api/agent/stream`, `/api/workers/:id/stream` and `/api/exec/:id/stream`. Streams send keepalives and revalidate active credentials. Retained event rings provide bounded catch-up where supported. Main Agent events reach native clients through controller RPC.

Native `fleet forward` opens a TCP tunnel over controller RPC. Admin HTTP lists and closes tunnels. Worker allowlists and consent still apply. The recording store reads `recordings/index.jsonl` and existing asciinema `.cast` files for authenticated list and download requests.

## Agent isolation

`AdminAgent` uses the authenticated loopback MCP bridge. The Admin token tool lists, freezes, unfreezes and revokes tokens. Main policy exposes only the list operation. Token creation and renewal go through human-operated Admin HTTP. The assistant stream carries redacted events and the Main Agent keeps zero subscribers on `admin_events_tx`.
