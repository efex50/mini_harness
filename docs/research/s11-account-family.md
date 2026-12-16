<!-- synced_at: 62538a6 -->
# S11 — Account Family Contract: Design & Security Review

Phase 1 deliverable for `todo/açık/repo-omurga-redesign.md` step **S11** ("one `AccountFamily` impl per family — login plan, status, quota reader, isolation, DB codec; Codex confinement (bug 007) and pool tests must stay green"). Behaviour-preserving structural refactor only; no code changes in this phase.

---

## 1. Current Inventory (Per-Family Dispatch Sites)

Families today: **`claude`**, **`agy`** (dual quota groups: `gemini` and `claude/gpt`), **`chatgpt`** (Codex), plus the non-family standalone balance reader **`opencode/deepseek`**.

### 1.1 Identity, Preset Mapping, Metadata & DB/Serde/CLI Codec

| File:Line | Symbol | Per-Family Logic |
|---|---|---|
| `crates/harness-agent/src/accounts/mod.rs:65-71` | `AccountBackend` | Enum `{ Claude, Agy, Chatgpt }` (`#[serde(rename_all = "lowercase")]`, `clap::ValueEnum`). |
| `crates/harness-agent/src/accounts/mod.rs:75-82` | `AccountBackend::from_preset` | `Claude \| ClaudeAdapter => Claude`, `Agy \| Gemini => Agy`, `Codex => Chatgpt`, `OpenCode \| Custom => None`. |
| `crates/harness-agent/src/accounts/mod.rs:84-90` | `AccountBackend::label` | `Claude => "claude"`, `Agy => "agy"`, `Chatgpt => "chatgpt"`. |
| `crates/harness-agent/src/accounts/mod.rs:93-98` | `AccountBackend::quota_max_age` | `Claude \| Chatgpt => 120s`, `Agy => 300s`. |
| `crates/harness-agent/src/accounts/mod.rs:102-104` | `AccountBackend::requires_local_device_login` | `matches!(self, Self::Chatgpt)`. |
| `crates/harness-agent/src/accounts/mod.rs:277-284, 295-297` | `AccountStore::add` | Creates/rolls back `0700` subdir `home.join("codex")` only when `backend == AccountBackend::Chatgpt`. |
| `crates/harness-agent/src/backends/catalog.rs:121-123` | `account_family` | Delegates to `AccountBackend::from_preset(preset)`. |
| `crates/harness-agent/src/backends/selection.rs:92-127` | `telegram_account_family`, `remote_account_families` | Already catalog-driven via `auto_backends()` + `account_family()` + `requires_local_device_login()`. |
| `crates/server/src/db/stores.rs:78-88` | `parse_account_backend` | Unconverted by S8: hardcoded `match raw { "claude" \| "agy" \| "chatgpt" => ... }`. Called at `:838` (`load_accounts_mirror`); write path at `:477` uses `account.backend.label()`. |

### 1.2 Login Plan, Interactive Login & Telegram Remote Login Hosts

| File:Line | Symbol | Per-Family Logic |
|---|---|---|
| `crates/harness-agent/src/accounts/isolation.rs:100-110` | `login_plan` | `Claude => ("claude", ["auth", "login"])`, `Agy => ("agy", [])`, `Chatgpt => ("codex", ["login", "--device-auth"])`. |
| `src/account_cli.rs:191, 202-218` | `add` | `matches!(backend, AccountBackend::Agy)` polls `wait_for_agy_login` (kills interactive REPL after sign-in); `Claude` and `Chatgpt` wait for process exit. |
| `crates/server/src/telegram/accounts.rs:37, 389` | `LOGIN_HOSTS`, `is_allowed_login_url` | Hardcoded `["claude.ai", "console.anthropic.com", "accounts.google.com"]` for remote OAuth URL extraction. |
| `crates/server/src/telegram/accounts.rs:236, 892` | `parse_accounts_args`, `start_login` | Already method-driven via `requires_local_device_login()` to block remote `Chatgpt` add/login. |

### 1.3 Status / Health Check & `classify_check`

| File:Line | Symbol | Per-Family Logic |
|---|---|---|
| `crates/harness-agent/src/accounts/isolation.rs:113-137` | `check` | `Claude => ("claude", ["auth", "status"])` + `reports_logged_out(&detail)` (`:132, 169-172`); `Agy => ("agy", ["usage"])`; `Chatgpt => ("codex", ["login", "status"])` + `chatgpt_status(success, &output)` (`:127, 140-167`, fixed-string verdict from combined stdout/stderr). |
| `crates/harness-agent/src/accounts/usage.rs:1456-1479` | `classify_check` | `Agy \| Chatgpt => (success, None)`; `Claude =>` parses JSON `loggedIn` + `loginExpiresAt` while discarding raw PII `detail`. |

### 1.4 Quota Reader, Quota Groups, In-Band Warnings & OpenCode/DeepSeek

| File:Line | Symbol | Per-Family Logic |
|---|---|---|
| `crates/harness-agent/src/accounts/usage.rs:915-927` | `refresh_quota_cache` | `Claude => fetch_claude_oauth_usage`, `Chatgpt => chatgpt::fetch_chatgpt_usage`, `Agy => agy_usage`. Guarded by `if cfg!(test)` at `:891`. |
| `crates/harness-agent/src/accounts/usage.rs:986-1010` | `usage_report` | `Claude \| Chatgpt` use `FetchOutcome` + `with_cached_fallback` + `quota_view` (`native = None`); `Agy` calls `agy_usage` directly (`native = Some(...)`, no `with_cached_fallback`, **no `cfg!(test)` inside `agy_usage`**). |
| `crates/harness-agent/src/accounts/usage.rs:1197-1215` | `agy_usage` | Runs `agy usage --json` via `launch_plan` + `run_isolated_stdout_raw`, parses JSON/TSV, redacts human text. |
| `crates/harness-agent/src/accounts/usage.rs:1234-1403` | `fetch_claude_oauth_usage_outcome` | Reads `<home>/.credentials.json` (`claudeAiOauth.accessToken`), skips network under `cfg!(test)` (`:1241`), GETs `api.anthropic.com/api/oauth/usage` via `httpc`, retries once after `isolation::check` on 401/403. |
| `crates/harness-agent/src/accounts/chatgpt.rs:22-75` | `fetch_chatgpt_usage`, `run_probe` | Skips under `cfg!(test)` (`:26`), spawns `codex app-server` via `launch_plan`, validates `codex_home == <home>/codex`, reads `account/rateLimits/read` with 2.5s timeout + frame/byte caps. |
| `crates/harness-agent/src/accounts/usage.rs:959-965, 1030-1034, 1049-1053, 1063-1135` | `fetch_opencode_deepseek_usage` | Standalone host balance reader (`opencode/auth.json` or `DEEPSEEK_API_KEY` → `api.deepseek.com/user/balance`, `if cfg!(test)` at `:1064`). **Tech debt:** sets dummy `backend: AccountBackend::Agy` with `provider_label: Some("opencode")` at `:1091-1093`. |
| `crates/harness-agent/src/accounts/usage.rs:501` | `note_failure_for_model` | `(acct.backend == AccountBackend::Agy).then(\|\| agy_quota_group_for_model(Some(m)))` writes per-group `model_cooldowns`. |
| `crates/harness-agent/src/accounts/usage.rs:684-697, 701-745` | `agy_quota_group_for_model`, `chosen_window_buckets` | Hardcodes Gemini short names (`hydrogen`/`neon`/`flash`/`carbon`/`argon`) → `"gemini"`, else `"claude/gpt"`; Claude plain `5h`/`7d` + `Opus 7d`/`Sonnet 7d`. |
| `crates/harness-agent/src/accounts/usage.rs:248-259` | `exhausted_accounts` | When `model_hint == None`, hardcodes checking both `None` and `Some("gemini")` so AGY's Gemini group is not missed. |
| `crates/harness-agent/src/accounts/router.rs:433-462` | `active_cooldown_for_model` | Early-returns `account_cd` unless `account.backend == AccountBackend::Agy`; checks `:gemini` and `:claude/gpt` keys in `model_cooldowns`. |
| `crates/harness-agent/src/accounts/weight.rs:559-565` | `quota_bucket_label` | `Agy => format!("agy/{}", agy_quota_group_for_model(model_hint))`, `Claude => "claude"`, `Chatgpt => "chatgpt"`. |
| `src/account_cli.rs:368-374` | `print_cache_robin_weights` | `Agy => [("agy / gemini", Some("gemini-4-hydrogen")), ("agy / claude/gpt", Some("sonnet"))]`, `_ => [(family.label(), None)]`. |
| `crates/harness-agent/src/acp/mod.rs:1985-1988` | `send_prompt` | In-band `⚠` quota warning detection gated on `AccountBackend::from_preset(self.backend) == Some(AccountBackend::Agy)`. |
| `crates/harness-agent/src/acp/mod.rs:908-911` | `open_session` | `AgyLedger` recording gated on `AccountBackend::from_preset(config.backend) == Some(AccountBackend::Agy)` (Antigravity session ledger; backend-specific). |

### 1.5 Isolation (Dotfiles/Strict, `bwrap` Binds/Masks, Env Removal, CLI Launcher)

| File:Line | Symbol | Per-Family Logic |
|---|---|---|
| `crates/harness-agent/src/accounts/isolation.rs:20-41, 222` | `NAMED_ENV_REMOVE` | 20 provider env vars (Anthropic/Claude, Gemini/Google, OpenAI/Codex/Azure) scrubbed on **every** named launch. |
| `crates/harness-agent/src/accounts/isolation.rs:77-78` | `launch_plan` | `needs_bwrap = mode == Strict \|\| matches!(account.map(\|a\| a.backend), Some(AccountBackend::Agy))`. |
| `crates/harness-agent/src/accounts/isolation.rs:203-221` | `build_plan` | `Claude => (ConfigTarget::Claude, CLAUDE_CONFIG_DIR=<home>)`; `Agy => (ConfigTarget::Gemini, [])`; `Chatgpt => (ConfigTarget::Codex, check_private_dir(<home>/codex), CODEX_HOME=<home>/codex)`. |
| `crates/harness-agent/src/settings/account_isolation.rs:28-33, 78-82, 97-116` | `ConfigTarget`, `isolation_prefix` | `Host`, `Claude`, `Gemini`, `Codex` enum + `needs_wrap` matrix + bwrap `--bind`/`--tmpfs` rules (`~/.gemini`, `~/.claude`, `~/.codex`, `<root>`). |
| `src/account_cli.rs:443-491, 523-533, 544` | `build_cli_launch_plan`, `cli_cmd_with`, `run_inherited_command` | Second per-family CLI launcher duplicating `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `check_private_dir(<home>/codex)`, `bwrap --dev-bind / / --bind <home> ~/.gemini -- agy`, `bwrap` PATH check, and narrower per-family `env_remove` lists for Claude (3 vars) and Agy (4 vars) vs full `NAMED_ENV_REMOVE` for Chatgpt (20 vars). |
| `crates/harness-agent/src/acp/mod.rs:2352-2361, 2421-2425` | `confines_codex`, `pool_reuse_allowed`, `account_launch` | Mandatory Bug 007 confinement + Bug 008 pool bypass keyed on `BackendPreset::Codex` (not `AccountBackend`), covering both named and unnamed Codex launches. |

### 1.6 Current Edit-Site Count to "Add a Family"

| Area | Distinct Edit Sites Today | Files Touched |
|---|---|---|
| `crates/harness-agent/src/accounts/` | **15** baseline (`mod.rs`: 6, `isolation.rs`: 5, `usage.rs`: 3, `weight.rs`: 1), **+5** if multi-group quota (`usage.rs`: 4, `router.rs`: 1) | 4–5 files |
| `crates/harness-agent/src/settings/account_isolation.rs` | **3** (`ConfigTarget`, `needs_wrap`, `isolation_prefix`) | 1 file |
| `crates/server/src/db/stores.rs` | **1** (`parse_account_backend`) | 1 file |
| `src/account_cli.rs` | **3** baseline (`add`, `build_cli_launch_plan`, `cli_cmd_with`/`run_inherited_command`), **+1** if multi-group (`print_cache_robin_weights`) | 1 file |
| `crates/server/src/telegram/accounts.rs` | **1** (`LOGIN_HOSTS`, if remote login supported) | 1 file |
| `crates/harness-agent/src/acp/mod.rs` | **0–1** (if in-band quota warning applies) | 0–1 file |
| **Total today** | **23 baseline / 30 multi-group+in-band** | **8–10 files** |
| **Target after S11** | **2** (new `families/<name>.rs` impl + 1 row in `register_account_families!`; plus `backends/catalog.rs` link if adding a backend) | **2 files** |

---

## 2. Proposed `AccountFamily` Contract & Migration Plan

### 2.1 Home Crate & Module Layout

- **Home crate:** `crates/harness-agent/src/accounts/` (never `harness-core`; `worker-lite` must never depend on `harness-agent` per `AGENTS.md` §1).
- **New files:**
  - `crates/harness-agent/src/accounts/family.rs` — `AccountFamily` trait, static descriptor types (`AccountFamilySpec`, `ConfigMountKind`, `LoginMode`, `QuotaGroupSpec`, `QuotaReadResult`), `register_account_families!` macro, lookup/codec helpers (`all_families`, `family_for`, `parse_account_family_id`, `all_named_env_remove`), and inventory parity tests.
  - `crates/harness-agent/src/accounts/families/{mod,claude,agy,chatgpt}.rs` — one zero-sized impl (`CLAUDE_FAMILY`, `AGY_FAMILY`, `CHATGPT_FAMILY`) per family. `chatgpt.rs` moves or re-exports into `families/chatgpt.rs`.

### 2.2 Static Data Table vs Trait Code

Pure static data owns every declarative fact (zero runtime divergence, trivially testable across `all_families()`). Trait methods own only provider-specific I/O and parsing.

```rust
pub type BoxFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigMountKind {
    /// CLI reads its config dir from `env_var` (`CLAUDE_CONFIG_DIR` or `CODEX_HOME`).
    /// `dotfiles`: direct launch (no bwrap).
    /// `strict`: `B0 --tmpfs <root> --bind <cfg_dir> <cfg_dir> --tmpfs $HOME/<host_dotdir>`.
    EnvDir {
        env_var: &'static str,
        home_subdir: Option<&'static str>, // None (Claude), Some("codex") (Chatgpt)
        host_dotdir: &'static str,         // ".claude", ".codex"
    },
    /// CLI has no config-dir env var; binds `<home>` over `$HOME/<host_dotdir>`.
    /// `dotfiles`: `B0 --bind <home> $HOME/<host_dotdir>` (bwrap mandatory).
    /// `strict`: `B0 --tmpfs <root> --bind <home> $HOME/<host_dotdir>`.
    BindOverHostDotdir {
        host_dotdir: &'static str,         // ".gemini"
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMode {
    /// Interactive command exits when sign-in completes (`claude auth login`).
    InteractiveExit,
    /// Interactive command stays in a REPL; poll `check()` and kill on success (`agy`).
    InteractiveReplPoll,
    /// Requires a local interactive TTY device login (`codex login --device-auth`);
    /// forbidden remotely (e.g. Telegram `/accounts add`).
    LocalDeviceOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaGroupSpec {
    pub id: &'static str,           // e.g. "gemini", "claude/gpt"
    pub display_title: &'static str,// e.g. "agy / gemini", "agy / claude/gpt"
    pub sample_model: &'static str, // e.g. "gemini-4-hydrogen", "sonnet"
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountFamilySpec {
    pub id: &'static str,                         // canonical lowercase DB/serde/label key
    pub cli_program: &'static str,                // "claude" | "agy" | "codex"
    pub login_args: &'static [&'static str],
    pub status_args: &'static [&'static str],
    pub login_mode: LoginMode,
    /// Exact HTTPS host allowlist for remote Telegram OAuth URLs; MUST be empty for LocalDeviceOnly.
    pub remote_login_hosts: &'static [&'static str],
    pub isolation: ConfigMountKind,
    /// Provider credential env vars owned by this family; union across all families feeds NAMED_ENV_REMOVE.
    pub env_remove: &'static [&'static str],
    pub quota_max_age: std::time::Duration,
    /// Non-empty only for families with independent per-model-group quota buckets (AGY).
    pub quota_groups: &'static [QuotaGroupSpec],
    /// Whether successful ACP turns may carry `⚠` in-band quota warnings.
    pub in_band_quota_warnings: bool,
}

pub struct QuotaReadResult {
    pub outcome: harness_core::error::FetchOutcome<Vec<QuotaBucket>>,
    /// Redacted human-readable text (AGY only; stripped by Admin HTTP `sanitize_accounts`).
    pub native: Option<String>,
}

pub trait AccountFamily: Send + Sync {
    fn kind(&self) -> AccountBackend;
    fn spec(&self) -> &'static AccountFamilySpec;

    /// Returns the quota group id for `model_hint` on multi-group families; `None` for single-bucket.
    fn quota_group_for_model(&self, _model_hint: Option<&str>) -> Option<&'static str> {
        None
    }

    /// Parses `(exit_success, redacted_combined_output)` from `status_args` into a `CheckReport`.
    fn parse_status(&self, success: bool, output: &str) -> CheckReport {
        CheckReport { logged_in: success, detail: output.to_string() }
    }

    /// Extracts `(logged_in, login_expires_at)` for `probe_account_health`. Must discard raw `detail`.
    fn classify_health(&self, logged_in: bool, _detail: &str) -> (bool, Option<u64>) {
        (logged_in, None)
    }

    /// Fetches live quota buckets. Must use typed `FetchFailure` (never leak tokens/raw errors)
    /// and never touch host network/processes under `cfg!(test)`.
    fn fetch_quota<'a>(
        &'a self,
        store: &'a AccountStore,
        account: &'a Account,
    ) -> BoxFuture<'a, QuotaReadResult>;
}
```

### 2.3 Registration Macro (Mirroring S8 `register_backends!`)

```rust
macro_rules! register_account_families {
    ($($variant:ident => $impl:path,)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, clap::ValueEnum)]
        #[serde(rename_all = "lowercase")]
        pub enum AccountBackend {
            $($variant,)*
        }

        static FAMILIES: &[&'static dyn AccountFamily] = &[
            $(&$impl,)*
        ];
    };
}

register_account_families! {
    Claude => families::CLAUDE_FAMILY,
    Agy => families::AGY_FAMILY,
    Chatgpt => families::CHATGPT_FAMILY,
}
```

Public catalog & DB codec functions:
- `pub fn all_families() -> &'static [&'static dyn AccountFamily]`
- `pub fn family_for(backend: AccountBackend) -> &'static dyn AccountFamily`
- `AccountBackend::label(self) -> &'static str` → `family_for(self).spec().id`
- `AccountBackend::as_db_str(self) -> &'static str` → `self.label()`
- `AccountBackend::from_db_str(raw: &str) -> Option<Self>` → **exact case-sensitive ASCII match** on `spec().id` (strict SQLite codec for `crates/server/src/db/stores.rs:78`, rejecting uppercase/whitespace/unknown strings just like today's `match`)
- `AccountBackend::quota_max_age(self)` → `family_for(self).spec().quota_max_age`
- `AccountBackend::requires_local_device_login(self)` → `family_for(self).spec().login_mode == LoginMode::LocalDeviceOnly`
- `AccountBackend::from_preset(preset: BackendPreset) -> Option<Self>` → delegates to `backends::catalog::account_family(preset)` once `register_backends!` carries `family: Option<AccountBackend>` (single source of truth for backend → family).

### 2.4 Explicitly Kept OUTSIDE `AccountFamily`

1. **Bug 007 mandatory Codex confinement (`backends/codex/sandbox.rs`, `acp/mod.rs:2352, 2421`)** and **Bug 008 `pool_reuse_allowed` (`acp/mod.rs:2359`):** Must stay keyed on `BackendPreset::Codex`, NOT `AccountFamily`, because **unnamed** host Codex launches (`account == None`) must also be confined and never pooled.
2. **Human-only mutations (`AccountStore::add/remove/set_enabled/set_tags/set_priority`, CLI `refuse_if_subagent`, Telegram private-DM + step-up):** `AccountFamily` is strictly read/plan/probe-only; it exposes zero mutation or credential-writing APIs.
3. **`WorkspaceGuard::check_scope` (`harness-core/src/tools/mod.rs:996`), `secrets.rs`, `redact.rs`:** Stay in `harness-core`, decoupled from `AccountFamily` so family edits cannot weaken core sandbox/redaction invariants.
4. **`opencode/deepseek` balance probe (`usage.rs:1063-1135`):** Not an `AccountFamily` (no registry entry, no home dir, no login/isolation). Stays an explicit standalone balance probe called by `usage_report`.
5. **`AgyLedger` (`acp/mod.rs:908-943`):** Antigravity session ledger tracking; orthogonal to the account contract.

### 2.5 Migration Order (Small Coder Slices, 1–3 Files Each)

| Slice | Files (1–3) | Scope |
|---|---|---|
| **0. Freeze tests** | `accounts/tests.rs`, `settings/account_isolation.rs`, `server/src/db/tests.rs`, `server/src/admin/rmm_api.rs`, `server/src/telegram/accounts.rs`, `acp/mod.rs` | Add every missing freeze test from §4 BEFORE changing any production code. Run full gate. |
| **1. Family registry & DB codec** | `accounts/family.rs` + `accounts/families/{mod,claude,agy,chatgpt}.rs`, `accounts/mod.rs`, `server/src/db/stores.rs` | Introduce `AccountFamily`, `register_account_families!`, `from_db_str`/`as_db_str`, inventory parity tests; switch `AccountBackend` methods + `AccountStore::add` subdir creation + `stores.rs::parse_account_backend`. |
| **2. Isolation & launch plan** | `settings/account_isolation.rs`, `accounts/isolation.rs` | Drive `isolation_prefix` from `ConfigMountKind` (preserving `ConfigTarget` or converting cleanly); drive `launch_plan`, `login_plan`, `check`, `build_plan` from `family_for()`; verify `NAMED_ENV_REMOVE` equals the full cross-family union. |
| **3. Quota readers, health & groups** | `accounts/usage.rs`, `accounts/router.rs`, `accounts/weight.rs` | Dispatch `refresh_quota_cache`, `usage_report`, `classify_check`, `note_failure_for_model`, `exhausted_accounts` (unhinted multi-group loop), `quota_bucket_label`, `active_cooldown_for_model` through `AccountFamily`. Keep `opencode/deepseek` standalone. |
| **4a. CLI & Telegram callers** | `src/account_cli.rs`, `crates/server/src/telegram/accounts.rs` | Replace `is_agy`, `print_cache_robin_weights` match, `build_cli_launch_plan`/`cli_cmd_with` match, and hardcoded `LOGIN_HOSTS` with `AccountFamilySpec` data. Keep `refuse_if_subagent()` and all Telegram guards intact. |
| **4b. Backend catalog & ACP** | `crates/harness-agent/src/backends/catalog.rs`, `crates/harness-agent/src/acp/mod.rs` | Move `family: Option<AccountBackend>` into `register_backends!`, delegate `AccountBackend::from_preset`; replace `acp/mod.rs:1985` `== Some(Agy)` with `spec().in_band_quota_warnings`. Do NOT touch `confines_codex` or `pool_reuse_allowed`. |
| **5. Docs sync** | `crates/harness-agent/src/accounts/ARCH.md`, `crates/harness-agent/API.md`, `crates/server/src/db/ARCH.md` | Sync docs to new HEAD; run `mini_harness docs check`. |

---

## 3. Security Review (Threat Model by Slice)

### 3.1 Slice 1 — Registry, Home Subdirs & DB Codec

| # | Threat | Current Guard (`file:line`) | How Refactor Could Break It | Required Freeze Test (Before Refactor) |
|---|---|---|---|---|
| **T1.1** | **DB codec accepts forged/aliased/case-folded backend strings** (or rejects valid persisted rows), corrupting `accounts_mirror` or bypassing family filters. | `crates/server/src/db/stores.rs:78-88` (`parse_account_backend`: exact `"claude"\|"agy"\|"chatgpt"` match, `FromSqlConversionFailure` on unknown). | Reusing case-insensitive `find_backend` or `telegram_account_family` in `stores.rs` would accept `"CLAUDE"` or `"codex"` from SQLite instead of failing closed. | `db::tests::parse_account_backend_exact_roundtrip_and_rejects_unknown_or_mixed_case` |
| **T1.2** | **Path traversal / escape via `home_subdir` in `AccountStore::add` or `build_plan`** places credentials outside `<data>/accounts/<name>` (escaping `WorkspaceGuard::check_scope` and `**/accounts/**` masks). | `crates/harness-core/src/tools/mod.rs:996-998` (`is_account_path` before `allow_outside`); `accounts/mod.rs:264, 275-284, 500-536` (`validate_name`, `create_private_dir` `0700`, `check_private_dir` no-symlink/no-group-world bits). | A future or refactored `ConfigMountKind::EnvDir { home_subdir: Some(...) }` containing `/`, `..`, or empty string could escape `<data>/accounts/<name>`, or `AccountStore::add` could omit `0700` creation / rollback on failure. | `accounts::tests::family_specs_isolation_paths_are_safe_single_components` + existing `chatgpt_private_home_is_created_and_checked` + `harness_core::tools::accounts_dir_is_denied_to_guards` |
| **T1.3** | **Serde / CLI / DB key drift** breaks registry deserialization or `clap` parsing of `--backend`. | `accounts/mod.rs:65-71, 84-90` (`#[serde(rename_all = "lowercase")]`, `clap::ValueEnum`, `label()`). | Macro-generated enum variant name or `spec().id` diverges from serde/clap/DB string. | `accounts::tests::family_registry_ids_match_serde_clap_and_db_codec_without_collisions` |

### 3.2 Slice 2 — Isolation, Env Scrubbing & `bwrap` Masks

| # | Threat | Current Guard (`file:line`) | How Refactor Could Break It | Required Freeze Test (Before Refactor) |
|---|---|---|---|---|
| **T2.1** | **Cross-family credential env inheritance**: a named account launch inherits another provider's API key (e.g., `OPENAI_API_KEY` leaked into a `claude` launch, or `ANTHROPIC_API_KEY` into `codex`). | `accounts/isolation.rs:20-41, 222` (`NAMED_ENV_REMOVE`: all 20 vars scrubbed on every named launch), applied in `isolation.rs:264-266`, `chatgpt.rs:57-59`, `acp/process.rs:180-186`. | Splitting env vars per family and scrubbing only `family.spec().env_remove` instead of the cross-family union, or accidentally dropping any of the 20 keys during migration. | `accounts::tests::named_env_remove_is_complete_and_applied_cross_family` |
| **T2.2** | **Fail-open `bwrap` fallback or missing `strict` masks**: missing `bwrap`, missing `HOME`, empty root, or non-UTF-8 path silently falls back to unwrapped host execution, or `strict` mode omits `--tmpfs <root>` / `--tmpfs $HOME/.claude` / `--tmpfs $HOME/.codex`, or `agy` stops requiring `bwrap` in `dotfiles`. | `settings/account_isolation.rs:66-119` (`needs_wrap`, `!bwrap => bail!`, `--tmpfs <root>`, `--bind`/`--tmpfs` per target, `require_path_str`/`require_subdir_str`); `accounts/isolation.rs:77-78, 200-221` (`check_private_dir` on `home` and `home/codex`). | Converting `ConfigTarget` → `ConfigMountKind` could: (a) drop `(Strict, Host)` when `has_accounts == true`; (b) bind `<home>` instead of `<home>/codex` for Chatgpt; (c) omit `--tmpfs $HOME/.claude` or `--tmpfs $HOME/.codex`; (d) skip `check_private_dir(&home.join("codex"))`; (e) drop `bwrap` requirement for `BindOverHostDotdir` in `dotfiles`. | `settings::account_isolation::tests::isolation_prefix_matrix_and_dotfiles_has_no_tmpfs` + `required_mounts_fail_closed_and_direct_rows_skip_bwrap` + NEW `accounts::tests::all_families_isolation_plans_preserve_strict_and_dotfiles_invariants` (checks every family × both modes × `bwrap=false` × open permissions on `home` and `home/codex`) |
| **T2.3** | **Bug 007 Codex confinement breakage or nested `bwrap`**: `confine_codex` fails on named launches, allows unnamed launches unconfined, or double-wraps `bwrap`. | `acp/mod.rs:2352-2361, 2421-2425` (`confines_codex`, `pool_reuse_allowed`, `confine_codex` unconditionally on `BackendPreset::Codex`); `backends/codex/sandbox.rs:246-247, 357-435` (`gather_inputs` requires `env_set` `"CODEX_HOME"` == `<accounts_root>/<name>/codex` (2 path components), unwrapped `label_program`, strips `strict` `bwrap` prefix). | Changing `LaunchPlan.env_set` key/path for `Chatgpt`, changing `label_program` to `"bwrap"`, or moving confinement into `AccountFamily` (leaving `account == None` Codex launches unconfined!). | Existing 8 tests in `backends/codex/sandbox.rs:708-916` + NEW `backends::codex::sandbox::tests::chatgpt_build_plan_dotfiles_and_strict_feed_confine_codex_cleanly` + `acp::tests::codex_never_pooled_and_unnamed_launch_still_confined` |

### 3.3 Slice 3 — Quota Readers, Token Handling, Redaction & `cfg!(test)`

| # | Threat | Current Guard (`file:line`) | How Refactor Could Break It | Required Freeze Test (Before Refactor) |
|---|---|---|---|---|
| **T3.1** | **OAuth token / API key / PII leakage via quota errors, status details, or `Admin HTTP` response.** | `usage.rs:1230-1403` (Claude token in header only, fixed `FetchFailure` variants, `quota_view` short codes); `usage.rs:1456-1479` (`classify_check` discards raw `detail`); `isolation.rs:140-167` (`chatgpt_status` returns fixed constants only); `chatgpt.rs:15-100, 140-260` (2.5s timeout, 256 KiB/frame, 64 frames, 1 MiB cap, `codex_home` match check, fixed `FetchFailure`); `usage.rs:1208-1215` (AGY `redact_secrets`); `server/src/admin/rmm_api.rs:259-274` (`sanitize_accounts` removes `"native"` + redacts strings). | Returning `anyhow::Error` from `AccountFamily::fetch_quota` could leak headers/tokens into `quota_note` or `native`; generalizing `parse_status` could return raw `codex login status` stderr; renaming `AccountUsage.native` breaks `rmm_api.rs:269` `map.remove("native")`, leaking AGY account email to Admin HTTP. **Minor existing gap found:** `usage.rs:1003-1008` stores `format!("unavailable: {err:#}")` in `native` without passing through `redact_secrets` — S11 should redact it too. | `accounts::tests::status_and_quota_errors_never_leak_tokens_or_raw_pii` + `server::admin::rmm_api::tests::sanitize_accounts_strips_native_from_serialized_account_usage` |
| **T3.2** | **Host network/process/credential access during unit tests (`cfg!(test)` leak).** | `launch.rs:151` (`open_for_runtime`), `isolation.rs:69-70` (Dotfiles under test), `usage.rs:891` (`refresh_quota_cache`), `usage.rs:1064` (`fetch_opencode_deepseek_usage`), `usage.rs:1241` (`fetch_claude_oauth_usage_outcome`, deliberately AFTER `read_claude_access_token` at `:1238`), `usage.rs:1348` (`claude_cli_user_agent`), `usage.rs:1486` (`probe_account_health`), `chatgpt.rs:26` (`fetch_chatgpt_usage`). **Existing gap found:** `usage.rs:1197` (`agy_usage`) and `usage.rs:1513` (`refresh_idle_accounts`) have NO `cfg!(test)` guard — `usage_report(&store, None)` with an AGY account tries to spawn `bwrap -- agy usage --json` in unit tests! | Moving fetchers to `families/*.rs` could omit `cfg!(test)` in a family impl, or put `cfg!(test)` before `read_claude_access_token` (breaking `usage_report_notes_missing_claude_credentials` at `tests.rs:872`). | `accounts::tests::all_families_fetch_quota_and_usage_report_are_hermetic_under_cfg_test` (with empty `PATH` and registered Claude/Agy/Chatgpt accounts) |
| **T3.3** | **AGY dual-bucket (`gemini` vs `claude/gpt`) regression (Bug 009 interaction).** | `usage.rs:248-259, 501, 684-745`, `router.rs:433-462`, `weight.rs:559-565`. | Generalizing multi-group helpers could merge AGY's `gemini` and `claude/gpt` buckets, drop unhinted multi-group checks in `exhausted_accounts`, or drop per-group cooldowns in `active_cooldown_for_model`. | `accounts::tests::agy_dual_quota_groups_isolated_in_exhausted_cooldown_and_labels` |

### 3.4 Slice 4 — CLI, Telegram, Backend Catalog & ACP Callers

| # | Threat | Current Guard (`file:line`) | How Refactor Could Break It | Required Freeze Test (Before Refactor) |
|---|---|---|---|---|
| **T4.1** | **Human-only mutation boundary weakened** (LLM / MainAgent / subagent / Admin HTTP gains account add/remove/enable/disable/tag/priority/login). | CLI: `src/account_cli.rs:88, 99, 105, 111, 118, 124, 495` (`refuse_if_subagent()`). Admin HTTP: `server/src/admin/rmm_api.rs:336-395`, `rbac.rs:429-431, 452-453` (only `GET /api/accounts` + `PATCH /api/accounts/strategy`). Telegram: `server/src/telegram/accounts.rs:213-246, 536-664, 889-896` (`is_private`, `PendingAction::Account` step-up, `requires_local_device_login`). MainAgent/Subagent: zero account-mutation tools in `ops/catalog.rs` & `tools/descriptor.rs`. | Refactoring `account_cli.rs` could drop `refuse_if_subagent()` on `cli_cmd` or `add`; adding `login` methods to a shared facade could accidentally expose them to server/agent layers. | `account_cli::tests::all_mutating_and_cli_subcommands_refuse_subagent_depth` + `server::admin::rmm_api::tests::accounts_http_exposes_no_mutation_or_login_routes` + `server::telegram::accounts::tests::chatgpt_rejected_at_parse_and_start_login_and_mutations_require_private_dm` |
| **T4.2** | **Telegram remote OAuth phishing / open redirect via `LOGIN_HOSTS`.** | `crates/server/src/telegram/accounts.rs:37, 373-398` (HTTPS only, exact host in `LOGIN_HOSTS`, no userinfo, no port, no lookalike suffix). | Deriving hosts from `AccountFamilySpec::remote_login_hosts` could accidentally include hosts for `LocalDeviceOnly` families (`Chatgpt`), or relax exact-host / no-port / no-userinfo checks. Conversely, scoping `is_allowed_login_url` to `family_for(backend).spec().remote_login_hosts` **tightens** security (Claude login cannot emit Google URLs). | `accounts::tests::local_device_only_families_have_empty_remote_login_hosts` + existing `telegram::accounts::tests` URL rejection matrix extended to per-family scoping |
| **T4.3** | **`account cli` env scrubbing regression or `bwrap` check bypass.** | `src/account_cli.rs:433-559` (Chatgpt scrubs full `NAMED_ENV_REMOVE`, checks `check_private_dir(<home>/codex)`; Agy requires non-empty `HOME` + `bwrap` in `PATH`). | Unifying `build_cli_launch_plan` via `ConfigMountKind` could weaken Chatgpt's `NAMED_ENV_REMOVE` to a smaller subset, or skip `check_private_dir` on `home_subdir`, or omit the `bwrap` PATH check for `BindOverHostDotdir`. | Existing `account_cli.rs:652-955` tests + NEW `account_cli::tests::cli_launch_plan_scrubs_full_named_env_and_checks_private_subdir` |
| **T4.4** | **ACP in-band quota warning or pool-reuse drift.** | `acp/mod.rs:1985-1988` (in-band `⚠` check for `Agy`), `acp/mod.rs:2352-2361` (`confines_codex`, `pool_reuse_allowed`). | Changing `acp/mod.rs:1985` or `backends/catalog.rs` `family` wiring could mis-map `BackendPreset::Codex` → `None` (breaking account selection) or accidentally alter `pool_reuse_allowed`. | `backends::catalog::tests::preset_to_account_family_mapping_matches_frozen_table` + `acp::tests::pool_reuse_allowed_frozen_for_all_presets` |

### 3.5 Separate Security Observation (Out of S11 Scope)

- `crates/harness-core/src/tools/secrets.rs:38-49` (`DEFAULT_SECRET_PATTERNS`) masks `.credentials.json` and `**/accounts/**` but does **not** include `auth.json`. Real account data under `<data>/accounts/` is already blocked by `is_account_path` + `**/accounts/**`, and `~/.local/share/opencode/auth.json` is outside workspaces, so this does not break an S11 invariant, but a repo-local `auth.json` would not be default-masked. Track separately if desired; do not mix into S11.

### 3.6 Bug 009 Interaction Analysis & Scope Verdict

**Root cause confirmed in code** (`bug/009-rol-router-tukenmis-5h-kotali-hesabi-seciyor.md`):
1. `tools/roles.rs:1266-1313` ranks candidates via `evaluate_account_candidate_in_store` (`weight.rs:576-759`), which scores the family using the *best* account (reading `cached_quota_windows_for_model` including stale snapshots, while `exhausted_accounts` at `usage.rs:214-232` ignores stale snapshots without a future `resets_at`, and `is_healthy_quota` at `router.rs:978` treats missing/stale scores as healthy), then returns `RoleSelection { account: None }` (unpinned!).
2. `accounts/launch.rs:201-219` subsequently runs `select_with_hint` (`cache_robin`), which selects by sticky affinity / rendezvous hash — not necessarily the `best_account` that won role ranking — so a stale/0%-5h sticky account (`mustafa-gemini`) can still be picked.
3. On in-band quota failure (`acp/mod.rs:1993`), only `mustafa-gemini:claude/gpt` is cooled; `src/main.rs:1765` re-runs role resolution without excluding `mustafa-gemini`, switching to `agy/gemini-4-hydrogen` where `mustafa-gemini` is not yet cooling and hits its 0% `gemini` 5h quota too.

**Verdict: S11 MUST NOT fix Bug 009.**
- **Why:** S11 is a behaviour-preserving contract refactor with a separate security review. Fixing Bug 009 changes routing semantics across `router.rs`, `weight.rs`, `tools/roles.rs`, and `src/main.rs`'s retry loop (stale-snapshot handling, affinity vs role-rank selection, cross-account retry exclusion), which would blur the S11 diff and break parity freeze tests.
- **How S11 helps Bug 009:** Centralizing `quota_groups` and `quota_group_for_model` on `AccountFamily` eliminates the ad-hoc `agy` string branches across 5 files, making the follow-up Bug 009 PR smaller and safer. During S11, freeze AGY dual-bucket behaviour (`T3.3`) so Bug 009 cannot worsen.

---

## 4. Freeze-Test List (Write First in Slice 0, Before Any Production Edit)

Existing tests already cover much of `account_isolation.rs` (`:158-666`), `backends/codex/sandbox.rs` (`:708-950`), `acp/pool_tests.rs`, `accounts/chatgpt.rs` (`:346-745`), and `accounts/tests.rs` (store perms, Claude/Agy/Chatgpt plans, routing strategies). Add the following **11 missing freeze tests** BEFORE Slice 1:

| # | Target File | Proposed Test Name | What It Asserts |
|---|---|---|---|
| 1 | `crates/server/src/db/tests.rs` | `parse_account_backend_exact_roundtrip_and_rejects_unknown_or_mixed_case` | Every `AccountBackend` round-trips via `accounts_mirror` (`label()` → `load_accounts_mirror`); direct SQL rows with `"CLAUDE"`, `"codex"`, `""`, `"opencode"`, `" agy "` fail with `FromSqlConversionFailure`. |
| 2 | `crates/harness-agent/src/accounts/tests.rs` | `family_registry_ids_match_serde_clap_and_db_codec_without_collisions` | Every `AccountBackend` has unique lowercase `label()` matching `serde_json::to_string`, `clap::ValueEnum::to_possible_value`, and (after Slice 1) `from_db_str`/`as_db_str`. |
| 3 | `crates/harness-agent/src/accounts/tests.rs` | `named_env_remove_is_complete_and_applied_cross_family` | Exact 20-key set check on `NAMED_ENV_REMOVE`; `build_plan` for each of `Claude`, `Agy`, `Chatgpt` includes all 20 keys in `plan.env_remove` (cross-family scrubbing). |
| 4 | `crates/harness-agent/src/accounts/tests.rs` | `all_families_isolation_plans_preserve_strict_and_dotfiles_invariants` | Matrix over `{Host, Claude, Agy, Chatgpt}` × `{Dotfiles, Strict}` × `{bwrap=true, bwrap=false}`: verifies exact `--tmpfs <root>`, host dotdir masks, `home/codex` bind, `MH_ACCOUNT`, fail-closed when `bwrap=false`, and `check_private_dir` rejection of `0755` `home` and `home/codex`. |
| 5 | `crates/harness-agent/src/backends/codex/sandbox.rs` | `chatgpt_build_plan_dotfiles_and_strict_feed_confine_codex_cleanly` | Feeds real `accounts::isolation::build_plan` output for `Chatgpt` (both `Dotfiles` and `Strict`) into `build_codex_plan`: asserts `CODEX_HOME == <root>/<name>/codex`, unwrapped `label_program`, zero nested `bwrap`, and scrubbed env. |
| 6 | `crates/harness-agent/src/acp/mod.rs` | `pool_reuse_allowed_and_confines_codex_frozen_for_all_presets` | Iterates all `BackendPreset` variants: only `Codex` has `confines_codex == true` and `pool_reuse_allowed == false`; `Agy`/`Claude`/`OpenCode`/`Gemini`/`ClaudeAdapter` stay poolable. |
| 7 | `crates/harness-agent/src/accounts/tests.rs` | `status_and_quota_errors_never_leak_tokens_or_raw_pii` | Feeds fake `sk-ant-api03-...` / `Bearer ...` / email strings into `chatgpt_status`, `classify_check`, and every `FetchFailure` variant through `quota_view`: asserts zero secret/PII substring survival. |
| 8 | `crates/harness-agent/src/accounts/tests.rs` | `usage_report_is_hermetic_under_cfg_test_for_all_families` | Registers `Claude` (with & without `.credentials.json`), `Agy`, and `Chatgpt` in a tempdir store; runs `usage_report(&store, None)` with empty `PATH` and asserts no host spawn/network (note: AGY will fail until `agy_usage` gets `cfg!(test)` — see Decision D4!). |
| 9 | `crates/harness-agent/src/accounts/tests.rs` | `agy_dual_quota_groups_isolated_in_exhausted_cooldown_and_labels` | Freezes `quota_bucket_label`, `note_failure_for_model` + `active_cooldown_for_model` (`gemini` vs `claude/gpt` + `None` hint), and `exhausted_accounts` (`Some("gemini")`, `Some("sonnet")`, `None`). |
| 10 | `crates/server/src/admin/rmm_api.rs` | `sanitize_accounts_strips_native_from_serialized_account_usage_and_no_mutation_routes` | Serializes a real `AccountUsage` containing AGY `native` email/secret text through `sanitize_accounts` (asserts `"native"` key absent); asserts `POST/PUT/DELETE /api/accounts` are not routed (404/405). |
| 11 | `crates/server/src/telegram/accounts.rs` | `telegram_accounts_enforces_local_device_login_and_private_dm_for_mutations` | Asserts `parse_accounts_args` rejects `add` for `chatgpt`/`codex` even in private DM, `start_login` refuses `Chatgpt` directly, and group chat rejects all mutations (`add`/`enable`/`disable`/`remove`/`tag`/`priority`). |

Plus one catalog parity freeze test in `crates/harness-agent/src/backends/catalog.rs`:
- `preset_to_account_family_mapping_matches_frozen_table` — freezes `Claude|ClaudeAdapter => Claude`, `Agy|Gemini => Agy`, `Codex => Chatgpt`, `OpenCode|Custom => None`.

---

## 5. Recommendation & Open Decisions for the Human

### Recommendation: **GO WITH CONDITIONS**

S11 is cleanly scoped, eliminates ~23–30 scattered per-family edit sites down to 2, finishes the unconverted S8 SQLite `parse_account_backend` site, and requires zero security-boundary weakening — **provided** these 5 conditions are enforced:

1. **Slice 0 freeze tests merge/pass first** before any production code refactor.
2. **Bug 007 confinement (`confines_codex`) and Bug 008 (`pool_reuse_allowed`) stay on `BackendPreset::Codex`**, never moved onto `AccountFamily` (unnamed Codex launches must remain confined).
3. **Cross-family `NAMED_ENV_REMOVE` union** is preserved on every named launch (never narrowed to single-family env vars).
4. **`AccountFamily` stays read/plan/probe-only** (no mutation or credential-writing methods; CLI `refuse_if_subagent`, Telegram private-DM + step-up + local-device-only, and Admin HTTP read-only/strategy-only remain untouched).
5. **Bug 009 stays out of S11** (handle as a dedicated follow-up PR right after S11).

### Open Decisions for the Human

1. **D1 — Telegram `LOGIN_HOSTS` scoping (`crates/server/src/telegram/accounts.rs:37`):**
   - *Option A (Recommended):* Scope URL validation per-family (`family_for(backend).spec().remote_login_hosts`), so a Claude login only accepts `claude.ai`/`console.anthropic.com` and an AGY login only accepts `accounts.google.com`. Slightly tighter security; zero legitimate flow breaks.
   - *Option B:* Keep the union of `remote_account_families()` hosts (100% identical to today).
2. **D2 — `account cli` `env_remove` alignment (`src/account_cli.rs:448, 460, 483`):**
   - *Option A (Recommended):* Scrub full `NAMED_ENV_REMOVE` (all 20 vars) for `claude` and `agy` in `account cli` too, matching `chatgpt` and `accounts/isolation.rs`.
   - *Option B:* Keep today's narrower 3-var/4-var lists for `claude`/`agy` in `account cli` (strictly zero behaviour change, requires an extra field or keeps `account_cli` split).
3. **D3 — `opencode/deepseek` dummy `AccountUsage.backend` (`usage.rs:1092`):**
   - *Option A (Recommended for S11):* Keep `backend: AccountBackend::Agy, provider_label: Some("opencode")` untouched in S11 so `GET /api/accounts` JSON wire shape is 100% unchanged; clean up separately if `AccountUsage` moves to `harness-wire`.
   - *Option B:* Change `AccountUsage.backend` to `Option<AccountBackend>` in S11 (minor JSON change: `"backend": null` for `opencode/deepseek`).
4. **D4 — Close the `agy_usage` / `refresh_idle_accounts` `cfg!(test)` hermeticity gap in S11?**
   - *Option A (Recommended):* Add `if cfg!(test) { return QuotaReadResult { outcome: FetchOutcome::Skipped(SkipReason::Test), native: None }; }` in `AGY_FAMILY::fetch_quota` (and `if cfg!(test) { return 0; }` in `refresh_idle_accounts`, plus `redact_secrets` on AGY error `native`) so Freeze Test #8 passes across all 3 families. (Preserve Claude's `read_claude_access_token`-before-`cfg!(test)` order so `tests.rs:872` stays green.)
   - *Option B:* Leave `agy_usage` unguarded in S11 and scope Freeze Test #8 to `Claude` + `Chatgpt` only.
5. **D5 — `ConfigTarget` public API (`settings/account_isolation.rs:28`):**
   - *Option A (Recommended):* Replace `ConfigTarget` with `Option<ConfigMountKind>` internally (and re-export `ConfigMountKind`), updating internal callers in `harness-agent` (`settings/account_isolation.rs` + `accounts/isolation.rs` — no external crate imports `ConfigTarget`).
   - *Option B:* Keep `ConfigTarget` as a thin compatibility enum delegating to `ConfigMountKind`.

## Human decisions (2026-12-16)

- **Go with conditions:** approved (all five conditions above are binding).
- **D1:** YES — Telegram OAuth `LOGIN_HOSTS` scoped per family.
- **D2:** YES — `account cli` scrubs the full `NAMED_ENV_REMOVE` list for `claude`/`agy` too.
- **D3:** keep `backend: Agy, provider_label: Some("opencode")` wire shape (no change).
- **D4:** NOT in S11 — `agy_usage`/`refresh_idle_accounts` `cfg!(test)` gaps and AGY `native` redaction keep today's behaviour (deferred; to be filed separately).
- **D5:** replace internal-only `ConfigTarget` with `Option<ConfigMountKind>` (internal, no behaviour change).
