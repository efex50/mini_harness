<!-- synced_at: 023f97c -->
# harness-wire crate architecture

`harness-wire` holds the **public wire DTOs** that the server emits over its bearer Admin HTTP API and that Rust consumers (`client::admin_http`, the Neovim bridge, later `main_client`) decode. One Rust type is the single source of truth for the JSON shape, so adding a public field is one edit instead of a server struct plus a hand-copied client struct (the old client `AdminToken` silently dropped `effective_status` / `expiring_soon`).

- [Public API](API.md)

## Boundaries

- Dependencies: `serde`, `serde_json` only. No I/O, no async, no internal crates.
- **Never** a dependency of `harness-core`, `worker` or `worker-lite` (it would pull `Role` / `AdminLevel` / `TokenScope` into the lightweight worker). Today only `server` and `client` depend on it.
- Only *views* live here. Persistence records (`TokenRecord`, `PersistedStore`, `CliTokenEntry`, `TokenStoreInner`), auth identities, secret hashes and secret-bearing one-shot responses (`CreatedToken`) stay in `server` and keep their narrow visibility.
- Behaviour that needs server-only types stays in the server as an extension trait (`TokenScopeExt`: `normalized`, `allows_worker`). Only pure behaviour (`Display`, `FromStr`, `allows_action`, `allows_tool`) lives with the type.
- No TypeScript generation: the Web UI is gone and the only consumers are Rust (and Lua through bridge RPC mappings).

## Compatibility rules

- Fields added after the first release carry `#[serde(default)]`; optional-and-omittable fields use `skip_serializing_if`. Unknown JSON fields are ignored (no `deny_unknown_fields`) so an older client decodes a newer server's output.
- Enums use `snake_case` and are strict on decode: an unknown role/status/source/level is a decode error (pinned by a fixture). Adding a variant is a wire-compatible change for the server only after clients have been updated.
- `TokenView::effective_status` is a free-form string (`active`/`frozen`/`revoked`/`expired`/`exhausted`); do not map it onto `TokenStatus`. It is empty when the server is too old to send it.
- `crates/harness-wire/tests/token_fixtures.rs` holds hand-written JSON fixtures (managed, CLI, all-optionals, legacy/older-server, absent vs `null`, enum spellings). They are the independent oracle: change them deliberately, never regenerate them from the types.

## Module map

| Module | Contents |
|---|---|
| `tokens` | `TokenView`, `TokenScope`, `Role`, `AdminLevel`, `TokenStatus`, `TokenSource`, `ParseEnumError` |

## Consumers

- `server`: `fleet::tokens` re-exports the types from their historical paths (`crate::fleet::tokens::{Role, AdminLevel, TokenScope, TokenSource, TokenStatus, TokenView}`) and builds `TokenView` in `record_to_view_at` / `CliTokenEntry::to_view`.
- `client`: `admin_http::AdminToken` is a type alias of `TokenView`.
