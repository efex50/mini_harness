> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Remote `connect`: `--role` / `--account` ve sunucu hesap yönlendirmesi

- **Durum:** tamamlandı
- **Tarih:** 2026-12-12
- **Plan:** neon (designer/agy) — aşağıda aynen.
- **Kararlar:** v1 token-bazlı hesap etiketi kısıtı yok (yalnızca `remote_allow_account_pin`); dinamik hesap adı `harness/account` bildirimiyle iki aşamalı iletilir (C16 tembel slot korunur).

## Doğrulama Özeti (2026-12-12)

- Plan: neon (designer/agy); uygulama: coder rolü (WP1 harness-agent, WP2 server, WP3 client/CLI, WP5 e2e) + fast rolü (WP4 doküman).
- `cargo fmt --check`, `cargo check --workspace --all-targets`, `worker --no-default-features`, `worker-lite`: temiz. `cargo test --workspace`: tamamı geçti (server `remote::account_tests` + `tests/e2e_acp_and_remote.rs::e2e_remote_connect_with_role_and_pinned_account`).
- Güvenlik denetimi (designer rolü) 5 bulgu verdi, hepsi düzeltildi: uzak cooldown zehirleme (yalnız `session/prompt` hataları, protokol kodları yok sayılır, uzak cooldown ≤15 dk, agy in-band yalnız usage yoksa); `parent_account` ipucu pin kapalıyken düşer + audit + reserve hesaba yönlendirmez; raw başlatmada `<data>/accounts` maskesi; ajan kaynaklı `harness/account` düşürülür ve JSON-RPC hata gövdeleri redakte edilir; idle sonrası pinli hesap için tek tip hata.
- Kalan: canlı Tailscale smoke testi (`connect efeserver --role coder --account <ad>`), agy + bwrap + `mcp-proxy` canlı doğrulaması.

---

# Plan: Remote `connect` with Server-Side Roles & Isolated Account Routing

## A. Design Summary & Decisions

### 1. Role Resolution: **Server-Side** (Chosen)
- **Why server-side:** The ACP binary runs on the server (`efeserver`), where the operator's `HarnessSettings` role table (`subagent_roles`, `subagent_default_backend`), installed CLI binaries (`backend_command_installed`), and account-family health (`accounts::family_health` — cooling/disabled detection) actually live. Client machines over Tailscale may not have `claude`/`agy` installed or matching `settings.json`.
- **Flow:**
  1. Client (`mini_harness connect ... --role coder [--backend ...] [--model ...] [--reasoning ...] [--account ...]`) validates CLI flag syntax locally (`SubagentRole::parse` / `split_role_spec`) for fast typo feedback, **without** resolving role defaults locally, and sends raw `role`, optional `backend`, `model`, `reasoning`, `account` in `hello`.
  2. Server (`crates/server/src/remote.rs` `handle_legacy`) resolves the role via `roles::resolve_role_with(..., health)` using the server's `HarnessSettings`, installed binaries, and server `AccountStore`.
  3. Server returns the resolved `backend`, `model`, `reasoning`, `role`, `role_fallback`, `role_note` in `welcome`.
  4. Client's `AcpSession::connect_remote_target` (`crates/harness-agent/src/acp/mod.rs:880`) adopts the server-resolved `backend`, `model`, `reasoning`, and `role_fallback` before `open_or_resume_session` and `apply_requested_model` (`:1078`), so live catalog fallback (`role_catalog::select_role_model_from_catalog`) continues to work identically to local runs.

### 2. Account Routing, Lazy Acquisition, Leases & Failover
- **Reusable launch API:** Extract `plan_account_launch` / `plan_account_launch_with_store` from `account_launch` (`crates/harness-agent/src/acp/mod.rs:1891`) into `crates/harness-agent/src/accounts/`. Both local (`AcpSession::connect_local*` / `connect_pooled`) and remote (`crates/server/src/remote.rs` `acquire_agent`) share the exact same `AccountStrategy` (`CacheRobin` default), quota cache refresh (`refresh_quota_cache`), `select_with_hint`, and `launch_plan`.
- **Affinity key for remote `cache_robin`:** Pass the server's `neutral_dir` (`/tmp/mini_harness_remote/[fleet_<h>/]ws_<hash(client_cwd)>`) as `AffinityHint.cwd` along with resolved `model` and optional `parent_account`. Because `neutral_dir` exists on the server and is deterministic per `(worker_scope, client_cwd)`, `affinity_key` (`crates/harness-agent/src/accounts/router.rs:258`) gives sticky prompt-cache affinity per client workspace + model without touching client paths on the server.
- **Preserving C16 lazy ACP slots:** `hello` does **not** acquire an ACP slot or `AccountLease` (preserving `crates/server/src/remote/idle_release_tests.rs:168`).
  - At `hello`, if `account` is pinned, the server validates it immediately (fail-fast `welcome { ok: false }`).
  - On first JSON-RPC request (`initialize`), `acquire_agent` (`crates/server/src/remote.rs:628`) acquires the ACP slot, calls `plan_account_launch*`, spawns `Command::new(&plan.program).args(&plan.args)` with `env_remove` + `env_set` (mirroring `crates/harness-agent/src/acp/process.rs:193-208`), and stores `_account_lease: Option<AccountLease>` + `account_name: Option<String>` inside `AgentProc` (`:564`) alongside `_slot: Option<OwnedSemaphorePermit>`.
  - Dropping `AgentProc` on `idle_release` (`:1005`), disconnect (`:1014-1016`), kill, or failed restore automatically releases both the ACP slot and the `AccountLease` (`IN_FLIGHT` and `AFFINITY_LIVE`).
  - On wake-up after `idle_release`, `acquire_agent` re-runs `plan_account_launch*`: `cache_robin` stays sticky on the same healthy account, or automatically fails over to another healthy account if the previous one cooled down (and `restore_sessions` falls back from `session/load` to `session/new` + history replay).
- **Server-side failure & usage accounting (critical guard):**
  - Currently `AcpSession::send_prompt` (`crates/harness-agent/src/acp/mod.rs:1565, 1589-1616`) writes `accounts::record_turn` / `accounts::note_failure` to `AccountStore::open_default()` whenever `self.account.is_some()`. For remote sessions (`self.remote_workspace.is_some()`), that MUST be skipped on the client so it never mutates the client machine's store, while keeping client-side `InBandQuotaError` detection (exit code 75).
  - Instead, the **server** records failures & usage against the server's `AccountStore`:
    1. Spawn / restore failure in `acquire_agent` → `accounts::note_failure(&store, account, &err_str)`.
    2. JSON-RPC error response or `agy` in-band quota warning on `session/prompt` observed in `Bridge::agent_line` (via `ConnState::map_inbound` in `crates/server/src/remote_slot.rs:173`) → `accounts::note_failure` and `accounts::record_turn`.

### 3. Default-On vs Opt-In (`serve.toml`)
- **Decision: Default-on (`remote_use_accounts = true`), with opt-out in `serve.toml` / CLI (`--remote-use-accounts=false`).**
- **Justification:**
  1. `accounts::select_with_hint` (`crates/harness-agent/src/accounts/router.rs:568`) already returns `Selection { account: None, lease: None }` when no accounts are registered for a backend family, falling back cleanly to raw host launch — zero breakage for servers without accounts.
  2. When accounts *are* configured on the server, defaulting to raw host launch would silently bypass credential isolation and quota routing.
  3. Under `cfg!(test)`, `open_default` is disabled (matching `acp/mod.rs:1899`) unless a temp `AccountStore` is explicitly injected, so existing unit/e2e tests remain hermetic.

### 4. Security Constraints Enforcement
| Constraint | Enforcement Point |
|---|---|
| **1. No cred/home leak; `launch_plan` enforced** | Agent runs on server via `plan.program`/`plan.args` with `plan.env_remove` (`ANTHROPIC_*`, `CLAUDE_CODE_OAUTH_TOKEN`, `GEMINI_API_KEY`, `GOOGLE_*`) and `plan.env_set`; `bwrap` masks `<data>/accounts` with `--tmpfs` and fails closed for `agy` if `bwrap` is missing (`accounts/isolation.rs:131-135`). `bwrap_base()` (`isolation.rs:172`) omits `--unshare-net`, so `mcp-proxy --connect 127.0.0.1:<port>` inside `bwrap` reaches the server's loopback bridge while tools execute on the client. |
| **2. Human-only mutations; pinning auth & audit** | `hello` only selects/pins; no mutation RPC exists. `Role::Client` tokens have no `TokenScope` today (`fleet/tokens/store.rs:347`). Minimal rule: any authenticated `Role::Client` token (or fleet ticket) may use automatic routing; `--account <name>` pinning requires `remote_allow_account_pin = true` (default `true`, operator-disableable in `serve.toml`), valid name (`validate_name`), account exists, `enabled == true`, and matching `AccountBackend` family. Error messages never enumerate other account names or filesystem paths. Audit log records `remote.account.select` (`ok`, account name/backend/role/pinned/strategy only) and `remote.account.pin` (`denied` on rejected pin). |
| **3. Lease lifetime** | `AccountLease` is owned by `AgentProc` alongside `OwnedSemaphorePermit`; released deterministically on `release_if_idle`, `shutdown`, process death, or aborted `Acquiring` task. |
| **4. Error redaction** | Route all client-facing error strings in `crates/server/src/remote.rs` (`welcome { ok: false, error }` and `Bridge::reply_error` at `:973`, currently unredacted) through `harness_core::fleet::redact::redact_secrets` and strip server account home paths. |
| **5. Backward compatibility** | All new `HelloMessage` fields use `#[serde(default)]`; old clients omit them and get server `default_backend` routed via server accounts (or raw launch if none exist). Old clients also ignore unknown fields in `welcome` and unknown notifications (`callbacks.rs:374`). |

### 5. Stretch Goal: `subagent` MCP Tool in `connect` Mode
- **What already works:** `Toolset::Cli` and `Toolset::Interactive` (`crates/harness-core/src/tools/toolset.rs:142-154`) include `subagent`; `remote.rs:467-489` forwards it via `mcp-proxy`; `AcpSession::connect_remote_target` (`acp/mod.rs:985`) sets `CallbackHandler.remote_target = Some(target.clone())`; `subagent/exec.rs:313-336` already spawns remote children via `AcpSession::connect_remote_target`.
- **Feasible now (include in WP1):** In `crates/harness-agent/src/tools/subagent/prepare.rs:139-155, 235` + `exec.rs:313-328`, when `remote.is_some()`, stop resolving `role` against the *client's* `settings.json`; instead forward `role` (and `parent_account` from `CallbackHandler`) on `RemoteSubagentTarget` so the server resolves the child's role and routes it with `cache_robin` affinity.
- **Defer (and why):**
  1. Remote `role="research"` (`prepare.rs:237-240`): web/browser opt-in tools are intentionally not bridged through `remote.rs:453-456` `extra_tools`.
  2. Server-side pooled subagent process sharing (`connect_pooled`) across separate TCP `connect` clients: `remote.rs` spawns one `AgentProc` per TCP connection.
  3. Dedicated child-slot reservation against `max_acp` self-deadlock: a parent holding 1 ACP slot spawning synchronous children contends on the same `max_acp` semaphore (`SLOT_WAIT = 30s`). Document `--max-acp >= 8` as the operational requirement until slot reservation is designed.

---

## B. Protocol Changes

### 1. `HelloMessage` (`crates/server/src/remote.rs:48`)
All new fields are optional with `#[serde(default)]` (backward-compatible):
```rust
#[derive(Debug, Deserialize)]
struct HelloMessage {
    #[serde(rename = "type")]
    msg_type: String,
    token: Option<String>,
    backend: Option<BackendPreset>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    fleet_task: Option<String>,
    #[serde(default)]
    ticket: Option<String>,
    #[serde(default)]
    tools: Option<Vec<String>>,
    #[serde(default)]
    extra_tools: Vec<String>,
    // --- NEW ---
    /// Optional role spec (`coder`, `fast`, `designer`, `research`, or `role/backend`).
    #[serde(default)]
    role: Option<String>,
    /// Optional explicit model override (used for role resolution & cache_robin affinity).
    #[serde(default)]
    model: Option<String>,
    /// Optional explicit reasoning/effort override.
    #[serde(default)]
    reasoning: Option<String>,
    /// Optional pinned server account name (select-only, never mutates accounts).
    #[serde(default)]
    account: Option<String>,
    /// Optional non-binding parent account hint for remote subagent `cache_robin` affinity.
    #[serde(default)]
    parent_account: Option<String>,
}
```
*Note:* When `role` is present, `backend` (if also sent) acts as an explicit backend pin passed to `roles::resolve_role_with`; when `role` is absent, `backend.unwrap_or(cfg.default_backend)` preserves existing behavior.

### 2. `welcome` Reply (`crates/server/src/remote.rs:385`)
Success reply (optional fields omitted when `None` to keep payloads minimal):
```json
{
  "type": "welcome",
  "ok": true,
  "backend": "claude",
  "model": "claude-sonnet-4-6",
  "reasoning": "medium",
  "role": "coder",
  "role_fallback": "coder",
  "role_note": null,
  "account": "efe-claude-1"
}
```
- `backend`: canonical `BackendPreset` wire string (always present on `ok: true`).
- `model`, `reasoning`, `role`, `role_fallback`, `role_note`: present when resolved from `role` (or echoed from request).
- `account`: populated on `welcome` when pinned (`hello.account.is_some()` and validated). When dynamically routed (`cache_robin`), `welcome.account` is omitted/null because C16 defers slot+lease acquisition until the first JSON-RPC request.

### 3. Server → Client `harness/account` Notification (on `Bridge::activate`)
When `acquire_agent` activates an `AgentProc` with `Some(account_name)` that differs from the last notified account on this connection (first `initialize`, or after `idle_release` failover to a different account), the server emits one JSON-RPC notification **before** forwarding the buffered request/reply:
```json
{
  "jsonrpc": "2.0",
  "method": "harness/account",
  "params": { "account": "efe-gemini", "backend": "agy" }
}
```
- Because `AcpSession::connect_remote_target` immediately sends `initialize` after `welcome`, `CallbackHandler::handle_notification` receives `harness/account` before `connect_remote_target` returns, so `session.account()` is populated for both REPL banners and one-shot runs, and updates live if post-`idle_release` failover moves the session to another account.
- Old clients drop non-`session/update` notifications (`callbacks.rs:374`). Custom/account-less servers (e.g. `idle_release_tests.rs`) never emit it.

---

## C. Work Packages & Execution Order

```text
WP1 (harness-agent, coder)
 ├──► WP2 (server + tests/ ServerConfig literals, coder + fast)
 │       └──────────────────┐
 └──► WP3 (client + main, coder) ──► WP5 (tests, coder)
                                 └──► WP4 (docs, fast)
```
**Parallelism:** After WP1 completes, **WP2** (`crates/server/` + `tests/` literal updates) and **WP3** (`crates/client/` + `src/main.rs`) touch **strictly disjoint files** and run in parallel. After WP2+WP3 land, **WP4** (docs) and **WP5** (new unit/e2e tests) touch **strictly disjoint files** and run in parallel.

### WP1 — `harness-agent`: Account Launch API, Remote Handshake & Remote Subagent Forwarding
- **Owner:** `coder` (Sonnet)
- **Depends on:** None
- **Exact files:**
  - `crates/harness-agent/src/accounts/router.rs`
  - `crates/harness-agent/src/accounts/mod.rs`
  - `crates/harness-agent/src/acp/mod.rs`
  - `crates/harness-agent/src/acp/callbacks.rs`
  - `crates/harness-agent/src/tools/subagent/args.rs`
  - `crates/harness-agent/src/tools/subagent/prepare.rs`
  - `crates/harness-agent/src/tools/subagent/exec.rs`
- **Signatures & changes:**
  - In `accounts/router.rs` (re-exported via `accounts/mod.rs`):
    ```rust
    pub struct PlannedAccountLaunch {
        pub plan: LaunchPlan,
        pub lease: Option<AccountLease>,
        pub account: Option<String>,
        pub strategy: AccountStrategy,
        pub rebound_from: Option<String>,
    }

    /// Validates a pinned account without acquiring a lease (for early remote handshake checks).
    /// Returns a generic, path-free error message safe to return to remote clients.
    pub fn validate_pinned_account(
        store: &AccountStore,
        backend: BackendPreset,
        pinned: &str,
    ) -> anyhow::Result<Account>;

    /// High-level account selection + quota refresh + launch_plan using default host store/settings
    /// (respects `cfg!(test)` host-store guard).
    pub async fn plan_account_launch(
        backend: BackendPreset,
        model: Option<&str>,
        pinned: Option<&str>,
        resume_session: Option<&str>,
        cwd: Option<&std::path::Path>,
        parent_account: Option<&str>,
        program: String,
        args: Vec<String>,
    ) -> anyhow::Result<PlannedAccountLaunch>;

    /// Store/strategy-injected variant for server & deterministic unit/e2e tests.
    #[allow(clippy::too_many_arguments)]
    pub async fn plan_account_launch_with_store(
        store: &AccountStore,
        strategy: AccountStrategy,
        backend: BackendPreset,
        model: Option<&str>,
        pinned: Option<&str>,
        resume_session: Option<&str>,
        cwd: Option<&std::path::Path>,
        parent_account: Option<&str>,
        program: String,
        args: Vec<String>,
    ) -> anyhow::Result<PlannedAccountLaunch>;
    ```
  - In `acp/mod.rs`:
    - Refactor `account_launch` (`:1891`) to call `accounts::plan_account_launch(...)` (preserving exact local behavior + `rebound_from` status event).
    - Remove `:889-891` (`if config.account.is_some() { return Err(...); }`).
    - In `connect_remote_target` (`:915-955`): include `role` (from `target.role`), `model` (from `config.model`), `reasoning` (from `config.reasoning`), `account` (from `config.account`), `parent_account` (from `target.parent_account`) in `hello` when `Some`. Parse `welcome` fields (`backend`, `model`, `reasoning`, `role_fallback`, `role_note`, `account`). Emit `HarnessEvent::Status(note)` if `role_note` is present. Use server-resolved `backend`, `model`, `reasoning`, `role_fallback` for `session_meta_for`, `merge_backend_models`, `apply_requested_model`, and `apply_requested_reasoning`.
    - Store `account: Arc<std::sync::Mutex<Option<String>>>` (shared with `CallbackHandler`) or return `Option<String>` from `session.account()` reading the shared mutex so `harness/account` updates `session.account()` live.
    - Guard local `AccountStore` writes in `send_prompt` (`:1565, :1589-1616`) with `self.remote_workspace.is_none()`.
  - In `acp/callbacks.rs`:
    - Add `remote_account: Option<Arc<std::sync::Mutex<Option<String>>>>` to `CallbackHandler`; handle `notif.method == "harness/account"` in `handle_notification` (`:373`), updating `remote_account`, propagating `parent_account` onto child `RemoteSubagentTarget`, and emitting `HarnessEvent::Status` when account changes after initial connect.
  - In `tools/subagent/{args.rs, prepare.rs, exec.rs}`:
    - Add `pub role: Option<String>` and `pub parent_account: Option<String>` to `RemoteSubagentTarget` (`args.rs:16`, already `#[derive(Default)]`).
    - In `prepare.rs:235` / `exec.rs:313-328`: when `remote.is_some()`, forward raw `args.role`, explicit-only `backend_override`, raw `args.model`/`args.reasoning`, and `prepared.parent_account` to `connect_remote_target`; keep `role="research"` rejected remotely.

### WP2 — `server`: Role Resolution, Account Launch/Lease, Audit, Redaction & `serve.toml`
- **Owner:** `coder` (Sonnet); mechanical `ServerConfig` literal updates in `tests/*.rs` may be done by `fast` (Haiku) immediately after `ServerConfig` edits so `cargo check --workspace --all-targets` stays green.
- **Depends on:** WP1
- **Exact files:**
  - `crates/server/src/remote.rs`
  - `crates/server/src/remote_slot.rs`
  - `crates/server/src/serve_config.rs`
  - `crates/server/src/serve_cli.rs`
  - `crates/server/src/listener_tests.rs` (`ServerConfig` literal `:72`)
  - `crates/server/src/admin/bulk.rs` (`ServerConfig` literal `:1265`)
  - `crates/server/src/remote/idle_release_tests.rs` (`ServerConfig` literal `:63`)
  - `tests/{admin_http_e2e.rs, e2e_acp_and_remote.rs, e2e_fleet_files.rs, e2e_tunnels.rs, rmm_http_e2e.rs, token_auth_e2e.rs}` (struct literal updates only; no new tests here)
- **Signatures & changes:**
  - `crates/server/src/remote.rs`:
    - Add to `ServerConfig` (`:28`):
      ```rust
      pub remote_use_accounts: bool,        // default true
      pub remote_allow_account_pin: bool,   // default true
      ```
    - Add test-injectable entry point:
      ```rust
      pub async fn serve_with_listener_and_accounts(
          listener: TcpListener,
          cfg: ServerConfig,
          state: Arc<FleetState>,
          account_store: Option<harness_agent::accounts::AccountStore>,
          harness_settings: Option<harness_agent::settings::HarnessSettings>,
      ) -> Result<()>;
      ```
      (`serve_with_listener` delegates with `(None, None)`).
    - Extend `HelloMessage` (`:48`) per Section B.
    - In `handle_legacy` (`:257`):
      - Resolve role via `harness_agent::tools::roles::resolve_role_with` using server `HarnessSettings` and a health probe bound to the injected/default `AccountStore`.
      - When `cfg.remote_use_accounts && cfg.custom_cmd.is_none()` and `hello.account` is `Some(pin)`: check `cfg.remote_allow_account_pin` (audit `remote.account.pin` denied if false) and `accounts::validate_pinned_account` (audit denied + fail handshake with redacted, path-free error).
      - Register `ConnKind::Client { backend: resolved_backend.to_string(), cwd: hello.cwd.clone() }` with the **resolved** backend.
      - Send enriched `welcome` JSON (`backend`, `model`, `reasoning`, `role`, `role_fallback`, `role_note`, `account`).
    - Update `AgentLaunch` (`:556`) to hold `backend: BackendPreset`, `model: Option<String>`, `pinned_account: Option<String>`, `parent_account: Option<String>`, `role: Option<String>`, `use_accounts: bool`, `account_store: Option<AccountStore>`, `conn_id: u64`, `actor: AuditActor`, `audit_fleet: Arc<FleetState>`.
    - Update `AgentProc` (`:564`) to hold `_account_lease: Option<AccountLease>` and `account_name: Option<String>`.
    - In `acquire_agent` (`:628`):
      - When `launch.use_accounts && launch.custom_cmd.is_none()`: call `plan_account_launch*` (with `cwd = Some(&launch.neutral_dir)`, `model = launch.model.as_deref()`, `pinned = launch.pinned_account.as_deref()`, `parent_account = launch.parent_account.as_deref()`).
      - Spawn `Command::new(&plan.program).args(&plan.args)` applying `plan.env_remove` then `plan.env_set` (same order as `AcpProcess::spawn`).
      - Audit `remote.account.select` (`ok`) with account name only.
      - On spawn or `restore_sessions` failure: call `accounts::note_failure` on server store and return redacted error.
    - In `Bridge::activate` (`:923`): emit `harness/account` notification if `agent.account_name` is `Some` and differs from `self.last_notified_account`.
    - In `Bridge::agent_line` (`:900`): inspect `InboundTurnEvent` from `ConnState::map_inbound` → on RPC error or `agy` in-band quota warning, call `accounts::note_failure`; on completed `session/prompt`, call `accounts::record_turn`.
    - Wrap all error strings sent in `welcome` and `Bridge::reply_error` (`:973`) with `harness_core::fleet::redact::redact_secrets`.
  - `crates/server/src/remote_slot.rs`:
    - Add `current_turn_text: String` to `SessionState` (`:14`), cleared on outbound `session/prompt` (`:150`), appended on inbound `agent_message_chunk` (`:185`).
    - Return `(bool, Option<InboundTurnEvent>)` from `map_inbound` (or expose `take_inbound_event(&mut self)`) carrying `{ method, error_text, assistant_text, turn_usage }`.
  - `crates/server/src/serve_config.rs` & `serve_cli.rs`:
    - Add `remote_use_accounts: Option<bool>` and `remote_allow_account_pin: Option<bool>` to `ServeConfig` (`serve_config.rs:63`), TOML parser, `ServeArgs` (`serve_cli.rs:69`), and `ServerConfig` construction (`serve_cli.rs:530`).

### WP3 — `client` + `src/main.rs`: CLI `--role`/`--account` & Display of Resolved Info
- **Owner:** `coder` (Sonnet)
- **Depends on:** WP1 (**parallel with WP2**)
- **Exact files:**
  - `crates/client/src/session.rs`
  - `crates/client/src/repl.rs`
  - `crates/client/src/repl/display.rs`
  - `crates/client/src/main.rs`
  - `crates/client/src/nvim_bridge/actor.rs`
  - `crates/client/src/nvim_bridge/slash.rs`
  - `crates/client/src/nvim_bridge/tab_session.rs`
  - `src/main.rs`
- **Signatures & changes:**
  - `crates/client/src/session.rs`:
    - Add `pub remote_role: Option<String>` to `SessionSwitcher` (`:23`).
    - In `connect_initial` (`:34`): build `RemoteSubagentTarget { server_addr, token, tls, role: self.remote_role.clone(), ..Default::default() }` and call `AcpSession::connect_remote_target`.
    - In `connect_with_config` (`:58`): preserve explicit backend switching in REPL (clears `role` when user explicitly runs `/backend <x>`).
  - `crates/client/src/repl.rs` & `crates/client/src/repl/display.rs`:
    - Update `backend_label` after `connect_initial` from `"remote-default"` to `session.backend().to_string()` (so prompt & banner show the actual resolved backend, e.g. `claude@efeserver:7878`).
    - In `print_connected_summary` (`display.rs:169`) and `print_banner` (`display.rs:198`): display `account: <name>` when `session.account()` is `Some(name)`.
  - `src/main.rs`:
    - Add `--role <ROLE>` and `--account <NAME>` to `Commands::Connect` (`:396-486`).
    - In `Commands::Connect` handler (`:1085-1183`): validate `--role` format (accepting `fast|coder|designer|research`, `middle-manager`, and `role/backend` forms) and `--account` non-empty; set `config.account = account`, `switcher.remote_role = role`; if `backend` is omitted and `role` is given, set `backend_label` to e.g. `format!("role:{role}")` while connecting, then display resolved `session.backend()` / `session.account()` (and emit a concise stderr status line in one-shot `OutputFilter::Raw` mode: `[remote] backend=<b...> model=<m...> account=<a...>`).
    - Update local `SessionSwitcher` literal at `src/main.rs:1360` (`remote_role: None`).
  - `crates/client/src/main.rs`: add `--role` and `--account` to standalone `client` binary (`:234`).
  - `crates/client/src/nvim_bridge/{actor.rs,slash.rs,tab_session.rs}`: add `remote_role: None` to `SessionSwitcher` literals.

### WP4 — Docs & Agent Help
- **Owner:** `fast` (Haiku)
- **Depends on:** WP2, WP3 (**parallel with WP5**)
- **Exact files:**
  - `src/agent_help.rs`
  - `crates/harness-agent/architecture.md`
  - `crates/server/architecture.md`
  - `crates/client/architecture.md`
  - `todo/biten/remote-connect-role-ve-hesap-yonlendirme.md`
- **Changes:** Document `mini_harness connect --role ... --account ...`, `serve.toml` (`remote_use_accounts`, `remote_allow_account_pin`), `plan_account_launch*`, `hello`/`welcome`/`harness/account` protocol additions, and the human-only account invariant.

### WP5 — Unit & End-to-End Test Suite
- **Owner:** `coder` (Sonnet)
- **Depends on:** WP1, WP2, WP3 (**parallel with WP4**)
- **Exact files:**
  - `crates/harness-agent/src/accounts/tests.rs`
  - `crates/server/src/remote/account_tests.rs` (new; wired with `#[cfg(test)] mod account_tests;` in `crates/server/src/remote.rs` — or wait: coordinate that 2-line `mod` wire-up in WP2 or after WP2 so WP4/WP5 stay disjoint)
  - `tests/e2e_acp_and_remote.rs`

---

## D. Test Plan

Remember: `cfg!(test)` disables host `AccountStore::open_default()` (`acp/mod.rs:1899`) and `CacheRobinTuning::effective()` uses defaults (`accounts/router.rs:208`). All tests MUST inject a temporary `AccountStore::open(tempdir)` (or `TEST_ACCOUNTS_DIR` task-local in `harness-agent` unit tests).

### 1. Unit Tests (`crates/harness-agent/src/accounts/tests.rs`)
- `plan_account_launch_with_store` selects via `CacheRobin`, returns `AccountLease` (increments `IN_FLIGHT` and `AFFINITY_LIVE`), drops counts when lease drops.
- `plan_account_launch_with_store` returns `LaunchPlan` with `env_remove` (`ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN` for Claude; `GEMINI_API_KEY`, `GOOGLE_*` for Agy) and `CLAUDE_CONFIG_DIR` / `MH_ACCOUNT`.
- `plan_account_launch_with_store` with empty family falls back to raw plan (`account: None, lease: None`).
- `validate_pinned_account` rejects unknown, disabled, wrong-family, and invalid-name accounts without leaking filesystem paths or listing other accounts.

### 2. Server Integration Tests (`crates/server/src/remote/account_tests.rs`, modeled on `idle_release_tests.rs`)
Using `serve_with_listener_and_accounts` + mock Python ACP agent + injected temp `AccountStore` (Claude accounts to avoid requiring `bwrap` in minimal CI, plus a `bwrap`-conditional Agy test):
1. **Role resolution on server:** Client sends `hello { role: "coder" }` without `backend`/`model` → `welcome` returns server-resolved `backend`, `model`, `reasoning`, `role_fallback`, and agent runs under a routed account.
2. **Account pinning & env scrubbing:** Host sets `ANTHROPIC_API_KEY=sk-ant-leaked-secret`; client sends `hello { backend: "claude", account: "acc-b" }` → mock agent reports `CLAUDE_CONFIG_DIR == <store>/acc-b`, `MH_ACCOUNT == "acc-b"`, and `ANTHROPIC_API_KEY` absent; `welcome.account == "acc-b"`.
3. **Pinning policy & error hygiene:**
   - Disabled / unknown / wrong-family account rejected at `hello` with `ok: false`, error contains no `/tmp/.../accounts` path and no token/secret.
   - `remote_allow_account_pin = false` rejects `hello { account: "acc-a" }` and writes `remote.account.pin` denied audit entry.
4. **Audit trail:** Verify `fleet.audit.recent(...)` contains `remote.account.select` with account name only (no home path or secrets).
5. **Lease release on `idle_release` & disconnect:**
   - Open session → `affinity_live_count` / in-flight count == 1.
   - Wait for `idle_release` (200 ms) → lease drops to 0.
   - Wake up with second prompt → re-acquires lease; if first account is put on cooldown while idle, wake-up fails over to second account, emits new `harness/account` notification, and replays history.
   - Drop client TCP connection while active → lease drops to 0.
6. **Quota failure noting & failover:** Mock agent returns an `agy`/429 error or in-band `⚠ Individual quota reached ... Resets in 1h.` → server records cooldown in injected `AccountStore`; next client connection routes to the healthy second account.
7. **Backward compatibility:** Old `hello { "type": "hello", "token": null }` (no `role`/`account`/`model`) succeeds and routes through accounts when `remote_use_accounts = true`, or launches raw when `remote_use_accounts = false` or store is empty.
8. **Error redaction:** Inject a failing launch whose error message embeds `mht_tk_1234_<64hex>` / `sk-ant-...` → verify client receives redacted text.

### 3. Workspace E2E Tests (`tests/e2e_acp_and_remote.rs`)
Existing file already hosts full `AcpSession::connect_remote` ↔ `mini_harness serve` round-trips with `MOCK_ACP_SCRIPT` (`:13-574`). Add:
- `e2e_remote_connect_with_role_and_pinned_account`: starts `serve_with_listener_and_accounts` with temp `AccountStore` (2 accounts) + `AcpSession::connect_remote_target` with `role` and pinned `account`; verifies `session.backend()`, `session.account()`, client-side `ls`/`read`/`edit`/`shell` execution, and that client-side `send_prompt` does NOT touch client's local account store.
- `e2e_remote_subagent_forwards_role_and_routes_on_server`: parent connected remotely invokes `subagent(role="fast", ...)` → child connects back to server with `role="fast"` and server-side account routing.

### Verification Gates (per `AGENTS.md` §5)
```bash
cargo fmt --check
cargo check --workspace --all-targets
cargo check -p worker --no-default-features
cargo check -p worker-lite
cargo test -p harness-agent -p server -p client --quiet
cargo test --test e2e_acp_and_remote --quiet
```

---

## E. Risks & Open Questions

1. **In-band quota retry within a single `connect -p` run (`bug/006`):** This plan records server-side cooldown on in-band quota warnings so subsequent connects and post-`idle_release` wake-ups automatically fail over, while the failing `-p` run exits with code 75 (matching current local behavior). Mid-turn transparent retry on a fresh account belongs with `bug/006` item #1 once local `run_oneshot` retry is designed.
2. **Agy + `bwrap` + `mcp-proxy` live check on `efeserver`:** `bwrap_base()` (`accounts/isolation.rs:172`) binds `/` and keeps host networking (no `--unshare-net`), so `mcp-proxy --connect 127.0.0.1:<port>` should work inside `bwrap`; however, `bwrap --unshare-pid` + `agy acp` spawning `mcp-proxy` should be smoke-tested live on `efeserver` (especially checking `~/.local/bin/mini_harness` visibility and that `mcp-proxy` is reaped cleanly on `idle_release`).
3. **Claude adapter (`CLAUDE_ACP_CMD` / `npx`) inside `bwrap`:** As noted in `AGENTS.md` §4, if `CLAUDE_ACP_CMD` is unset and multiple remote clients hit `npx` simultaneously, `ETXTBSY` can occur. Ensure `mini-harness-serve.service` exports `CLAUDE_ACP_CMD` for reliable concurrent Claude connects.
4. **`subagent` + `max_acp` slot deadlock:** If a remote `connect` session uses `subagent` synchronously while `max_acp` is saturated, child acquisition waits `SLOT_WAIT` (30s) and fails with `busy`. Keep `max_acp >= 8` on `efeserver` until dedicated child-slot accounting is added.
5. **Open question — per-token account tag restrictions:** Should `Role::Client` tokens stay unrestricted for pinning (governed only by global `remote_allow_account_pin` + account `enabled`), or do you anticipate multi-user `connect` tokens needing per-token `allowed_account_tags`? Currently `Role::Client` has no `TokenScope` (`fleet/tokens/store.rs:347`); deferring per-token tag scoping keeps v1 minimal and clean.
6. **Open question — `welcome.account` for unpinned (`cache_robin`) connects:** Under C16 lazy slot acquisition, `welcome.account` is only guaranteed when pinned, while `harness/account` delivers the dynamically routed account during `initialize` (before `connect_remote_target` returns). Confirm this two-stage delivery is acceptable (alternative: eagerly spawn/lease during `hello`, which would change C16's `idle_release_tests.rs` invariant).
