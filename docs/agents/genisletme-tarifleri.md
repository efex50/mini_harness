# Genişletme Tarifleri

> Ana kurallar: [`AGENTS.md`](../../AGENTS.md) · Parça kuralları: [agents-md-kurallari.md](agents-md-kurallari.md) · Kapsam denetimi: [`docs/research/s13-coverage-audit.md`](../research/s13-coverage-audit.md)


Her yeni yetenek önce tekil kayıt tablosuna eklenir; yüzeyler (CLI, MCP, ACP, Main/Admin Agent, Telegram, Neovim, `-h agent`) buradan türetilir. Kayıt üyeliği tek başına yetki vermez (§3 güvenlik değişmezleri korunur). Ayrıntılı kapsama denetimi: `docs/research/s13-coverage-audit.md`.

## 1 Çalışma Alanı Aracı (`workspace_tools!`)
1. `crates/harness-core/src/tools/<tool>.rs` (+ yeni dosyaysa `tools/mod.rs` `pub mod`): `#[derive(clap::Args, Deserialize, Serialize, JsonSchema)]` + `#[serde(deny_unknown_fields)]` argüman struct'ı ve yürütücü fonksiyon (`run_<tool>`).
2. `crates/harness-core/src/tools/workspace.rs` (`workspace_inventory!` → `workspace_tools!`): satır ekle — `Variant(Args [, cli: CliArgs => from_cli]) => { name, aliases, about, summary, output, access, group, surfaces: [Cli, LocalMcp, Acp, FleetWorker], worker_rule: Some(WorkerRule::...), project_remote: bool, bind: ... }`. Yeni `WorkerRule` gerekmiyorsa CLI (`WorkspaceCommand`), local MCP, ACP, worker/worker-lite, `-h agent` ve Main `worker_<tool>` otomatik türetilir.
- **Testler:** `harness-core/src/tools/workspace/tests.rs` (`remote_inventory_uses_unique_static_names`), `harness-agent/src/tools/mod.rs` (`agent_inventory_preserves_names_order_and_schema_surfaces`), `worker/src/fleet/worker/tests.rs`, `server/src/ops/tests.rs` (`FROZEN_WORKER_PROXIES`), `src/agent_help.rs` (`documented_workspace_tools_match_surfaces_and_parse`).
- **Dokümanlar:** `crates/harness-core/{API,ARCHITECTURE}.md` (+ `project_remote: true` ise `crates/server/src/ops/ARCH.md`).

## 2 Ajan Aracı (`agent_tools!`)
1. `crates/harness-agent/src/tools/<tool>.rs`: `pub const <TOOL>_TOOL`, `schema() -> Value`, `run_<tool>(...)`.
2. `crates/harness-agent/src/tools/mod.rs`: `pub mod` / `pub use` (varsayılan araçsa `execute_tool_with_allowed` dalı).
3. `crates/harness-agent/src/tools/descriptor.rs` (`agent_tools!`): `default { "name" => (Access, schema), }` veya `extra { TOOL_CONST => (AgentOffer::..., plan_allowed, schema), }` (+ gerekiyorsa yeni `AgentOffer` varyantı).
4. `crates/harness-agent/src/acp/callbacks.rs` (`handle_extra_tool`) ve oturum-bağımlı ek araçsa `crates/harness-agent/src/mcp.rs` (`tools/call`): çalışma zamanı dağıtım/teklif bağlantısı.
- **Testler:** `harness-agent/src/tools/mod.rs` (`agent_inventory_preserves_names_order_and_schema_surfaces`), `tools/schemas.rs` (`schema_parity.json`), `acp/tests/descriptor_offers.rs`, `acp/permission_class.rs`, `worker/src/fleet/worker/tests.rs`.
- **Dokümanlar:** `crates/harness-agent/{API,ARCHITECTURE}.md`.

## 3 Sunucu Operasyonu (`server_ops!`)
1. `crates/server/src/main_agent/tools.rs` (veya `admin/tools.rs` + `admin/agent/tools.rs`): şema fonksiyonu ve `match name` yürütücü dalı.
2. `crates/server/src/ops/policy.rs`: mevcut sınıflandırıcılar yetmiyorsa `read_only` / `approval` / `auto_safe` fonksiyonları.
3. `crates/server/src/ops/catalog.rs` (`server_ops!`): `{ id: "server.<name>", name, surfaces: &[SurfaceExposure { surface, condition, schema }], admin_base, is_main_orchestration, read_only, approval, auto_safe, auto_mode }` (`Default` yok — eksik politika derlenmez; `worker_` öneki yasaktır).
4. Ön-doğrulama gerekiyorsa `main_agent/tools.rs` (`prevalidate_tool_call`) veya `admin/agent/helpers.rs` (`validate_admin_tool_args`).
- **Testler:** `crates/server/src/ops/tests.rs` (`catalog_validates_...`, `profile_names_parity`/`FROZEN_MAIN_STATIC`, `schemas_json_parity`, `read_only_classification_parity`, `approval_classification_parity`, `main_approval_mode_parity_and_default_auto_all_coverage`, `schema_action_enums_and_descriptions_match_registries`), `main_agent/mod.rs` ve `admin/agent.rs` direktif parite testleri.
- **Dokümanlar:** `crates/server/src/ops/ARCH.md`, `crates/server/{API,ARCHITECTURE}.md`.

## 4 Backend (`register_backends!`)
1. `crates/harness-agent/src/backends/<name>.rs`: `BackendProvider` impl + `pub static <NAME>_BACKEND`.
2. `crates/harness-agent/src/backends/mod.rs`: `pub mod <name>;`.
3. `crates/harness-agent/src/backends/catalog.rs` (`register_backends!`): `Variant => (<mod>::<NAME>_BACKEND, Role::Primary(rank) | Role::Adapter(Primary), picker, family)`. (Ayrıca geçici olarak `backends/selection.rs` `cap_ids`/`agent_help_ids`, `client/src/nvim_bridge/admin.rs` rozet haritası ve `client/nvim/picker/preview.lua` ipucu listesini kontrol et.)
- **Testler:** `harness-agent/src/backends/catalog.rs` (`backend_orders_and_default`, `aliases_and_role_ids_match_...`), `backends/selection.rs` (`settings_and_cap_aliases_...`, `choices_keep_legacy_display_order`), `src/agent_help.rs` (`documented_backends_and_codex_metadata_match_registries`).
- **Dokümanlar:** `crates/harness-agent/{API,ARCHITECTURE}.md`, `architecture.md`.

## 5 Hesap Ailesi (`register_account_families!`)
1. `crates/harness-agent/src/accounts/families/<name>.rs`: `AccountFamily` impl + `AccountFamilySpec` + `pub static <NAME>_FAMILY`.
2. `crates/harness-agent/src/accounts/families/mod.rs`: `mod <name>; pub use <name>::<NAME>_FAMILY;`.
3. `crates/harness-agent/src/accounts/family.rs` (`register_account_families!`): `Variant => families::<NAME>_FAMILY` (+ backend bağlantısı için `backends/catalog.rs` içinde `Some(AccountBackend::Variant)`; `src/account_cli.rs` ve `server/telegram` ek düzenleme gerektirmez).
- **Testler:** `harness-agent/src/accounts/family.rs`, `accounts/tests.rs` (S11 freeze/sözleşme testleri), `backends/selection.rs` (`telegram_account_family`, `remote_account_families`), `server/src/telegram/accounts.rs`.
- **Dokümanlar:** `crates/harness-agent/src/accounts/ARCH.md`, `crates/harness-agent/API.md`.

## 6 Ayar (`SETTINGS_DESCRIPTORS`)
1. `crates/harness-agent/src/settings.rs`: `HarnessSettings` alanı ve varsayılanı.
2. `crates/harness-agent/src/settings/schema.rs`: `SETTINGS_DESCRIPTORS` içine `SettingDescriptor` satırı (`editable_surfaces`, `human_only`, `applies`, `reset`) ve kullanıcıya dönükse `effective_json_value` dalı. Telegram `/settings` ve `nvim_bridge/settings.rs` otomatik türetilir.
3. Yüzeye göre ek yerler: `AdminApi` ise `crates/server/src/admin/main_api.rs` (`config_view` + `apply_config_patch`); Neovim önyükleme yedeği için `crates/client/nvim/dashboard/settings_model.lua` (`M.FALLBACK_SCHEMA`); REPL `/settings` için `client/src/repl/local_cmds.rs` + `repl-core/src/slash.rs` (`SETTINGS_WORDS`).
- **Testler:** `harness-agent/src/settings/schema.rs` (`every_harness_settings_field_has_a_unique_descriptor`, `surface_inventories_and_defaults_are_frozen`, `validation_and_reset_semantics_per_surface`), `server/src/admin/main_api.rs` (`config_patch_matches_admin_api_schema_descriptors`), Neovim için `crates/client/nvim/tests/run.lua`.
- **Dokümanlar:** `crates/harness-agent/API.md` (+ etkilenen yüzey `ARCH.md`).

## 7 Main Event Türü (`main_events!`)
1. `crates/harness-wire/src/main_events.rs`: `#[serde(default)]` payload struct + `main_events!` satırı (`Variant => ("kind_name", PayloadStruct)`).
2. `crates/server/src/main_agent/mod.rs`: `hub.publish(MainEventBody::Variant(...))` (veya `FleetEvent` ise `spawn_forwarders`; `AdminAgent` olayları `from_parts` ile jenerik iletilir — iletilen alanlar struct'ta tanımlı olmalıdır).
3. İstemcide gösterilecekse `crates/client/src/main_client.rs` (`MainEvent` + `parse_main_event`) ve `crates/client/src/nvim_bridge/orchestrator.rs`.
- **Testler:** `crates/harness-wire/tests/main_event_fixtures.rs` (`frozen_payloads_round_trip`), `crates/server/src/main_agent/event_tests.rs` (`typed_hub_payloads_match_frozen_json`, `forwarder_passes_every_admin_kind_through_unchanged`, `main_hub_never_subscribes_admin_events_tx`), `crates/client/src/main_client.rs`.
- **Dokümanlar:** `crates/harness-wire/API.md`, `crates/server/src/main_agent/ARCH.md`.

## 8 Wire DTO Alanı (`harness-wire`)
1. `crates/harness-wire/src/<mod>.rs` (örn. `tokens.rs` `TokenView`, `fleet_alert.rs` `FleetAlert`): alanı `#[serde(default)]` (opsiyonelse `skip_serializing_if`) ile ekle; `worker-lite` bağımlılık grafiğine `harness-wire` sokma.
2. `crates/server/` içindeki kurucuda alanı doldur (`crates/client/src/admin_http.rs` paylaşılan tipi doğrudan çözümler; yalnızca yeni UI gösterimi için `nvim_bridge/` güncellenir).
- **Testler:** `crates/harness-wire/tests/token_fixtures.rs` (`managed_view`, `cli_view`, `full_view`, `LEGACY_JSON`), `crates/server/src/admin/api/audit_helper_tests.rs` (`sanitize_fleet_alert_*`).
- **Dokümanlar:** `crates/harness-wire/API.md`.

## 9 Kayıttan Üretilen Prompt Metni (S7b)
- Araç/operasyon/backend/aksiyon listelerini prompt metnine **asla elle yazma**; `ops::profile_tool_names`, `main_tool_names`, `WORKSPACE_TOOL_DESCRIPTORS`, `SUBAGENT_ROLES`, `SubagentAction::ALL` veya S8 katalog yardımcılarından `LazyLock`/render fonksiyonuyla üret (`workflow-core` sıfır iç bağımlılık kuralı nedeniyle `OrchestrationPromptParams` / `DesignPromptConfig` ile dışarıdan alır).
- **Testler:** `server/src/main_agent/mod.rs` (`main_directive_lists_exactly_the_main_profile_tools`), `server/src/admin/agent.rs` (`admin_directive_lists_exactly_the_active_mcp_profile_tools`), `server/src/telegram/project_route.rs` (`project_manager_directive_has_registry_parity_and_data_envelope`), `harness-agent/src/tools/subagent/tests.rs`, `src/agent_help.rs`.
- **Dokümanlar:** Etkilenen modülün `ARCH.md` dosyası.

## 10 Ortak Doğrulama & Doküman Kapıları
- Her genişletmeden sonra §5 kapılarını çalıştır (`cargo fmt --check`, `cargo check --workspace --all-targets`, `cargo check -p worker --no-default-features`, `cargo check -p worker-lite`, ilgili `cargo test -p ...`, Lua dokunulduysa `crates/client/nvim/tests/run.lua`) ve `mini_harness docs check` ile `<!-- synced_at: <sha> -->` bayatlığını doğrula.
