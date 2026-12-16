<!-- synced_at: HEAD_AFTER_COMMIT -->
# harness-wire crate architecture

`harness-wire` holds the **public wire DTOs** that the server emits over its bearer Admin HTTP API (`GET /api/tokens`, `POST /api/tokens`, `GET /api/events`) and controller RPC (`main/event`) and that Rust consumers (`client::admin_http`, `client::main_client`, the Neovim bridge) decode. One Rust type is the single source of truth for each public JSON shape, so adding a public field is one edit instead of a server struct plus a hand-copied client struct (the old client `AdminToken` silently dropped `effective_status` / `expiring_soon`, and the old `main_client` failed to decode fleet-forwarded `provision_card` frames).

- [Public API](API.md)

## Boundaries

- Dependencies: `serde`, `serde_json` only. No I/O, no async, no internal crates.
- **Never** a dependency of `harness-core`, `worker` or `worker-lite` (it would pull `Role` / `AdminLevel` / `TokenScope` into the lightweight worker). Today only `server` and `client` depend on it.
- Only *views* and public wire frames live here. Persistence records (`TokenRecord`, `PersistedStore`, `CliTokenEntry`, `TokenStoreInner`), auth identities, secret hashes, secret-bearing one-shot responses (`CreatedToken`), and server-internal `FleetEvent` stay in `server` and keep their narrow visibility.
- Behaviour that needs server-only types stays in the server as an extension trait (`TokenScopeExt`: `normalized`, `allows_worker`). Only pure behaviour (`Display`, `FromStr`, `allows_action`, `allows_tool`) lives with the type.
- No TypeScript generation: the Web UI is gone and the only consumers are Rust (and Lua through bridge RPC mappings).

## Compatibility rules

- Fields added after the first release carry `#[serde(default)]`; optional-and-omittable fields use `skip_serializing_if`. Unknown JSON fields are ignored (no `deny_unknown_fields`) so an older client decodes a newer server's output.
- Enums use `snake_case`: `Role`, `TokenStatus`, and `AdminLevel` stay strict on decode because the server deserializes them in API inputs/persisted records (pinned by fixtures), whereas `TokenSource` includes `#[serde(other)] Unknown` for forward-compatible client `TokenView` decoding. Adding a strict variant is wire-compatible for the server only after clients have been updated.
- `TokenView::effective_status` is a free-form string (`active`/`frozen`/`revoked`/`expired`/`exhausted`); do not map it onto `TokenStatus`. It is empty when the server is too old to send it.
- `crates/harness-wire/tests/token_fixtures.rs` holds hand-written JSON fixtures (managed, CLI, all-optionals, legacy/older-server, absent vs `null`, enum spellings) and `crates/harness-wire/tests/main_event_fixtures.rs` holds frozen producer fixtures for all 28 Main event kinds plus fallback cases. They are the independent oracles: change them deliberately, never regenerate them from the types.
- **Main events (`main_events`):** `MainEventBody::from_parts` never fails: an unknown kind, or a known kind whose payload is not an object / fails field decoding, becomes `MainEventBody::Unknown` carrying the raw payload unchanged. Structs use `#[serde(default)]`, lenient text/bool decoders, and no `deny_unknown_fields` (so re-encoding a known kind drops unknown fields; only `Unknown` re-encodes byte-for-byte). Frame `kind` is authoritative; `to_payload` re-inserts the inner tag (`"kind"` for forwarded AdminAgent events, `"type"` for fleet-forwarded events, none for hub-native events).
- **Fleet alerts (`fleet_alert`):** `FleetAlert::kind` stays a free `String` (passing sanitised unknown RMM event names through alongside the nine `KNOWN_KINDS`), with `#[serde(default)]` on all fields and `skip_serializing_if = "Option::is_none"` on `worker_id` and `ts_ms`.

## Module map

| Module | Contents |
|---|---|
| `tokens` | `TokenView`, `TokenScope`, `Role`, `AdminLevel`, `TokenStatus`, `TokenSource`, `ParseEnumError` |
| `main_events` | `MainEventFrame`, `MainEventBody`, `KINDS` (28 known kinds + `Unknown`), payload structs and `HandoffProgressPayload` |
| `fleet_alert` | `FleetAlert`, `kinds`, `KNOWN_KINDS` |

## Consumers

- `server`: `fleet::tokens` re-exports the token types from their historical paths (`crate::fleet::tokens::{Role, AdminLevel, TokenScope, TokenSource, TokenStatus, TokenView}`) and builds `TokenView` in `record_to_view_at` / `CliTokenEntry::to_view`; `main_agent::MainEvent` aliases `MainEventFrame` and `main_agent/{mod,workflow}.rs` publish `MainEventBody`; `admin::api::sse::project_fleet_alert` projects `FleetEvent` to `FleetAlert` for `/api/events`.
- `client`: `admin_http::AdminToken` is a type alias of `TokenView`; `main_client::parse_main_event` decodes `MainEventBody::from_parts` preferring the frame `kind` and falling back to `payload.kind` for bare payloads.
