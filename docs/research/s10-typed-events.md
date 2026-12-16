<!-- synced_at: 3b853f5 -->
# S10 — Typed public events (design)

Status: in progress (designer/manager run, 2026-12-16; see §9 for what is done). Behaviour-preserving: same event names,
same field names, same JSON values. Deviations are listed in §7 and nowhere else.

## 1. Facts (inventory, verified against 3b853f5)

- **Transport.** There is no `/api/main/events` SSE route. Main Agent events reach clients over the
  ctl RPC: `main/attach` (optional `since`) replays the in-memory ring and then streams JSON-RPC
  notifications `main/event` whose params are the server `MainEvent` frame
  `{id, ts_ms, kind, payload}` (`fleet/server/ctl.rs:504-527`). No per-audience filter there.
- **Ring.** `EVENT_RING = 500`, broadcast cap 512 (`main_agent/mod.rs:66-67`); `subscribe(since)`
  takes backlog `id > since` and the live receiver under one lock (`mod.rs:934`). Lagged
  receivers skip silently.
- **History** (`main/history`, `GET /api/main/history`) returns `HistoryEntry` (`kind` =
  `meta|turn|tool|subagent`), not events. The client decodes none of them (it only replays the
  ring via `main/attach`); this stays so (decoding them would duplicate the ring replay).
- **Redaction.** `MainAgentHub::publish` runs `redact_value` on every payload before ring/broadcast
  (`mod.rs:948`). The Viewer key blocklist of `/api/agent/stream` is *not* applied to the Main
  stream today (approval `args` reach `main/event`); S10 must not widen this, and does not
  narrow it either (out of scope; noted as risk).
- **Producers.**
  - Forwarded AdminAgent Viewer events (`spawn_forwarders`, `mod.rs:964-1027`, source
    `admin/agent/{bridge,tools,guards,session,recovery,models}.rs`). Their payload carries its
    own `"kind"` equal to the frame kind: `agent`, `thought`, `tool_call`, `tool_update`,
    `status`, `config_updated`, `blocked`, `approval_request`, `approval_resolved`, `tool`, `user`,
    `turn_start`, `reset`, `turn_done`, `error`.
  - Hub-native (payload has **no** `kind`): `mode_changed` (`mod.rs:855`), `compacted` (1152),
    `queue_updated` (1236), `ask_human` (1843; workflow.rs:1032 adds `handoff_id`),
    `ask_resolved` (1876; workflow.rs:1341), `handoff_note` (workflow.rs:996),
    `handoff_progress` (workflow.rs:1067 `{id,phase,summary}`; workflow.rs:1530
    `{id,event,title}`), `handoff_done` (1089), `handoff_error` (1114).
  - Fleet-forwarded (`mod.rs:1029-1050`): payload = `FleetEvent` JSON tagged `"type"`:
    `provision_card` (`type: provision_requested`), `provision_resolved`, `worker_approval`
    (`type: worker_approval_requested`), `worker_approval_resolved`. `RmmAlert`, enrollment and
    pairing events are never forwarded to Main.
- **Consumers.** Rust client `main_client::parse_main_event` dispatches on `payload.kind` only
  (Neovim bridge and REPL consume its view enum; Lua never sees raw events). Internal server
  consumers read `ev.kind` / `ev.payload` (schedule.rs:258, workflow.rs:2132, Telegram
  `dispatch.rs:2324 impl TurnEvent for MainEvent`, tests). Telegram approval cards come from the
  AdminAgent `events_tx` (`agent_approvals.rs`), never from `admin_events_tx`.
- **Fleet alert projection.** `admin/api/sse.rs:61 sanitize_fleet_alert` maps `FleetEvent` to the
  SSE `alert` data `{kind, title, body, tag, worker_id?, ts_ms?}` with scope/level filtering and
  `safe_id` sanitising. Only server-side today; no Rust client consumer.

## 2. Types (`crates/harness-wire`)

`src/main_events.rs`:

- `MainEventFrame { id: u64, ts_ms: u64, kind: String, payload: serde_json::Value }` — the exact
  wire frame of `main/event` (all fields `#[serde(default)]`). The server's `MainEvent` becomes
  `pub type MainEvent = harness_wire::main_events::MainEventFrame;` so ring storage, redaction on
  `Value` and every internal `ev.kind`/`ev.payload` reader keep compiling unchanged.
  `MainEventFrame::body(&self) -> MainEventBody` gives the typed view.
- `MainEventBody` — one variant per kind in §1 plus `Unknown { kind: String, payload: Value }`.
  - `fn kind(&self) -> &str`, `fn to_payload(&self) -> Value`,
    `fn from_parts(kind: &str, payload: Value) -> Self` (never fails: unknown kind **or** a known
    kind whose payload does not decode → `Unknown` with the raw payload, so a forwarder never
    loses data and a newer server never breaks an older client).
  - `to_payload` re-inserts the inner tag: `"kind": <kind>` for forwarded AdminAgent kinds,
    `"type": <fleet type>` for fleet-forwarded kinds, nothing for hub-native kinds.
  - Payload structs: plain `Deserialize` without `deny_unknown_fields`, `#[serde(default)]` for
    lenient decoding (matches today's `text_of`→`""` behaviour). Fields always emitted today are
    always serialised (`Option` → `null`); fields that are sometimes absent
    (`turn_done.stop_reason/error`, `blocked.reason`, `ask_human.handoff_id`) use
    `skip_serializing_if`. Opaque server-internal structures stay `Value`
    (`config_updated.status`, `queue_updated.items`, `handoff_done.state/outcome`,
    `approval_request.args`, `provision_card.request`).
  - `handoff_progress` keeps both shapes as an untagged enum (`Phase{id,phase,summary}` |
    `Step{id,event,title}`), see §7.
- Struct field order = the producer's `json!` literal order. Transport stays `Value`-based
  (`json!(frame)` / `to_value`), so byte output is unchanged whether or not `preserve_order` is on.

`src/fleet_alert.rs`: `FleetAlert { kind: String, title: String, body: String, tag: String,
worker_id: Option<String> (skip if none), ts_ms: Option<u64> (skip if none) }` + well-known kind
consts (`worker.offline`, `disk.high`, `task.failed`, `task.interrupted`, `token.expiring`,
`approval.requested`, `enrollment.pending`, `provision.requested`, `pairing.pending`). `kind`
stays a `String` (the server passes unknown RMM names through as `safe_id(event)`), which is the
`Unknown` fallback by construction.

`harness-wire` stays serde + serde_json only.

## 3. Audience rules (unchanged, now tested)

| Stream | Who | Content |
|---|---|---|
| `main/event` (ctl, `main` scope) | REPL, Neovim | every Main frame, `redact_value`d |
| Telegram turn streaming | Telegram Admin/Group chats | Main frames via `stream_turn` |
| Telegram approval cards | Admin chats with `approvals=true` only | AdminAgent `events_tx`; Notify chats never get buttons |
| `/api/agent/stream` | Admin HTTP | AdminAgent events; Viewer blocklist; Admin → `admin_events_tx` |
| `/api/events` `alert` | Admin HTTP | `FleetAlert`, scope + level filtered |
| `admin_events_tx` | Admin-level SSE only | `MainAgentHub` and Telegram never subscribe (`admin_events_receiver_count() == 0`) |

## 4. Replay behaviour

Unchanged: ring of 500, `since` = strict `id >`, backlog then live under one lock, ids monotonic
per hub lifetime, `ts_ms = now_secs * 1000`. Replay content equals what live subscribers saw
(same redacted frames).

## 5. Compatibility

- Old client ← new server: unknown kinds are ignored by the old client (dispatch on
  `payload.kind`, `_ => []`); new fields are ignored.
- New client ← old/new server: `from_parts` falls back to `Unknown`; unknown fields ignored;
  missing fields default. The client prefers the frame `kind` and falls back to `payload.kind`
  (bare payloads / history-shaped input).
- `FleetAlert` absent `worker_id`/`ts_ms` decode to `None`.

## 6. Test plan (order = execution order)

1. Freeze (before any refactor): server ring/replay/`since`/cap, redaction live+ring, forwarder
   passthrough of every AdminAgent kind sample, fleet-forward mapping (4 kinds forwarded,
   others not, exact payload), `admin_events_receiver_count() == 0` across hub life; client
   decoding of every kind sample; exact JSON of every `sanitize_fleet_alert` branch.
2. harness-wire fixtures: for every frozen sample `from_parts(k, p).to_payload() == p`,
   `kind()` round-trips, unknown kind/field/shape → `Unknown` or ignored, frame JSON round-trip.
3. Producers/consumers switch with the frozen tests unchanged (except the §7 fix, which updates
   its own test).

## 7. Inconsistencies

- **Fixed:** the Rust client dispatched on `payload.kind`, but fleet-forwarded payloads carry
  `type`, so `provision_card` never reached REPL/Neovim, and its decoder read top-level
  `profile`/`tags`/`status` that the payload does not have (they live in `request`). The client
  now uses the frame `kind` and the typed `ProvisionCard` payload (`profile`/`tags` from
  `request`, status `pending`). Other newly decodable kinds stay ignored by the client, as before.
- **Kept, typed as-is:** `handoff_progress` has two shapes; `ask_human` has an optional
  `handoff_id`; `provision.requested` alerts carry no `ts_ms`; approval `args` on the Main stream
  are not blocklisted (pre-existing, outside S10).
- **Removed:** the client's `provision` kind alias with a nested `card` object (no producer in the
  repo).

## 8. Not in S10

AdminAgent `/api/agent/stream` payload typing, `HistoryEntry` decoding in the client, typed
`FleetEvent` itself (server-internal), webhook payloads, Telegram rendering switched to
`MainEventBody` (it keeps reading `kind`/`payload`; can migrate later via `frame.body()`).

## 9. Progress (2026-12-16)

- Done: freeze tests (server ring/replay/redaction/forwarders/fleet mapping/isolation, client
  decoder, fleet alert JSON); harness-wire types + fixtures; all server producers
  (`mod.rs` hub-native + forwarders, `workflow.rs`) publish `MainEventBody`; exact-JSON tests for
  hub-native (`event_tests.rs::typed_hub_payloads_match_frozen_json`) and workflow payloads;
  `FleetAlert` projection (`sse.rs::project_fleet_alert`, `sanitize_fleet_alert` = its JSON).
- Verified: every AdminAgent producer's field set equals its typed struct, so the forwarder's
  decode/re-encode is lossless today. A field added later to a producer without the struct is
  dropped from `main/event`.
- Not done: client consumer switch + §7 fix (`crates/client/src/main_client.rs`
  `parse_main_event` still dispatches on `payload.kind`); spec in the S10 manager report.
