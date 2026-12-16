<!-- synced_at: 9b33a7f -->
# S9 settings schema

## Overview and placement

A single descriptor table in `crates/harness-agent/src/settings/schema.rs` (re-exported by
`harness_agent::settings`) is the single source of truth for every `HarnessSettings` key (all 35
struct fields plus the UI-only `show_thoughts` key persisted alongside them in `settings.json`).
Placing the table in `harness-agent` preserves all crate boundaries: `worker-lite` never depends on
`harness-agent`, `worker` still builds with `--no-default-features`, and `workflow-core` keeps zero
internal dependencies.

## Core types

- `SettingSurface`: `Cli`, `Neovim`, `Telegram`, `AdminApi` (empty slice = file/operator-only).
- `SettingApplies`: `Live`, `NextSession`, `Restart` (serialized `snake_case`).
- `SettingKind`: `Bool`, `Enum { options: &'static [&'static str] }`,
  `Int { min: i64, max: i64, step: i64 }`, `Str { max_len: usize }`, `Structured`.
- `SettingDefault`: `Bool(bool)`, `Int(u64)`, `Str(&'static str)`, `Unset`.
- `ResetBehavior`: `RemoveKey` (delete key from JSON object so effective default applies) or
  `SetDefault` (write canonical default / clear on `null`).
- `SettingDescriptor`: `key`, `section`, `label`, `help`, `kind`, `default`, `reset`,
  `editable_surfaces`, `human_only`, `applies`, `unset_sentinel`, `ui_step_only`.
- `UiFieldSpec`: wire projection for Neovim `settings/get` (`key`, `section`, `label`, `help`,
  `kind`, `default`, `applies`, `read_only`) preserving the exact 8-field JSON shape without leaking
  internal or operator-only keys.
- `SettingValidationError`: `Denied(String)` (read-only / surface-disallowed) vs `Invalid(String)`
  (bad type/range/enum/chars).

Enum options derive from S8 `backends::selection`:
- `default_backend` and `subagent_default_backend`: `settings_ids()` (`auto`, `claude`, `agy`,
  `opencode`, `codex`).
- `default_reasoning`: `settings_levels()` (`auto`, `low`, `medium`, `high`, `xhigh`, `max`).
- `account_strategy`: `ACCOUNT_STRATEGIES` (`failover`, `least_loaded`, `round_robin`,
  `highest_quota`, `cache_robin`; default `cache_robin`, legacy `sticky_robin` normalized on load).
- `skills_repo`: `["ask", "on", "off"]` (default `ask`).

Shared helpers on `schema`:
- `setting_descriptors()`, `setting_descriptor(key)`, `descriptors_for_surface(surface)`,
  `neovim_ui_schema()`.
- `validate_json_value(desc, surface, value) -> Result<Option<Value>, SettingValidationError>` and
  `parse_text_value(desc, surface, raw) -> Result<Option<Value>, SettingValidationError>` (handles
  reset tokens `default`/`reset`/`clear`/`none` and sentinels `auto`/`""`).
- `effective_json_value(desc, settings, show_thoughts)` (with `redact_secrets` for string values).
- `patch_json_setting_in_file(path, desc, surface, patch)` (reads JSON object, preserves unknown
  keys such as `design` or future fields, validates via `HarnessSettings` deserialization, writes
  atomically with `0600` on Unix).

## Consumers and surface parity

| Surface | Consumer files | Editable keys & notes |
|---|---|---|
| Core & CLI/REPL | `harness-agent/src/settings/schema.rs`, `settings.rs`, `src/main.rs`, `client/src/repl/local_cmds.rs`, `repl-core/src/slash.rs` | Existing CLI subcommands (`show`, `compact-model`, `compact-reasoning`, `advisor-model`, `reset`) and REPL `/settings` subcommands keep exact grammar; `SETTINGS_WORDS` synced with active subcommands. |
| Neovim bridge & Lua | `client/src/nvim_bridge/settings.rs`, `nvim_bridge/slash.rs`, `nvim/dashboard/settings_model.lua` | `settings/get` serves `neovim_ui_schema()` (exact 11 allowlisted keys); `settings/update` validates via `validate_json_value(..., Neovim, ...)`. Lua fallback stays minimal (`auto` for backend/reasoning) with stale defaults fixed. |
| Admin API | `server/src/admin/main_api.rs` | `PATCH /api/main/config` derives its 2 editable keys (`compact_stale_ttl_secs`, `subagent_default_backend`) and validation/reset rules from `SettingSurface::AdminApi` (`compact_stale_ttl_secs` keeps step-free non-negative integer acceptance; `subagent_default_backend` stores `"auto"` and clears on `null`/`"default"`). |
| Telegram `/settings` | `server/src/telegram/{commands,dispatch,interact,settings_cmd}.rs` | New `/settings` command backed by `SettingSurface::Telegram` (11 keys: 10 shared `HarnessSettings` UI keys excluding Neovim-only `show_thoughts`, plus `subagent_default_backend`). Lists keys, labels, defaults, enum options (S8), and applicability; mutations validate via schema and patch `settings.json` preserving unknown keys. |

### Stale/inconsistent lists fixed

1. `client/src/nvim_bridge/settings.rs` and `client/nvim/dashboard/settings_model.lua`:
   `account_strategy` default was `"failover"` instead of `AccountStrategy::default()`
   (`"cache_robin"`).
2. `client/nvim/dashboard/settings_model.lua`: `compact_stale_ttl_secs` fallback had `max = 86400`
   and `default = 3600` instead of `max = 604800` and `default = 172800`
   (`DEFAULT_COMPACT_STALE_TTL_SECS`).
3. `repl-core/src/slash.rs`: `SETTINGS_WORDS` omitted active `/settings` subcommands
   (`account-strategy`, `compact`, `rtk`, `role`, `subagent`, `thoughts`).
4. `client/src/nvim_bridge/slash.rs`: `/settings` omitted `account-strategy` (present in REPL
   `local_cmds.rs`); wired through `save_account_strategy_to`.

## Security boundaries (unchanged)

- **Operator/file-only keys** (`custom_backends`, `trusted_skill_dirs`, `account_isolation`,
  `cache_robin`): `human_only: true`, `editable_surfaces: &[]`; never serialized into Neovim
  `settings/get` schema/values, Admin `/api/main/config`, or Telegram `/settings`.
- **Human-only editable keys** (`account_strategy`, `skills_repo`): `human_only: true`; editable
  only by a human (Neovim RPC, local CLI/REPL, or Telegram private Admin DM with step-up), never
  from LLM/agent tools.
- **Telegram `/settings` gate**: restricted to private Admin DMs (`level >= Admin`, `chat_id > 0`,
  `chat_id == user_id`); all mutations require a 60s `[Confirm] [Abort]` step-up card
  (`PendingAction::HarnessSetting`) with authority re-verified on button press; `Notify` and
  unauthorized chats remain silently denied (`tg.denied`); outputs pass `redact_secrets`.
- **Unchanged separate security stores**: `ServerSettings` (`crates/server/src/server_settings.rs`,
  `GET/PATCH /api/settings`, `StepUpRequired` / `lowered_fields` / Internet profile invariants),
  `MainApprovalMode` (`PUT /api/main/mode`, `FullAuto` `confirm: "full-auto"` / Admin DM step-up,
  restart -> `Ask`), `secret_policy.json`, and `accounts/` are completely untouched.
- **Unknown keys**: `settings/update`, `save_account_strategy_to`, and Telegram `/settings` all
  patch the raw JSON object so `design` and future keys survive.

## Test plan

1. **Schema parity (`crates/harness-agent/src/settings/schema.rs`)**:
   - Every serialized key of a fully populated `HarnessSettings` appears in `SETTINGS_DESCRIPTORS`
     with no duplicates.
   - Frozen surface inventories (`Neovim`, `AdminApi`, `Telegram`), defaults (including
     `account_strategy == "cache_robin"`, `compact_stale_ttl_secs == 172800`), S8 backend/reasoning
     options, reset semantics, `human_only` flags, and validation matrices (including step vs
     non-step `Int`, sentinel removal, `sticky_robin` rejection on UI, and unknown-key preservation).
2. **Neovim bridge & Lua (`crates/client/src/nvim_bridge/tests.rs`, `crates/client/nvim/tests/run.lua`)**:
   - Parity between `settings/get` schema/values and `neovim_ui_schema()`, forbidden-substring check,
     rev/staleness/read-only/validation tests, `SETTINGS_WORDS` parity, and headless Lua tests.
3. **Admin API (`crates/server/src/admin/main_api.rs`)**:
   - Existing + schema-parity tests for `GET/PATCH /api/main/config` (exact 2 editable keys,
     validation, reset, error cases).
4. **Telegram `/settings` (`crates/server/src/telegram/settings_cmd.rs`, `commands.rs`)**:
   - `commands.rs` menu/lookup parity, private-Admin-DM-only enforcement, step-up confirm flow,
     schema-driven listing (including S8 `default_backend` options), validation, reset, rejection of
     operator-only keys, unknown-key preservation, and secret redaction.
