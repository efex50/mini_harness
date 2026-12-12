# Architecture Plan: Telegram Bot API Integration (`crates/server`)

> **Status: Historical Plan** — This architecture plan has been implemented (and extended with Markdown→HTML conversion, `AgentTextJoiner`, and immediate approval cards). See [`architecture.md`](../architecture.md) and [`crates/server/architecture.md`](../crates/server/architecture.md) for the current implementation.

> **Status:** 📋 **Planned** (2026-12-06). Tracked in [`TODO.md`](../TODO.md).
> **Reviewed with:** `agy/claude-opus-5-5` (architecture, transport, RBAC/identity, approval correlation, security pitfalls) — all codebase integration seams verified against `crates/server` and `crates/harness-core`.
> **Target:** Zero new heavy HTTP dependencies — built directly on `crates/server/src/fleet/httpc.rs` (`tokio` + `rustls` + `webpki-roots`), integrated with `AdminCore`, `AdminAgent`, `Toolset`, `ScopeRule`, and `AuditLog`.

---

## 1. Goal & Scope

Add a first-class, security-hardened **Telegram Bot API bridge** inside `crates/server/` that:
1. **Fans out fleet & RMM alerts** (`worker.offline`, `task.failed`, `disk.high`, `token.expiring`, `task.interrupted`) to configured notification chats/channels.
2. **Separates Telegram identities into two strict roles (`Admin` and `Notify`) — fail-closed by default:**
   - **Unauthorized users/chats (anyone else messaging the bot):** **Zero access to any tool, command, or agent.** Updates are silently dropped before dispatch/tool routing and logged as a rate-limited `tg.denied` audit entry.
   - **`Admin` chats:** Explicitly allowlisted admin DMs/groups (`chat.id` + `from.id` verified) with interactive commands, approvals, and request/response agent access.
   - **`Notify` chats:** Strictly outbound-only alert channels/groups (zero inbound commands, zero tool access, zero approval buttons).
   *(Scoped non-admin `Requester` roles are intentionally deferred out of v1.)*
3. **Supports interactive request/response flows for authorized `Admin` chats:**
   - Inbound requests: slash commands (`/status`, `/workers`, `/tasks`, `/exec`, `/run`, `/approvals`, `/ask`, `/cancel`) and DM / `@bot` / reply-to-bot prompts with reply-threading, throttled edit-in-place progress streaming, safe HTML chunking, and cancellation.
   - Outbound programmatic request/response (`TelegramHub::ask` & future `ask_human` MCP tool) so agents or server flows can send a question/prompt to an authorized `Admin` `chat_id` and await an answer with TTL.
4. **Resolves all three server approval queues via inline buttons** (`AdminAgent` `apr_*`, remote worker `ap-*`, unknown worker enrollment) with atomic anti-replay nonces and live Web UI synchronization.
5. **Never leaks secrets to Telegram:** The bridge never subscribes to `admin_events_tx`, forbids token creation/rotation from Telegram, and redacts bot tokens and `mh_…` secrets from all outbound text and logs.

---

## 2. Core Architectural Decisions

| # | Decision | Rationale |
|---|---|---|
| **D1** | **Transport: Long-polling (`getUpdates`) by default** across all profiles; optional **Webhook** mode in Phase 4 (`internet` profile). | Works behind NAT/firewalls with zero exposed inbound ports and no `AdminAuth` bypass on day 1. |
| **D2** | **Dedicated Telegram Agent Session Pool** (`max_sessions = 2`, 15 min idle TTL), isolated from the Web UI's `AdminAgent`. | Verified: `AdminAgent::new(admin, cfg)` (`crates/server/src/admin/agent.rs:157`) is fully self-contained per instance. Isolating Telegram sessions prevents blocking the Web UI and ensures Telegram sessions never hold secret-creating tools. Busy chats get an explicit `"busy"` reply with a cancel/retry option (no hidden unbounded queueing). |
| **D3** | **Formatting: `parse_mode=HTML`** (escape only `& < >`). Never use MarkdownV2. | MarkdownV2 escaping is brittle on code/paths/output; HTML escaping is trivial and predictable across chunk boundaries. |
| **D4** | **Strict Secret Isolation:** Telegram bridge **never** subscribes to `admin_events_tx`. | `AdminAgent::deliver_created_token_for_agent` auto-revokes tokens if `admin_events_tx.send()` has zero receivers. Holding a receiver in Telegram would falsely satisfy that check and risk leaking secrets. The bridge only ever receives redacted `events_tx` (enforced by a unit test asserting `admin_events_tx.receiver_count()` is unchanged). |
| **D5** | **Off by default in all profiles** (`dev`, `lan`, `internet`) until explicitly enabled + token provided. | Fail-closed default; avoids accidental outbound network traffic or polling conflicts. |
| **D6** | **Audit attribution via existing `AuditActor` struct** (`crates/server/src/fleet/audit.rs:50`). | Verified: `AuditActor` is a struct, not an enum — populate via `AuditActor::new("telegram").token(format!("tg:{user_id}"), user_name).peer_str(format!("tg:chat:{chat_id}")).admin_level(level.as_str())` with zero `audit.jsonl` schema breakage. |

---

## 3. Transport & Rate Limiting

| Concern | Design |
|---|---|
| **Poll call** | `getUpdates?offset=N&timeout=25&limit=20&allowed_updates=["message","callback_query"]` |
| **`httpc.rs` extension** | Add `httpc::request_with_timeout(url, addrs, method, headers, body, timeout, max_bytes)` keeping existing `TIMEOUT = 10s` and `MAX_RESPONSE_BYTES = 256 KiB` as defaults. Polls use `35s` / `1 MiB`; sends use `10s` / `256 KiB`. (`Url::parse` already supports `http://` for localhost mock server tests.) Error formatting must **never** include URL path or query strings (which contain `bot<TOKEN>`). |
| **Offset persistence** | Persisted to `<data>/telegram_state.json` via `store_util` (atomic write, `0600`) after dispatching each batch. An in-memory ring of the last 512 `update_id`s deduplicates replays after a crash; mutations are additionally guarded by one-shot nonces (§5.3). |
| **Singleton guard** | `flock` on `<data>/telegram.lock`. HTTP `409 Conflict` (another poller or active webhook) logs a redacted error and backs off exponentially up to `60s`. Never auto-calls `deleteWebhook`; only an explicit `--telegram-reset-webhook` flag does. |
| **429 / 5xx handling** | Parse `parameters.retry_after` and pause **that chat's** outbound queue (or global queue on global 429). Network/5xx errors back off `1 → 2 → 4 … → 60s` with jitter. |
| **Outbound limiter** | `ratelimit.rs`: global token bucket `25 msg/s`, `1 msg/s` per private chat, `18 msg/min` per group. Alert storms are coalesced (§6). |
| **Webhook (Phase 4)** | `POST /telegram/webhook/<random_path_id>` registered before `AdminAuth` in `admin/api.rs` (`check_host` still applies), verifying `X-Telegram-Bot-Api-Secret-Token` in constant time, returning `200 OK` immediately and pushing onto the shared dispatcher channel. |

---

## 4. Access Control & Identity Model

### 4.1 Configuration Schema

```toml
# serve.toml
[telegram]
enabled           = true
mode              = "poll"                       # poll | webhook
bot_token_file    = "/etc/mini_harness/tg_token" # 0600 enforced; or env MINI_HARNESS_TELEGRAM_BOT_TOKEN
max_sessions      = 2
approval_ttl_secs = 120

[[telegram.users]]                               # Authorized admins only (from.id)
id = 11111111
name = "efe"

[[telegram.chats]]                               # Places (chat.id + optional thread_id)
id = 11111111
role = "admin"                                   # Admin DM (chat.id == from.id required)
approvals = true

[[telegram.chats]]
id = -1001234567890
role = "admin"                                   # Admin ops group topic
users = [11111111]                               # REQUIRED for groups/supergroups
thread_id = 42
approvals = true

[[telegram.chats]]
id = -1009876543210
role = "notify"                                  # Outbound alert-only channel/group
events = ["worker.offline", "task.failed", "disk.high", "token.expiring", "task.interrupted"]
approvals = false
```

* **Token precedence:** `MINI_HARNESS_TELEGRAM_BOT_TOKEN` env > `--telegram-bot-token-file` CLI flag > `bot_token_file` in `serve.toml`. Startup refuses token files that are group- or world-readable. Token is **never** written to `settings.json`.
* **`settings.json` (`SettingsStore`):** Stores only non-secret config (`enabled`, `users`, `chats`, event filters) editable at runtime from the Web UI. `GET /api/telegram` returns `{"token_configured": true, "source": "env", "bot_username": "@..."}` and never returns the token.
* Standard precedence applies: CLI/env > `settings.json` > `serve.toml` > `ProfileDefaults`.

### 4.2 Core Identity Types (`telegram/config.rs`, `telegram/auth.rs`)

```rust
pub enum ChatRole { Admin, Notify }

pub struct TelegramChatRule {
    pub id: i64,
    pub thread_id: Option<i64>,
    pub role: ChatRole,
    pub users: Vec<i64>,            // Required non-empty for Admin group/supergroup chats
    pub events: Vec<String>,        // Empty = all events (for Notify/Admin chats)
    pub approvals: bool,            // Always forced false for Notify chats
}

pub struct TelegramUserRule {
    pub id: i64,
    pub name: String,
}

pub struct TgPrincipal {
    pub user_id: i64,
    pub user_name: String,
    pub chat_id: i64,
    pub thread_id: Option<i64>,
    pub level: AdminLevel,          // Always AdminLevel::Admin for authorized v1 principals
    pub toolset: Toolset,           // Telegram-safe Admin toolset (no secret-creating tools)
}
```

### 4.3 Update → Principal Resolution (Strict Fail-Closed)
**Default-deny guarantee:** Any unauthorized user messaging the bot (or tapping a button) has **zero access to any tool, command, or agent** — their update is dropped silently before dispatch and writes only a rate-limited `tg.denied` entry to `AuditLog`:
1. Reject if `from` is missing, `from.is_bot` is true, `from.id == bot_id`, `sender_chat` is set (anonymous group admin/channel), `forward_origin` or `via_bot` is set, or update is `edited_message` / `channel_post`.
2. Look up `TelegramChatRule` by `(chat.id, thread_id)`, falling back to `chat.id`. Reject if not found or if `role != ChatRole::Admin` (`Notify` chats are strictly outbound-only).
3. Look up `TelegramUserRule` by `from.id`. Reject immediately if not listed.
   - In a **group/supergroup**, `from.id` **must** also appear in `chat.users` (prevents unvetted members in an allowlisted group from tapping inline approval buttons or invoking commands/tools).
   - In a **private chat (DM)**, require `chat.id == from.id`.
4. Authorized `Admin` principals receive `AdminLevel::Admin` and the Telegram-safe `Toolset::Admin` (**excluding** `admin_tokens create/rotate` and any secret-returning tool). *(Granular `Viewer`/`Operator`/`Requester` tiers and `ScopeRule` group narrowing can be layered cleanly on top in a future release without changing the fail-closed gate.)*

### 4.4 Secret Hygiene & Step-Up Confirmation
* Telegram agent sessions **exclude** `admin_tokens create/rotate` and any secret-returning action regardless of `AdminLevel`. A `/token` command replies `"Use the Web UI."`
* **Step-up confirmation:** Mutating commands (`/exec`, `/run`, enrollment approval, task cancellation) post the full action summary with `[Confirm] [Abort]` buttons (`60s` TTL). Only the originating `from.id` can confirm.
* All outbound text passes through `harness_core::fleet::redact::redact_secrets` (`crates/harness-core/src/fleet/redact.rs:29`) plus a `mht_…` / `mh_…` pattern scrubber before transmission.

---

## 5. Requests, Responses & Correlation

### 5.1 Command Routing

| Input | Access | Target |
|---|---|---|
| `/status`, `/workers [group]` | `Admin` only | Direct `AdminCore` / `FleetState` query |
| `/tasks`, `/task <id>` | `Admin` only | `FleetState` |
| `/approvals` | `Admin` only | Lists pending approvals with inline buttons |
| `/run <worker> <task…>` | `Admin` + confirm | Same internal path as `fleet/run_task` |
| `/exec <worker> <cmd>` | `Admin` + confirm | Existing exec path (worker's own `ap-*` approval still applies) |
| `/ask <prompt>`, DM free-text, group `@bot` mention or reply-to-bot | `Admin` only | Dedicated Telegram agent session pool (D2, no secret tools) |
| `/cancel` | `Admin` only | Cancels active request in this chat (`AdminAgent::cancel()`) |
| Any message/button from non-admin or `Notify` chat | **Denied (no tools)** | Silently dropped + rate-limited `tg.denied` audit |

In groups, bot privacy mode stays **ON**; only `/cmd@botname`, `@botname` mentions, and replies to bot messages are processed.

### 5.2 Streaming, Chunking & Cancellation

```mermaid
sequenceDiagram
  participant U as User
  participant D as Dispatcher
  participant P as SessionPool
  participant T as TelegramClient
  U->>D: "/ask ... (msg_id=M)"
  D->>T: "sendMessage 'Working...' reply_to=M + [Cancel tg_x]"
  D->>P: "prompt(principal, text)"
  loop "events_tx (redacted)"
    P-->>D: "chunk / tool event"
    D->>T: "editMessageText (>=1.5s throttle) + sendChatAction(typing) / 4s"
  end
  P-->>D: "turn_done"
  D->>T: "edit placeholder = chunk 1; sendMessage chunks 2..N reply_to=M"
```

* **Splitting (`render.rs`):** Split raw text first (paragraph → line → hard break), then HTML-escape with a budget of **3,900 escaped chars/chunk** (safely under Telegram's 4,096-char limit). Close and reopen `<pre>` blocks cleanly across chunk boundaries. Above 5 chunks, upload a `.txt` attachment via `sendDocument` (multipart over `httpc`, Phase 3).
* **Cancellation:** Tapping `[Cancel]` or sending `/cancel` calls `AdminAgent::cancel()` (`crates/server/src/admin/agent.rs:409`) and edits the placeholder to `"Cancelled by @user"`.

### 5.3 Pending Interactions & Anti-Replay (`interact.rs`)

```rust
pub struct PendingInteraction {
    pub nonce: String,               // "tg_" + 12B base64url (19 chars)
    pub kind: InteractionKind,
    pub chat_id: i64,
    pub message_id: i64,
    pub allowed_users: Vec<i64>,
    pub min_level: AdminLevel,
    pub expires_at: Instant,
}

pub enum InteractionKind {
    AgentApproval(String),           // apr_<n>
    WorkerApproval(String),          // ap-<hex>
    Enrollment(String),              // worker_id
    Confirm(Box<dyn PendingAction>), // step-up confirm
    Cancel(String),                  // request_id
    Ask(oneshot::Sender<HumanAnswer>),
}
```

* **`callback_data`:** Always `"<nonce>:<choice_index>"` (≤ 24 bytes, well under Telegram's 64-byte limit; zero raw args embedded).
* **Resolution:** Under mutex, perform atomic `remove(nonce)` (second tap immediately gets `"Already handled"`). Verify `chat.id`, `message.message_id`, `from.id` authorization + `min_level`, and expiry. Invoke the target resolver (`agent.approve`, `FleetState::resolve_approval`, `AdminCore::approve_worker`/`reject_worker`), and **always** call `answerCallbackQuery` within 10s.
* **Web UI race handling:** If the backend returns `"already resolved / not found"`, edit the Telegram message to `"Resolved elsewhere"`. Conversely, when an approval resolves in the Web UI, the bridge subscribes to redacted resolution events, removes the stale nonce, and edits the Telegram message to `"✅ Approved by <user> (web)"`.
* **Expiry sweeper:** Runs every 10s, removes expired entries, edits messages to `"⌛ Expired"`, and strips inline keyboards.

### 5.4 Programmatic Request / Response API (`TelegramHub`)

```rust
impl TelegramHub {
    pub async fn notify(&self, target: Target, ev: &FleetEvent);
    pub async fn ask(
        &self,
        target: Target,
        question: &str,
        options: &[&str],
        ttl: Duration,
    ) -> Result<HumanAnswer, AskError>; // Timeout | Denied | Unavailable
}
```

* `Target` addresses either a specific `chat_id` (+ optional `thread_id`) or a role (e.g., all `Admin` chats with `approvals = true`).
* In Phase 3, `TelegramHub::ask` backs an `ask_human` MCP tool in `crates/server/src/admin/tools.rs`, returning the first authorized tap (`{ choice, user_id, at }`).

---

## 6. Alert Fan-Out

Introduce an internal broadcast `FleetEvent` alongside `WebhookStore::emit` (`crates/server/src/fleet/rmm.rs` and `FleetState::mark_interrupted_tasks`) so Webhooks and Telegram are decoupled consumers:
* Filter per chat by `events` and `scope_groups`.
* Coalesce repeated `(event, worker)` alerts within a 60s window (`worker.offline ×3: w1, w2, w3`).
* Attach inline approval buttons **only** to chats with `approvals = true` and `role != ChatRole::Notify`.

---

## 7. Module Layout (`crates/server/`)

| File | Responsibility |
|---|---|
| `src/telegram/mod.rs` *(new)* | `TelegramHub::spawn(cfg, core, fleet_events_rx)` lifecycle & graceful shutdown |
| `src/telegram/config.rs` *(new)* | `TelegramConfig`, `TelegramChatRule`, `TelegramUserRule`, `ChatRole`, TOML/settings merge, validation (group `users` required, `0600` token file check) |
| `src/telegram/client.rs` *(new)* | `BotToken` (redacted `Debug`/`Display`), `TelegramClient` (`getUpdates`, `sendMessage`, `editMessageText`, `answerCallbackQuery`, `sendChatAction`, `sendDocument`) |
| `src/telegram/types.rs` *(new)* | Minimal serde Bot API DTOs (ignoring unknown fields) |
| `src/telegram/poller.rs` & `state.rs` *(new)* | Long-poll loop, `update_id` persistence (`store_util`), `flock` singleton, 409/429 backoff |
| `src/telegram/auth.rs` *(new)* | Update → `TgPrincipal` resolution, `tg.denied` audit, per-user inbound rate limit (10 cmd/min) |
| `src/telegram/dispatch.rs` & `session.rs` *(new)* | Command router + isolated Telegram agent session pool |
| `src/telegram/interact.rs` *(new)* | `PendingInteraction` nonce store, approval/confirm/cancel/ask callbacks, 10s expiry sweeper |
| `src/telegram/render.rs`, `ratelimit.rs`, `notify.rs` *(new)* | HTML escaping + 3,900-char chunker, token-bucket limiter, `FleetEvent` coalescing fan-out |
| `src/fleet/httpc.rs` *(mod)* | `request_with_timeout(..., timeout, max_bytes)` + path-redacted error formatting |
| `src/fleet/webhooks.rs` & `rmm.rs` *(mod)* | Emit shared `FleetEvent` broadcast |
| `src/admin/agent.rs` & `tools.rs` *(mod)* | Toolset-scoped `AdminAgent` constructor (no secret-creating tools); `ask_human` tool (Phase 3) |
| `src/admin/api.rs` & `http.rs` *(mod)* | `GET/PUT /api/telegram`, `POST /api/telegram/test` (Admin only); webhook route in Phase 4 |
| `src/serve_cli.rs`, `serve_config.rs`, `server_settings.rs` *(mod)* | CLI flags, `[telegram]` TOML section, non-secret `SettingsStore` fields |

---

## 8. Security Pitfalls & Verification Checklist

* **Token redaction:** `BotToken` implements custom `Debug`/`Display` (`bot***`). URL paths are constructed inside `client.rs` and scrubbed on every error before `tracing` or `AuditLog`. Unit test injects a fake token, forces DNS/TLS/HTTP errors, and asserts the token never appears in captured logs.
* **No `admin_events_tx` subscription:** Unit test asserts `admin_events_tx.receiver_count()` is unchanged after `TelegramHub::spawn`.
* **Group spoofing / button hijacking:** Unit tests verify `from.id` not in `chat.users`, `sender_chat`, `is_bot`, `forward_origin`, and `via_bot` are all dropped and audited.
* **Anti-replay & 64-byte callback limit:** Unit tests verify nonce length < 64 bytes, atomic single-use take, `message_id` mismatch rejection, and expiry.
* **HTML & chunking:** Unit tests cover `& < >` escaping on untrusted worker names/command output, emoji/UTF-8 boundaries, `<pre>` split/reopen, and the 4,096-char ceiling.
* **Integration test:** Localhost mock Telegram HTTP server (using `httpc`'s `http://` support) scripting `getUpdates`, `409 Conflict`, `429 retry_after`, Web UI approval race, and crash-replay idempotency.

---

## 9. Phased Delivery Plan

1. **Phase 1 — Outbound Alerts:** `httpc::request_with_timeout` + path-redacted errors, `BotToken`, `client.rs`, `ratelimit.rs`, `render.rs`, `FleetEvent` broadcast, `notify` chats, `POST /api/telegram/test`, CLI/TOML/env config.
2. **Phase 2 — Inbound Long-Polling & Approvals:** Poller + `update_id` persistence + `flock`, `auth.rs` (chat+user RBAC), read-only commands (`/status`, `/workers`, `/tasks`, `/approvals`), `interact.rs` inline buttons for `apr_*`, `ap-*`, and enrollment, Web UI race sync, audit.
3. **Phase 3 — Request/Response & Agent Bridge:** Isolated Telegram session pool, `/ask` + DM/mention routing, throttled `editMessageText` streaming + `typing`, `/cancel`, chunking + `sendDocument`, step-up confirmation for `/run` and `/exec`, `TelegramHub::ask` & `ask_human` tool.
4. **Phase 4 — Web UI Management & Webhook Mode:** Admin Web UI panel for managing Telegram users/chats/events, optional `POST /telegram/webhook/<id>` with `X-Telegram-Bot-Api-Secret-Token`, `--telegram-reset-webhook`, metrics.
5. **Phase 5 — Hardening:** Fuzzing `types.rs` & `render.rs`, chaos tests (429/409/network flaps/crash replay), security review checklist, operator docs.
