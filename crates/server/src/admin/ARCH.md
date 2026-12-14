<!-- synced_at: 61aa028 -->
# Admin server internals

[Server architecture](../../ARCHITECTURE.md) · [Admin HTTP contract](../../API.md#admin-http)

## Listener and request flow

`run_admin_server` validates the bind, builds `AdminAuth`, seeds recording policy and enters `serve_admin_with_listener`. The bounded HTTP/1.1 parser rejects folded headers, conflicting lengths, chunked input, control characters and oversized requests. It has a 16 KiB header limit, 256 KiB body limit and 64-header limit. The listener applies a read timeout and separate total and unauthenticated connection budgets.

The public UI and session routes run before authentication, along with login, OIDC and Telegram webhook ingress. The response writer sets security headers and the embedded UI gets a per-request CSP nonce. Ordinary authenticated requests follow this order.

1. Authenticate a bearer or `mh_admin` cookie. Cookie sessions require CSRF on mutations and expire on idle or absolute TTL or backing token death.
2. Charge the authenticated per-token budget. Authentication failures have their own limiter.
3. Enforce the central route-level RBAC and group-scope table.
4. Check step-up for sensitive operations, dispatch to the route module, and audit mutations and denials.

Routes are split between `api/routes_*.rs`, `main_api` and `rmm_api`. `main_api` owns projects, skills, provision requests and Main control. `rmm_api` handles inventory (JSON/CSV), usage, roles/accounts, jobs, groups, webhooks, device owners and OIDC. Unknown routes and methods default to Admin at the authorization layer.

## Roles, SSO and step-up

Viewer < Operator < Admin. Group bindings cap principals to the binding role and require all scope tags on the server's admin tag set. Empty scope grants nothing. Retagging requires Admin on both old and proposed sets. A principal without a binding retains fleet-wide token-level access.

OIDC uses Authorization Code + PKCE with state, verifier and nonce bound to the browser flow. The issuer must use HTTPS, and the redirect must use HTTPS or loopback. The ID token returned directly by the token endpoint over validated TLS is checked for issuer, audience/authorized party, expiry (60-second skew) and nonce. The configured group claim is mapped through `group_role_map`. A principal without a mapped group is rejected. SSO sessions last up to eight hours. Group bindings match user, group or token subjects. Observed device ownership never grants authorization. `oidc.json`, `device_owners.json` and `groups.json` hold settings and mappings beside the token store.

Cookie mutations with elevated authority require a fresh step-up grant. Bearer auth is fresh per request. Reauth validates the current principal and uses the existing failure limiter. Configurable step-up defaults to five minutes with a 12-hour cap. `remember_session` can extend the grant to session lifetime except under `internet`. Tightening the window drops remembered grants. Security-lowering `PATCH /api/settings` requires step-up and audits the affected fields. `totp` enforces replay protection and single-use recovery codes.

## Streams, shells and tunnels

`api/sse.rs` streams the registry, web assistant, Main Agent, worker console and bulk exec feeds. The connection feed sends keepalives and periodically revalidates credentials. `AdminWorkerHub` and `BulkExecManager` keep bounded rings and broadcast channels so reconnecting consumers can catch up. Bulk exec limits worker parallelism and tracks per-worker outcomes.

Shell WebSockets redeem single-use tickets for open, reattach or shadow. VNC issues 30-second single-use tickets bound to principal/session, peer, worker, port and Origin. The WebSocket redeems the ticket and relays binary data. Optional VNC recording writes only the screen direction to owner-only `.vncrec` files, with a 30-day purge policy and 256 MiB cap. RDP needs a loopback `guacd`, a Guacamole handshake, and a one-shot loopback splice to the worker's port 3389. Credentials travel only in the Guacamole connect instruction. RDP has no recording.

Shell recordings use shared asciicast v2 codecs. The server owns the async writer, retention, caps and `recordings/index.jsonl` plus the `.cast` files.

## Web admin assistant

`AdminAgent` owns an ACP session, bounded event/approval buffers, and a stdio MCP bridge. It applies the tool allowlist, redacts outbound payloads and checks the resolver's level against each pending approval's `required_level`. An eligible read-only action can be auto-approved by policy. The Main Agent reuses the implementation with its own tool policy, events and persistence.
