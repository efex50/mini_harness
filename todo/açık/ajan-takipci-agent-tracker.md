# Canlı Ajan Takipçisi (Agent Tracker)

- **Durum:** açık
- **Tarih:** 2026-12-22

## Bağlam

Çok ajanlı orkestrasyon sırasında (`Main Agent → Handoff / Middle Manager → subagents`) hangi ajanın hangi hesap/model/backend ile çalıştığı, o an hangi araç/adımda olduğu, ne kadar süredir aktif kaldığı ve sessizce takılıp takılmadığı tek bir canlı ağaç görünümünde izlenememektedir.

İlgili hata / talep kaydı: `bug_f50d41b3dc4d`.

> **Kapsam notu:** Tarayıcı tabanlı Web UI projeden kaldırılmıştır; bu iş yalnızca MCP, Telegram ve Neovim Admin TUI / Admin API yüzeylerini kapsar (Web UI kapsam dışıdır).

## Hedeflenen Kapsam

### 1. Ebeveyn → Çocuk Ajan Ağacı
- `Main Agent` → `Handoff / Middle Manager` → `subagents` (`coder`, `designer`, `fast`, `research`, `advisor`) hiyerarşisini canlı olarak ilişkilendirip ağaç biçiminde sunma.
- Hem sunucu tarafındaki Main Agent / handoff görevlerini hem de worker tarafındaki subagent ağaçlarını (`crates/harness-agent/src/tools/subagent_broker/tree.rs` ve fleet task bağlantıları üzerinden) tek görünümde birleştirme.

### 2. Ajan Başına Canlı Metaveri ve Takılma (Stall) Tespiti
Her düğüm için izlenecek alanlar:
- `role` (örn. `main`, `middle_manager`, `coder`, `designer`, `fast`, `research`, `advisor`)
- `backend` (örn. `agy`, `claude`, `codex`)
- `model`
- `active_account` (aktif hesap profili)
- `current_tool` / `current_step` (çalışmakta olan araç çağrısı veya aşama)
- `elapsed_ms` / çalışma süresi
- `last_activity_at` (son etkinlik heartbeat zaman damgası — belirli eşiği aşan sessiz ajanlar için stall uyarısı / işareti)

### 3. Kullanıcı ve Operatör Yüzeyleri
- **MCP (`diagnostics`):** `diagnostics(action="agents")` eylemi (`crates/server/src/ops/catalog.rs`, `crates/server/src/main_agent/tools.rs`, `crates/server/src/ops/testdata/tool_schemas.json`) ile yapılandırılmış ağaç çıktısı.
- **Telegram:** `/agents` komutu veya zenginleştirilmiş `/tasks` görünümü (`crates/server/src/telegram/commands.rs`, `crates/server/src/telegram/dispatch.rs`) ile okunabilir canlı ağaç ve stall göstergesi.
- **Neovim Admin TUI & Admin API:** Admin HTTP/SSE uç noktası (`crates/server/src/admin/`) ve Neovim dashboard görünümü (`crates/client/nvim/dashboard/`, `crates/client/src/admin_http.rs`, `crates/client/src/nvim_bridge/`).

## Yapılacaklar / Doğrulama

- [x] Worker → Server telemetri/heartbeat akışında aktif subagent düğümlerinin (`role`, `backend`, `model`, `active_account`, `current_tool`/`step`, `elapsed`, `last_activity_at`, `parent_id`) canlı raporlanması.
- [x] Sunucu tarafında `Main Agent → Handoff / Middle Manager → subagents` ağacını ve stall tespitini üreten merkezi snapshot/registry katmanının eklenmesi.
- [x] `diagnostics(action="agents")` MCP eyleminin eklenmesi, politika kontrolü ve `tool_schemas.json` şema snapshot testlerinin güncellenmesi.
- [x] Telegram `/agents` (veya zenginleştirilmiş `/tasks`) komutunun eklenmesi ve yetkilendirme/redaksiyon kontrollerinin doğrulanması.
- [x] Admin API uç noktası (`GET /api/agents`).
- [ ] Neovim Admin TUI (`crates/client/nvim/dashboard/`) üzerinde canlı ajan ağacı görünümü.
- [x] Birim ve entegrasyon testleri (ebeveyn-çocuk ağacı birleştirme, stall tespiti, şema snapshot'ı, gizli bilgi redaksiyonu) ile doğrulama.
