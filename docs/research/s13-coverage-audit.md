<!-- synced_at: b7b71fc -->
# S13 Coverage Audit — Extension Edit Sites vs §4 Targets

Audit of the `redesign` branch at `b7b71fc` against `todo/açık/repo-omurga-redesign.md` §4 acceptance targets and S3–S12 deliverables. Every edit-site count, test name, and `file:line` reference below was verified directly against the codebase (read-only audit; no `cargo`/`git` commands run).

---

## 1. Summary Table: Edit Sites Now vs §4 Targets

| Extension kind | §4 target | Edit sites now | Gap |
|---|---|---|---|
| **Workspace tool** (`workspace_tools!`) | ≤ 2 sites (descriptor + executor); auto-propagates to CLI, MCP, ACP, `-h agent`, worker/worker-lite, Main `worker_<tool>` | **2** (+1 `pub mod` if new file; +3 only if new `WorkerRule`) | **Met.** CLI (`WorkspaceCommand` flattened at `src/main.rs:976`), local MCP, ACP, worker/worker-lite, `-h agent`, Main `worker_*` proxies & `MAIN_DIRECTIVE` all derive from `workspace_tools!`. |
| **Agent tool** (`agent_tools!`) | Central `AgentToolDescriptor` registry (S6; no numeric §4 cap) | **5** (module, `tools/mod.rs`, `descriptor.rs`, `acp/callbacks.rs`, `mcp.rs`) | **Partial.** Discovery, schemas, ACP canonicalization, permission class, and worker filtering are registry-driven; runtime offer gating and execution dispatch remain manual in `acp/callbacks.rs`, `acp/mod.rs`, and `mcp.rs`. |
| **Server op** (`crates/server/src/ops/`) | **1** `ServerOpDescriptor` (schema + prevalidate + execute + mandatory approval policy); CLI ↔ Main shared ops | **3–4** (schema+executor, optional `ops/policy.rs`, `ops/catalog.rs`, optional prevalidation) | **Partial (reduced S7 scope).** Mandatory fail-closed `ApprovalPolicy` and surface/schema/read-only/mode metadata are unified in `server_ops!`, but `execute` dispatch (`main_agent/tools.rs:908`, `admin/agent/tools.rs:227`) and prevalidation (`main_agent/tools.rs:1102`, `admin/agent/helpers.rs:68`) stay external. **CLI ↔ Main Agent shared operation objects (§4 item 5) not implemented** (`src/` has 0 `server::ops` imports). |
| **Backend** (`register_backends!`) | Provider impl + **1** catalog entry (+ `AccountFamily` if accounts); **0** UI edits | **3** core (provider file, `backends/mod.rs`, `backends/catalog.rs`); **+2–3** for legacy order/UI badge/Lua hint; **+3** if new account family | **Nearly met** (down from 24+ to 3 core). Remaining small leaks: `backends/selection.rs` (`cap_ids`, `agent_help_ids`, alias rules), `tools/roles.rs` (Codex/OpenCode special cases), `nvim/picker/preview.lua:83,88`, `nvim_bridge/admin.rs:644-664`, and Codex ACP quirks. |
| **Account family** (`register_account_families!`) | **1** `AccountFamily` impl + registration (S11 target: 23–31 → 2–3) | **3** (`families/<name>.rs`, `families/mod.rs`, `family.rs`; +1 in `backends/catalog.rs` to bind a backend) | **Met.** Zero edits in `src/account_cli.rs`, `crates/server/`, or `telegram/`. Only 1 minor UI badge leftover in `nvim_bridge/admin.rs:647-664`. |
| **Setting** (`SETTINGS_DESCRIPTORS`) | Single schema driving Admin HTTP, Neovim, Telegram `/settings`, docs (S9) | **2** core (`settings.rs`, `settings/schema.rs` descriptor + `effective_json_value`); **0** for Telegram & Neovim live RPC; **+1** `AdminApi`; **+1** Neovim fallback; **+2** REPL `/settings` | **Mostly met.** Telegram `/settings` and `nvim_bridge/settings.rs` are fully schema-driven. Remaining gaps: `effective_json_value` key match (`schema.rs:1038`), `main_api.rs:542` `AdminApi` patch match, REPL `/settings` (`local_cmds.rs`, `slash.rs:67`), `settings_model.lua` fallback, and separate `ServerSettings` (`server_settings.rs:26,40`). |
| **Main event kind** (`main_events!`) | Typed `MainEvent` enum + `Unknown` fallback in `harness-wire` (S10) | **2–4** (`harness-wire/src/main_events.rs`, `server/src/main_agent/mod.rs`, optional `client/src/main_client.rs`, optional `nvim_bridge/orchestrator.rs`; 0 Lua) | **Met** for wire typing and generic `AdminAgent` forwarding. Minor pre-decode string checks in `main_agent/mod.rs:992-1013`; forwarder re-encodes via `from_parts`, so new fields on forwarded kinds must be added to the payload struct. |
| **Public wire DTO field** (`harness-wire`) | **1** Rust DTO edit in `harness-wire`; server & Rust client share the type | **1** DTO edit (+ server constructor) for migrated types (`TokenView`, `FleetAlert`, `MainEvent*`); **2–3** for unmigrated Admin HTTP DTOs | **Partial (pilot only).** `TokenView`, `FleetAlert`, and `MainEvent*` hit the 1-edit target (`AdminToken = TokenView`). **14 Admin HTTP structs** remain duplicated in `crates/client/src/admin_http.rs:128-544` with hand-built `json!` on the server. Client enums also lack `#[serde(other)] Unknown` forward-compat (S3 follow-up). |
| **Registry-backed prompt text** (S7b) | Dynamic templates filled from registries; drift fails tests | **0** when extending an existing registry; **1** for a new dynamic template + parity test | **Mostly met.** `MAIN_DIRECTIVE`, `ADMIN_SYSTEM_DIRECTIVE`, `PROJECT_MANAGER_DIRECTIVE`, `roles.rs`, `workflow-core` params, `agent_help.rs`, and MCP action enums derive from registries. Minor static substrings remain (`MAIN_DIRECTIVE` role list, `subagent/args.rs` & `jobs.rs` action hints). |

---

## 2. Per-Kind Edit-Site Traces & Parity / Freeze Tests

### 2.1 Workspace Tool (`workspace_tools!`)
- **Ordered edit sites:**
  1. `crates/harness-core/src/tools/<tool>.rs` (+ `pub mod <tool>;` in `crates/harness-core/src/tools/mod.rs` if new file): define `<Tool>Args` (`#[derive(clap::Args, Deserialize, Serialize, JsonSchema)]`, `#[serde(deny_unknown_fields)]`) and executor (`run_<tool>`).
  2. `crates/harness-core/src/tools/workspace.rs:600-676` (`workspace_inventory!` → `workspace_tools!`): add one descriptor row (`name`, `aliases`, `about`, `summary`, `output`, `access`, `group`, `surfaces`, `worker_rule`, `project_remote`, `bind`, optional `normalize`/`validate`).
  - *Auto-derived (0 edits):* `WorkspaceCommand` flattened into `src/main.rs:976`, `CORE_WORKSPACE_TOOLS`, `WORKSPACE_TOOL_DESCRIPTORS`, `toolset.rs` groups, local MCP schemas, `harness-agent` ACP canonicalization & `permission_class`, `worker`/`worker-lite` advertised tools & `policy_gate::worker_rule_for`, `server` `worker_<tool>` proxies & `MAIN_DIRECTIVE`, `src/agent_help.rs`.
- **Parity / freeze tests:** `crates/harness-core/src/tools/workspace/tests.rs` (`remote_specs_are_gated_by_surface_opt_in_and_access`, `remote_inventory_uses_unique_static_names`), `crates/harness-agent/src/tools/mod.rs:175` (`agent_inventory_preserves_names_order_and_schema_surfaces`), `crates/worker/src/fleet/worker/tests.rs:3608-3745`, `crates/server/src/ops/tests.rs:31,1176` (`FROZEN_WORKER_PROXIES` + overlap guard), `src/agent_help.rs:430` (`documented_workspace_tools_match_surfaces_and_parse`).

### 2.2 Agent Tool (`agent_tools!`)
- **Ordered edit sites:**
  1. `crates/harness-agent/src/tools/<tool>.rs`: `pub const <TOOL>_TOOL`, `schema() -> Value`, `run_<tool>`.
  2. `crates/harness-agent/src/tools/mod.rs`: `pub mod`/`pub use` (and `execute_tool_with_allowed` at `:132` if default tool).
  3. `crates/harness-agent/src/tools/descriptor.rs:22-35,85-103`: `AgentOffer` variant (if new offer condition) + `agent_tools!` row (`default` or `extra`).
  4. `crates/harness-agent/src/acp/callbacks.rs:329-331,1651-1675`: offer gating and `handle_extra_tool` dispatch.
  5. `crates/harness-agent/src/mcp.rs:162-184`: stdio MCP `tools/call` dispatch (for session-scoped extras).
- **Parity / freeze tests:** `crates/harness-agent/src/tools/mod.rs:175` (`agent_inventory_preserves_names_order_and_schema_surfaces`), `crates/harness-agent/src/tools/schemas.rs:62` (`migrated_schemas_match_original_mcp_contracts` vs `schema_parity.json`), `crates/harness-agent/src/acp/tests/descriptor_offers.rs`, `crates/harness-agent/src/acp/permission_class.rs:1024-1053`, `crates/worker/src/fleet/worker/tests.rs:3670`.

### 2.3 Server Operation (`crates/server/src/ops/`)
- **Ordered edit sites:**
  1. `crates/server/src/main_agent/tools.rs:908` (or `admin/tools.rs` + `admin/agent/tools.rs:227`): schema fn + executor `match name` arm.
  2. `crates/server/src/ops/policy.rs:121+`: `read_only`, `approval`, `auto_safe` classifier fns (if existing helpers do not apply).
  3. `crates/server/src/ops/catalog.rs:73+`: one entry in `server_ops!` (no `Default` on `ServerOpDescriptor`; optional `INTENTIONAL_AGENT_TOOL_OVERLAPS` at `:25`).
  4. `crates/server/src/main_agent/tools.rs:1102` (`prevalidate_tool_call`) or `crates/server/src/admin/agent/helpers.rs:68` (`validate_admin_tool_args`) if pre-approval validation is needed.
- **Parity / freeze tests:** `crates/server/src/ops/tests.rs` (`catalog_validates_and_every_op_has_surface_and_nonempty_schema`, `profile_names_parity` / `FROZEN_MAIN_STATIC`, `schemas_json_parity`, `read_only_classification_parity`, `approval_classification_parity`, `main_approval_mode_parity_and_default_auto_all_coverage`, `acp_canonical_name_recognition_parity`, `validation_rejects_collisions_and_invalid_descriptors`, `schema_action_enums_and_descriptions_match_registries`), `crates/server/src/main_agent/mod.rs:2877`, `crates/server/src/admin/agent.rs:100`.

### 2.4 Backend (`register_backends!`)
- **Ordered edit sites:**
  1. `crates/harness-agent/src/backends/<name>.rs`: `BackendProvider` impl + `pub static <NAME>_BACKEND`.
  2. `crates/harness-agent/src/backends/mod.rs`: `pub mod <name>;`.
  3. `crates/harness-agent/src/backends/catalog.rs:42-50`: one row in `register_backends!`.
  - *Auto-derived (0 edits):* `BackendPreset` enum, `config.rs:110` `resolve_backend_command`, CLI `--backend` parsing (`src/main.rs:88`), `serve_cli`, worker probe, settings options, Telegram pickers, subagent schema & dry-run.
  - *Optional / leftover edits:* `backends/selection.rs:40-67` (`cap_ids`, `agent_help_ids`), `client/src/nvim_bridge/admin.rs:647-664` (quota badge), `client/nvim/picker/preview.lua:83,88` (hint string); +3 account family sites if adding accounts.
- **Parity / freeze tests:** `crates/harness-agent/src/backends/catalog.rs:145,185` (`backend_orders_and_default`, `aliases_and_role_ids_match_without_cross_provider_collisions`), `crates/harness-agent/src/backends/selection.rs:151,179` (`settings_and_cap_aliases_match_legacy_grammar`, `choices_keep_legacy_display_order`), `src/agent_help.rs:574` (`documented_backends_and_codex_metadata_match_registries`).

### 2.5 Account Family (`register_account_families!`)
- **Ordered edit sites:**
  1. `crates/harness-agent/src/accounts/families/<name>.rs`: `AccountFamily` impl + `AccountFamilySpec` + `pub static <NAME>_FAMILY`.
  2. `crates/harness-agent/src/accounts/families/mod.rs`: `mod <name>; pub use <name>::<NAME>_FAMILY;`.
  3. `crates/harness-agent/src/accounts/family.rs:167-171`: one row in `register_account_families!` (+ link via `Some(AccountBackend::Variant)` in `backends/catalog.rs`).
  - *Auto-derived (0 edits):* `AccountBackend` enum, DB codec, isolation/env removal, status check, quota reader, `src/account_cli.rs`, `crates/server/src/telegram/accounts.rs`, Admin HTTP account views.
- **Parity / freeze tests:** `crates/harness-agent/src/accounts/family.rs:332`, `crates/harness-agent/src/accounts/tests.rs:3730-3796,4282-4290,4775`, `crates/harness-agent/src/backends/selection.rs:215-231`, `crates/server/src/telegram/accounts.rs:1283-1298`.

### 2.6 Setting (`SETTINGS_DESCRIPTORS`)
- **Ordered edit sites:**
  1. `crates/harness-agent/src/settings.rs`: add field + default on `HarnessSettings`.
  2. `crates/harness-agent/src/settings/schema.rs:188,1038`: add `SettingDescriptor` in `SETTINGS_DESCRIPTORS` and match arm in `effective_json_value` (if user-facing).
  3. Surface-specific extras (only if exposed on those surfaces):
     - Telegram `/settings` & `nvim_bridge/settings.rs`: **0** edits.
     - `AdminApi`: `crates/server/src/admin/main_api.rs:502,542` (`config_view` + `apply_config_patch`).
     - Neovim pre-RPC fallback: `crates/client/nvim/dashboard/settings_model.lua:27-50`.
     - REPL `/settings`: `crates/client/src/repl/local_cmds.rs:12-215` + `crates/repl-core/src/slash.rs:67`.
     - UI-only setting (like `show_thoughts`): `schema.rs`, `nvim_bridge/{helpers,actor,runtime}.rs`, `settings_model.lua` + `settings.lua`.
- **Parity / freeze tests:** `crates/harness-agent/src/settings/schema.rs:1168,1264,1369,1426`, `crates/server/src/admin/main_api.rs:759` (`config_patch_matches_admin_api_schema_descriptors`), `crates/client/nvim/tests/run.lua:2966-3137`.

### 2.7 Main Event Kind (`crates/harness-wire/src/main_events.rs`)
- **Ordered edit sites:**
  1. `crates/harness-wire/src/main_events.rs:571-600`: payload struct (`#[serde(default)]`) + 1 row in `main_events!`.
  2. `crates/server/src/main_agent/mod.rs`: `hub.publish(MainEventBody::...)` (or `FleetEvent` branch in `spawn_forwarders` at `:1042`; `AdminAgent` events forward generically at `:1012`).
  3. `crates/client/src/main_client.rs:188-275`: `MainEvent` variant + `parse_main_event` arm (if surfaced to client UI).
  4. `crates/client/src/nvim_bridge/orchestrator.rs`: bridge arm (if surfaced to Neovim; 0 Lua sites for raw `main/event`).
- **Parity / freeze tests:** `crates/harness-wire/tests/main_event_fixtures.rs` (`frozen_payloads_round_trip`), `crates/server/src/main_agent/event_tests.rs:207,312,411,449`, `crates/client/src/main_client.rs:802`.

### 2.8 Public Wire DTO Field (`crates/harness-wire/src/`)
- **Currently in `harness-wire`:** `tokens.rs` (`TokenView`, `Role`, `AdminLevel`, `TokenScope`, `TokenSource`, `TokenStatus`), `fleet_alert.rs` (`FleetAlert`), `main_events.rs` (`MainEventFrame`, `MainEventBody`, 25+ payload structs).
- **Ordered edit sites (migrated DTO, e.g. `TokenView`):**
  1. `crates/harness-wire/src/tokens.rs:183`: add field with `#[serde(default)]`.
  2. `crates/server/src/fleet/tokens/`: populate field in constructor.
  - *Auto-derived (0 edits):* `crates/client/src/admin_http.rs:205` (`pub type AdminToken = harness_wire::tokens::TokenView`). Optional +1 in `nvim_bridge/tab_methods.rs:799` if rendered.
- **Parity / freeze tests:** `crates/harness-wire/tests/token_fixtures.rs:49,84,115,204`, `crates/server/src/admin/api/audit_helper_tests.rs:401,756+`.

### 2.9 Registry-Backed Prompt Text (S7b)
- **Pattern:** `LazyLock<String>` or render functions pulling live tool/op/backend/role/action lists from `crate::ops`, `WORKSPACE_TOOL_DESCRIPTORS`, `SUBAGENT_ROLES`, `SubagentAction::ALL`, and S8 backend catalog (`main_agent/mod.rs:118`, `admin/agent.rs:81`, `telegram/project_route.rs:128`, `tools/roles.rs:587`, `src/agent_help.rs:60`; `workflow-core/src/direct.rs:88` uses caller-injected `OrchestrationPromptParams` to preserve zero internal dependencies).
- **Parity / freeze tests:** `main_agent/mod.rs:2877,2894`, `admin/agent.rs:100`, `telegram/project_route.rs:500,561`, `harness-agent/src/tools/subagent/tests.rs:268`, `server/src/ops/tests.rs:1273`, `src/agent_help.rs:404,430,574,718`.

---

## 3. Remaining Hard-Coded Matches Not Yet Covered by Registries

Recommendations: **fix now** (small drift/bug risk, cheap patch), **follow-up** (valuable consolidation in a dedicated follow-up task), **leave** (intentional boundary/policy or domain-specific behavior).

| Kind | Location (`file:line`) | What is hard-coded | Recommendation | Rationale |
|---|---|---|---|---|
| **Backend** | `crates/client/nvim/picker/preview.lua:83,88` | `<C-b> to switch: agy / claude / opencode / codex` hint text | **fix now** | Directly violates §4 ("no UI list edits") and §5.9; trivial to format from bridge catalog list. |
| **Backend / Account** | `crates/client/src/nvim_bridge/admin.rs:644-664` | Hard-coded badge map (`C`/`A`/`CX`/`DS`) & display order `["C", "A", "CX", "DS"]` | **follow-up** | Add `badge: &'static str` (or UI metadata) to `AccountFamilySpec` / `BackendProvider` so new families render automatically. |
| **Backend** | `crates/harness-agent/src/backends/selection.rs:41-47,55-63` | Manual `cap_ids()` and `agent_help_ids()` preset arrays | **follow-up** | Derive from `register_backends!` metadata (e.g. display order / flags) so adding a backend never misses session caps or `-h agent`. |
| **Backend** | `crates/harness-agent/src/backends/selection.rs:15,29` | Legacy alias exceptions (`Agy\|Claude`, `Agy\|OpenCode`) | **leave** | Intentional backward-compat grammar constraints pinned by `settings_and_cap_aliases_match_legacy_grammar`. |
| **Backend** | `crates/harness-agent/src/tools/roles.rs:111-120` | Special-cases `BackendPreset::Codex` (`chatgpt@acct`) and `BackendPreset::OpenCode` (no accounts) | **follow-up** | Replace `OpenCode` check with `account_family(preset).is_none()` and generalize family-label→backend lookup via catalog. |
| **Backend** | `crates/harness-agent/src/acp/mod.rs:989,1816,2352-2361`; `settings.rs:378` | Codex-specific `session/set_mode`, skip native plan mode, bwrap confinement, no pool reuse, default `session_cap = 1` | **follow-up** | Move into `BackendCapabilities` struct on `BackendProvider` once a second confined/non-pooled backend appears; safe to keep explicit until then. |
| **Backend** | `src/main.rs:85-95` | CLI parser attaches aliases only for `BackendPreset::Codex` | **follow-up** | Generalize to attach `provider.aliases()` for every `cli_ids()` entry (preserving collision checks). |
| **Wire DTO** | `crates/client/src/admin_http.rs:128-544` (14 structs) & `crates/server/src/admin/api/audit.rs:505,586`, `main_api.rs:504` | `AdminWorker`, `AdminApproval`, `AdminRecording`, `CreateTokenRequest`/`Response`, `AdminConnection`, `AdminAuditRecord`, `AdminProvision`, `AdminAccountUsage` (+ windows/buckets), `AdminPairing`, `AdminMainConfig` (+ TTL), `AdminSchedule` duplicated on client; hand-built `json!` on server | **follow-up** | Biggest remaining §4 gap. Migrate DTOs incrementally into `crates/harness-wire` with fixture tests (starting with `CreateTokenRequest`, `AdminWorker`, `AdminMainConfig`). |
| **Wire DTO** | `crates/harness-wire/src/tokens.rs` enums (`Role`, `AdminLevel`, `TokenStatus`, `TokenSource`) | No `#[serde(other)] Unknown` fallback for forward-compat decoding on older clients | **follow-up** | Documented S3 follow-up: unknown enum values from a newer server fail `list_tokens`. |
| **Server Op** | `crates/server/src/main_agent/tools.rs:908,1102`; `admin/agent/tools.rs:139,152,227-229,266,330`; `admin/agent/helpers.rs:68-99` | Imperative `match name` execution dispatch and pre-approval arg validation outside `ServerOpDescriptor` | **follow-up** | Intentionally deferred by S7 §7 sign-off; folding `prevalidate` + `execute` pointers into `ServerOpDescriptor` would hit §4's 1-site target. |
| **Server Op / CLI** | `src/` vs `crates/server/src/ops/` | Zero shared operation objects between CLI subcommands (`account`, `skills`, `sessions`, `bug`) and Main Agent ops | **follow-up** | §4 item 5 deferred; requires extracting policy-parameterized operation handlers into `harness-agent` / `harness-core` (since `src/` depends on `server`, not vice versa). |
| **Agent Tool** | `crates/harness-agent/src/acp/callbacks.rs:329-331,503,1584,1651-1675`; `acp/mod.rs:703-721,1151-1278`; `mcp.rs:162-184` | Manual `if name == ...` dispatch and offer wiring for `inbox`, `telegram_reply`, `knowledge`, `skill_read`, `web_*`, `browser`, `scope_request`, `container_run` | **follow-up** | Descriptor covers discovery/schema/permission class; unifying session-resource dispatch needs a typed `AgentCallCtx` trait object. |
| **Workspace Tool** | `crates/harness-core/src/tools/workspace.rs:48-69`; `server/src/fleet/server/worker_target.rs:307-334`; `worker/src/fleet/worker/{policy_gate.rs:312-409,scoped_tool.rs:96-202,exec.rs:13}` | `WorkerRule` (`ReadPath`, `Traverse`, `EditPath`, `Shell`) security/lease/path-extraction switches | **leave** | Intentional §5.5 design: security enforcement (lease kind, capability bit, path extraction, timeout clamping) stays explicit in the enforcing component rather than generic metadata. |
| **Setting** | `crates/harness-agent/src/settings/schema.rs:1038-1073`; `crates/server/src/admin/main_api.rs:502-551` | Key-string `match` in `effective_json_value` and `apply_config_patch` (`AdminApi`) | **follow-up** | Adding getter/setter function pointers to `SettingDescriptor` removes both matches (protected by tests today). |
| **Setting** | `crates/client/src/repl/local_cmds.rs:12-215`; `crates/repl-core/src/slash.rs:67` (`SETTINGS_WORDS`) | Hard-coded REPL `/settings` print/match logic and completion word list | **follow-up** | Derive `/settings` list, completion, and parsing from `SETTINGS_DESCRIPTORS` (`SettingSurface::Cli`). |
| **Setting** | `crates/client/nvim/dashboard/settings_model.lua:27-50` & `settings.lua:21` | `M.FALLBACK_SCHEMA` mirrors 11 Neovim setting descriptors for pre-RPC render | **leave** | Intentional pre-RPC paint fallback (backend/reasoning options already defer to live RPC; no `rev` so read-only until `settings/get` arrives). |
| **Setting** | `crates/server/src/server_settings.rs:26-58` | `ServerSettings` (9 server-only fields + `telegram`) uses its own `FIELDS` table separate from `SETTINGS_DESCRIPTORS` | **leave** | Distinct persistence file (`server` `settings.json` vs user `HarnessSettings`) and server-only security invariants (`SecurityProfile` floors). |
| **Main Event** | `crates/server/src/main_agent/mod.rs:992-1013` | `match kind.as_str()` inspects `"agent"`, `"tool"`, `"turn_done"` on raw `ev.payload` before `MainEventBody::from_parts` | **follow-up** | Decode `MainEventBody::from_parts` once first, then match typed variants to eliminate duplicate string checks. |
| **Prompt (S7b)** | `crates/server/src/main_agent/mod.rs:131-132` | `MAIN_DIRECTIVE` hard-codes role names (`fast`, `designer`, `coder`, `advisor`, `research`) and `worker_read` example | **fix now** | Interpolate `SUBAGENT_ROLES` and first `worker_tools` entry so role additions propagate automatically. |
| **Prompt (S7b)** | `crates/harness-agent/src/tools/subagent/args.rs:114,159`; `jobs.rs:496` | Action-name substrings (`'status', 'wait', 'cancel', or 'message'`, `'grant' or 'deny'`) in field docs and escalation hint | **leave** | Narrow subset hints tied to specific parameters/flows; `SubagentAction::ALL` already drives enum & top-level action docs. |
| **Prompt (S7b)** | `crates/workflow-core/src/direct.rs:22` | Static `ORCHESTRATION_INSTRUCTIONS` fallback const | **leave** | Required by `workflow-core`'s zero-internal-dependency invariant; server injects live `OrchestrationPromptParams`. |

---

## 4. Top Follow-Up Priorities

1. **Quick drift fixes (`fix now`):**
   - Replace hard-coded backend hint list in `crates/client/nvim/picker/preview.lua:83,88` with bridge-provided backend IDs.
   - Interpolate `SUBAGENT_ROLES` into `MAIN_DIRECTIVE` (`crates/server/src/main_agent/mod.rs:131-132`).
2. **Highest-leverage §4 follow-ups:**
   - Migrate the remaining **14 Admin HTTP DTOs** from `crates/client/src/admin_http.rs:128-544` + server `json!` builders into `crates/harness-wire` (and add `#[serde(other)] Unknown` to wire enums).
   - Unify `ServerOpDescriptor` execution/prevalidation (`crates/server/src/ops/`) and design shared CLI ↔ Main Agent operation handlers (e.g. `account`).
   - Drive REPL `/settings` (`local_cmds.rs`, `repl-core/src/slash.rs:67`) and `AdminApi` patch/getter (`schema.rs:1038`, `main_api.rs:542`) directly from `SETTINGS_DESCRIPTORS`.
   - Remove remaining backend/family ordering & badge lists (`backends/selection.rs:41-63`, `tools/roles.rs:111-120`, `nvim_bridge/admin.rs:644-664`).
